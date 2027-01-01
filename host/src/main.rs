#[cfg(not(feature = "inproc-encoder"))]
mod avi;
mod capture;
mod config;
mod cosmic;
mod doctor;
mod edid;
#[cfg(feature = "inproc-encoder")]
mod encoder;
mod encoders;
mod gnome;
mod hyprland;
mod kwin;
mod input;
mod latency;
mod osk;
mod rotation;
mod runtime;
mod stream;
mod tray;
mod update;
mod vdisplay;
mod x11;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use tokio::signal;
use tokio::sync::{broadcast, watch};
use tracing::{error, info, warn};

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum BackendArg {
    Auto,
    Evdi,
    Headless,
}

impl From<BackendArg> for vdisplay::BackendPreference {
    fn from(arg: BackendArg) -> Self {
        match arg {
            BackendArg::Auto => Self::Auto,
            BackendArg::Evdi => Self::Evdi,
            BackendArg::Headless => Self::Headless,
        }
    }
}

#[derive(Parser)]
#[command(
    name = "uscreen",
    version,
    about = "USB second-screen server for Linux"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    #[arg(long = "display")]
    display: Option<String>,

    /// Virtual-display backend: auto (default: Hyprland headless when running
    /// under Hyprland without EVDI, otherwise EVDI), evdi, or headless.
    #[arg(long = "backend", value_enum)]
    backend: Option<BackendArg>,

    /// Explicit EDID override. By default an EDID is generated at runtime
    /// for the configured (or tablet-reported) resolution.
    #[arg(long = "edid")]
    edid: Option<PathBuf>,

    #[arg(long = "helper", default_value = "host/evdi/evdi_helper")]
    helper: PathBuf,

    #[arg(long = "auto-vdisplay", default_value_t = true)]
    auto_vdisplay: bool,

    /// Defaults come from ~/.config/uscreen/config.toml; CLI flags override.
    #[arg(long = "encoder")]
    encoder: Option<String>,

    #[arg(long = "fps")]
    fps: Option<u32>,

    #[arg(long = "bitrate")]
    bitrate: Option<u32>,

    #[arg(long = "width")]
    width: Option<u32>,

    #[arg(long = "height")]
    height: Option<u32>,

    #[arg(long = "quality")]
    quality: Option<u32>,

    /// Integer downscale for the stream only; the desktop keeps its native mode.
    #[arg(long = "stream-scale")]
    stream_scale: Option<u32>,

    /// Drive the laptop's own screen with the pen instead of streaming a second
    /// display to the tablet.
    #[arg(long = "pen-only")]
    pen_only: bool,

    #[arg(long = "video-port")]
    video_port: Option<u16>,

    #[arg(long = "input-port")]
    input_port: Option<u16>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the uscreen daemon
    Start {
        #[arg(long = "daemon", short = 'd')]
        daemonize: bool,
    },
    /// Stop the uscreen daemon
    Stop,
    /// Show daemon status
    Status,
    /// List available displays
    ListDisplays,
    /// Set the tablet up to connect over Wi-Fi, so the cable becomes optional
    Wifi {
        /// Forget the remembered address and stop reconnecting
        #[arg(long = "off")]
        off: bool,
    },
    /// Diagnose the whole setup and report what is wrong
    Doctor,
    /// Check that an encoder can encode a test frame, without starting the daemon
    CheckEncoder {
        encoder: String,
        /// Render node to check; an explicit empty value selects a device automatically
        #[arg(long)]
        vaapi_device: Option<String>,
        /// Also probe 10-bit (Main10) encoding when checking HEVC
        #[arg(long)]
        ten_bit: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    setup_logging();

    match &cli.command {
        Some(Commands::Start { .. }) | None => {
            info!("Starting uscreen daemon");
            run_daemon(cli).await?;
        }
        Some(Commands::Stop) => stop_daemon().await?,
        Some(Commands::Status) => show_status().await?,
        Some(Commands::ListDisplays) => list_displays().await?,
        Some(Commands::Wifi { off }) => setup_wifi(*off).await?,
        Some(Commands::Doctor) => doctor::run(cli.backend.map(Into::into), &cli.helper).await?,
        Some(Commands::CheckEncoder { encoder, vaapi_device, ten_bit }) => {
            let encoder = if encoder == "vaapih264enc" { "h264_vaapi" } else { encoder };
            if encoder.contains("vaapi") {
                if let Some(device) = vaapi_device {
                    encoders::ensure_vaapi_device(device).await;
                }
            }
            let res = if *ten_bit {
                encoders::probe_ten_bit(encoder).await
            } else {
                encoders::probe(encoder).await
            };
            res.map_err(anyhow::Error::msg)?;
        }
    }

    Ok(())
}

fn setup_logging() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "uscreen=info".into()),
        )
        .with_target(true)
        .with_line_number(true)
        .init();
}

async fn run_daemon(cli: Cli) -> Result<()> {
    let pid_path = get_pid_path();
    if let Some(parent) = pid_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // Refuse to start a second daemon on top of a live one: the PID file is
    // a single slot, and two daemons keep writing and reading the same EVDI
    // FIFO, corrupting frames and starving the encoder. The processes are
    // looked at rather than the file: after a reboot a stale file can name
    // any process at all.
    let others = other_daemons();
    if !others.is_empty() {
        anyhow::bail!(
            "uscreen daemon already running (PID {:?}). Run `uscreen stop` first.",
            others
        );
    }

    // Write PID file for clean stop/status
    let pid = std::process::id();
    std::fs::write(&pid_path, pid.to_string())?;

    // Settings precedence: CLI flag > config file > built-in default
    let file_cfg = config::FileConfig::load();

    // `load()` clamps unusable values, but leaving the bad number on disk means
    // the GUI keeps showing it and writes it straight back. Heal the file once,
    // here, so every tool agrees on what the settings actually are.
    {
        let raw: Option<config::FileConfig> = std::fs::read_to_string(config::config_path())
            .ok()
            .and_then(|t| toml::from_str(&t).ok());
        if raw.is_some_and(|r| r != file_cfg) {
            match file_cfg.save() {
                Ok(_) => info!("Rewrote out-of-range settings in {:?}", config::config_path()),
                Err(e) => warn!("Could not rewrite the config file: {}", e),
            }
        }
    }
    // Trust the configured encoder only once it has encoded a frame. A fresh
    // config says h264_nvenc, and on a machine without NVIDIA that used to
    // mean ffmpeg dying on every start while the tablet showed a spinner
    // forever (#15). A CLI flag is an explicit request and is left alone.
    let encoder = match cli.encoder.clone() {
        Some(e) => e,
        None => match encoders::resolve(&file_cfg.encoder).await {
            Some(e) => {
                if e != file_cfg.encoder {
                    let mut fixed = file_cfg.clone();
                    fixed.encoder = e.clone();
                    match fixed.save() {
                        Ok(_) => info!("Saved encoder = {} to the config", e),
                        Err(err) => warn!("Could not save the encoder choice: {}", err),
                    }
                }
                e
            }
            None => anyhow::bail!(
                "No working H.264 encoder: ffmpeg could not encode a frame with any of {}. \
                 On Fedora, ffmpeg from RPM Fusion is needed; elsewhere check that ffmpeg \
                 is the full build.",
                encoders::CANDIDATES.join(", ")
            ),
        },
    };
    // Settle the VAAPI render node now, also for an encoder given on the
    // command line, which skips the probe that would otherwise do it.
    if encoder.contains("vaapi") {
        encoders::ensure_vaapi_device(&file_cfg.vaapi_device).await;
    }
    let fps = cli.fps.unwrap_or(file_cfg.fps);
    let bitrate = cli.bitrate.unwrap_or(file_cfg.bitrate);
    let width = cli.width.unwrap_or(file_cfg.width);
    let height = cli.height.unwrap_or(file_cfg.height);
    let video_port = cli.video_port.unwrap_or(file_cfg.video_port);
    let input_port = cli.input_port.unwrap_or(file_cfg.input_port);
    let quality = cli.quality.unwrap_or(file_cfg.quality);
    let stream_scale = cli.stream_scale.unwrap_or(file_cfg.stream_scale);
    let pen_only = cli.pen_only || file_cfg.pen_only;
    let evdi_helper_path = find_helper(&cli.helper);
    let hypr_helper_path = vdisplay::find_hypr_helper(&cli.helper, &evdi_helper_path);
    let backend_env = std::env::var("USCREEN_BACKEND").ok();
    let backend_pref = vdisplay::resolve_preference(
        cli.backend.map(Into::into),
        backend_env.as_deref(),
        &file_cfg.backend,
    );
    let evdi_cards_present = vdisplay::evdi_cards();
    let hypr_active = hyprland::active();
    let backend = vdisplay::resolve_backend(
        backend_pref,
        !evdi_cards_present.is_empty(),
        hypr_active,
        hypr_helper_path.is_some(),
    );
    if backend_pref == vdisplay::BackendPreference::Auto
        && evdi_cards_present.is_empty()
        && hypr_active
        && hypr_helper_path.is_none()
    {
        warn!(
            "No EVDI device on Hyprland and hypr_helper was not found; falling back to EVDI \
             (build hypr_helper with `make build-hypr-helper` to run without the evdi module)"
        );
    }
    let helper_path = match backend {
        vdisplay::Backend::Headless => {
            let p = hypr_helper_path.ok_or_else(|| {
                anyhow::anyhow!(
                    "Hyprland headless backend requested, but hypr_helper was not found. \
                     Build it with `make build-hypr-helper` (or pass `--helper /path/to/hypr_helper`), \
                     or switch to `--backend evdi`."
                )
            })?;
            info!("Using Hyprland headless backend via {}", p.display());
            p
        }
        vdisplay::Backend::Evdi => evdi_helper_path,
    };
    vdisplay::set_active_backend(backend);
    let evdi_cards = vdisplay::display_cards_for(backend);
    let slot_count = file_cfg.max_tablets.capacity(evdi_cards.len(), video_port, input_port);

    let cap_config = capture::CaptureConfig {
        helper_path: helper_path.clone(),
        backend,
        edid_path: cli.edid.clone(),
        encoder: encoder.clone(),
        fps,
        bitrate,
        width,
        height,
        quality,
        // Replaced as soon as the tablet reports its real panel size.
        width_mm: edid::DEFAULT_WIDTH_MM,
        height_mm: edid::DEFAULT_HEIGHT_MM,
        stream_scale,
        position: config::Position::parse_or_default(&file_cfg.position),
        ten_bit: file_cfg.ten_bit,
        instance: 0,
        // With several tablets every helper is pinned to its own card; the
        // helper's own search would give each of them the same one.
        card: if slot_count > 1 { evdi_cards.first().copied() } else { None },
    };

    // One secret per daemon run. Handed to the app over adb when it is
    // launched; anything connecting to the loopback ports without it gets
    // nothing. See config::FileConfig::require_token.
    let token: Option<String> = if file_cfg.require_token {
        // Fail closed. Running without a token because the runtime dir was
        // unwritable would quietly turn a required check into no check.
        match runtime::new_session_token() {
            Ok(t) => Some(t),
            Err(e) => anyhow::bail!(
                "require_token is on but no session token could be created: {}. \
                 Fix the runtime directory, or set require_token = false.",
                e
            ),
        }
    } else {
        warn!("require_token = false: any local process can read the screen and inject input");
        None
    };
    let relaunch = std::sync::Arc::new(tokio::sync::Notify::new());

    let stream_config = stream::StreamConfig { video_port, token: token.clone() };

    let input_config = input::InputConfig {
        port: input_port,
        instance: 0,
        token: token.clone(),
        codec: capture::Codec::from_encoder(&encoder).name().to_string(),
        virtual_width: width,
        virtual_height: height,
        pointer_handoff: file_cfg.pointer_handoff,
    };

    // Which of the two jobs the tablet is doing. Switchable at runtime from
    // the tablet's own settings, so it lives in a channel the input server,
    // the capture manager and the config writer all follow.
    let (mode_tx, _) = watch::channel(pen_only);

    // Live-tunable settings (from the tablet app or by editing the config
    // file). A change restarts the encoder on the fly.
    let (settings_tx, settings_rx) = watch::channel(capture::EncoderSettings {
        encoder: encoder.clone(),
        fps,
        bitrate,
        width,
        height,
        quality,
        width_mm: edid::DEFAULT_WIDTH_MM,
        height_mm: edid::DEFAULT_HEIGHT_MM,
        stream_scale,
    });

    let mut capture_mgr = capture::CaptureManager::new(cap_config);
    let card_rx = capture_mgr.card_rx();
    let codec_config = capture_mgr.codec_config_arc();
    let latency = capture_mgr.latency_tracker();
    let stream_srv =
        stream::StreamServer::new(stream_config, codec_config, capture_mgr.idr_request_flag());
    let input_srv = input::InputServer::new(
        input_config,
        Some(settings_tx.clone()),
        mode_tx.clone(),
        latency,
        relaunch.clone(),
        card_rx,
    );

    // Deliberately shallow. This ring is pure latency when it fills: 256 frames
    // is four seconds of backlog at 60 fps, and a client that fell behind would
    // dutifully receive all of it instead of skipping to something current.
    // At 8, `RecvError::Lagged` fires early and the skip-to-newest-IDR path in
    // the stream server actually gets a chance to run.
    let (video_tx, _) = broadcast::channel(8);

    // The tablet is a touchscreen as far as the desktop is concerned, so the
    // virtual keyboard would pop up over the screen being used as a monitor.
    osk::disable().await;

    info!("=== uscreen daemon starting ===");
    info!("  Resolution: {}x{} @ {}fps", width, height, fps);
    info!("  Encoder: {}", encoder);
    info!("  Bitrate: {} kbps", bitrate);
    info!("  Stream port: {}", video_port);
    info!("  Input port: {}", input_port);

    // Tablet presence, published by the ADB monitor.
    let (tablet_tx, mut tablet_rx) = watch::channel(false);
    let tray_tablet_rx = tablet_tx.subscribe();

    // What the capture manager actually follows: the virtual display should
    // exist exactly while a tablet is attached *and* being used as a screen.
    // Folding the mode in here is what makes switching live — the capture
    // manager already knows how to raise and tear down the display on this
    // signal, and cannot tell the difference between an unplugged tablet and
    // one that is currently a drawing surface.
    let (gate_tx, gate_rx) = watch::channel(false);
    let mut mode_rx_gate = mode_tx.subscribe();
    tokio::spawn(async move {
        let mut last = false;
        loop {
            let active = *tablet_rx.borrow() && !*mode_rx_gate.borrow();
            if active != last {
                last = active;
                let _ = gate_tx.send(active);
            }
            tokio::select! {
                r = tablet_rx.changed() => if r.is_err() { break },
                r = mode_rx_gate.changed() => if r.is_err() { break },
            }
        }
    });

    // Cooperative shutdown: the capture task must get a chance to kill and reap
    // ffmpeg/evdi_helper before the process exits, or they linger holding the
    // capture FIFO and collide with the next start.
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    if pen_only {
        info!("Starting in pen-only mode: the tablet drives this machine's own");
        info!("  screen with the pen. No virtual display, no encoding.");
    }

    let video_tx_cap = video_tx.clone();
    let settings_rx_cap = settings_rx.clone();
    let cap_handle = tokio::spawn(async move {
        // Started in both modes. In pen-only the gate below holds the virtual
        // output disabled and nothing is encoded, but the helper is up and
        // ready — which is what lets a switch back to second-screen mode show
        // a picture immediately instead of rebuilding the pipeline first.
        if let Err(e) = capture_mgr
            .stream_frames(video_tx_cap, settings_rx_cap, gate_rx, shutdown_rx)
            .await
        {
            error!("Capture manager failed: {}", e);
        }
    });

    let video_rx = video_tx.subscribe();
    let stream_handle = tokio::spawn(async move {
        if let Err(e) = stream_srv.run(video_rx).await {
            error!("Stream server failed: {}", e);
        }
    });

    let input_handle = tokio::spawn(async move {
        if let Err(e) = input_srv.run().await {
            error!("Input server failed: {}", e);
        }
    });

    // Fields the user overrode on the command line for this run only. They
    // must not be written back: a flag is not a settings change, and
    // persisting one silently rewrites the user's configuration behind them.
    let cli_overrides = (
        cli.encoder.is_some(),
        cli.fps.is_some(),
        cli.bitrate.is_some(),
        cli.width.is_some(),
        cli.height.is_some(),
        cli.quality.is_some(),
        cli.stream_scale.is_some(),
    );

    // Which tablet the settings being saved belong to, so they can be
    // remembered per device as well as globally.
    let (serial_tx, serial_rx) = watch::channel(None::<String>);

    // Persist settings changes pushed at runtime back to the config file
    let serial_rx_save = serial_rx.clone();
    let mut settings_rx_save = settings_rx.clone();
    let save_handle = tokio::spawn(async move {
        while settings_rx_save.changed().await.is_ok() {
            let s = settings_rx_save.borrow().clone();
            let mut cfg = config::FileConfig::load();
            if !cli_overrides.0 { cfg.encoder = s.encoder; }
            if !cli_overrides.1 { cfg.fps = s.fps; }
            if !cli_overrides.2 { cfg.bitrate = s.bitrate; }
            if !cli_overrides.3 { cfg.width = s.width; }
            if !cli_overrides.4 { cfg.height = s.height; }
            if !cli_overrides.5 { cfg.quality = s.quality; }
            if !cli_overrides.6 { cfg.stream_scale = s.stream_scale; }
            // And against this tablet's serial, so the next session with it
            // builds the right display immediately instead of rebuilding.
            if let Some(serial) = serial_rx_save.borrow().clone().filter(|_| cfg.auto_resolution) {
                let p = cfg.tablets.entry(serial).or_default();
                if s.width > 0 && s.height > 0 {
                    p.width = s.width;
                    p.height = s.height;
                }
                if s.width_mm > 0 && s.height_mm > 0 {
                    p.width_mm = s.width_mm;
                    p.height_mm = s.height_mm;
                }
            }
            if let Err(e) = cfg.save() {
                warn!("Failed to persist settings: {}", e);
            } else {
                info!("Settings saved to {:?}", config::config_path());
            }
        }
    });

    // Remember which mode the tablet was left in. Unlike the --pen-only flag,
    // which is a one-off for this run and never written back, a switch made
    // from the tablet is a deliberate choice and should survive a restart.
    let mut mode_rx_save = mode_tx.subscribe();
    let mode_save_handle = tokio::spawn(async move {
        while mode_rx_save.changed().await.is_ok() {
            let pen_only = *mode_rx_save.borrow();
            let mut cfg = config::FileConfig::load();
            cfg.pen_only = pen_only;
            if let Err(e) = cfg.save() {
                warn!("Failed to persist mode: {}", e);
            }
        }
    });

    // The daemon's only face on the desktop. It follows the same channels the
    // rest of the daemon does, so it cannot drift out of step with what is
    // actually running.
    // Once a day, ask GitHub whether there is a newer release. Reported in
    // the tray and by doctor; never installed from here.
    let (update_tx, update_rx) = watch::channel::<update::Available>(None);
    let update_handle = if file_cfg.check_updates {
        Some(tokio::spawn(async move { update::run(update_tx).await }))
    } else {
        None
    };

    // How the tablet is held, and its screen turned to match, per its
    // auto-rotate setting. Follows whichever tablet the adb monitor names.
    let (orientation_tx, orientation_rx) = watch::channel(None::<rotation::Orientation>);
    let orientation_handle = (file_cfg.follow_rotation && gnome::active()).then(|| {
        let serial_rx = serial_rx.clone();
        let shutdown_rx = shutdown_tx.subscribe();
        tokio::spawn(async move { rotation::watch(serial_rx, shutdown_rx, orientation_tx).await })
    });
    let rotation_handle = (file_cfg.follow_rotation && gnome::active()).then(|| {
        tokio::spawn(async move { rotation::follow_screen(orientation_rx).await })
    });

    let tray_mode_tx = mode_tx.clone();
    let tray_shutdown_tx = shutdown_tx.clone();
    let tray_handle = tokio::spawn(async move {
        tray::run(tray_mode_tx, tray_tablet_rx, tray_shutdown_tx, update_rx).await;
    });

    // Plug-and-play: watch for the tablet over ADB, set up port forwarding
    // and launch the app whenever it's (re)connected.
    let auto_launch = file_cfg.auto_launch_app;
    let adb_token = token.clone();
    let extra = ExtraSessionTemplate {
        slot_count,
        evdi_cards,
        cap_template: capture::CaptureConfig {
            helper_path: helper_path.clone(),
            backend,
            edid_path: None,
            encoder: encoder.clone(),
            fps,
            bitrate,
            width,
            height,
            quality,
            width_mm: edid::DEFAULT_WIDTH_MM,
            height_mm: edid::DEFAULT_HEIGHT_MM,
            stream_scale,
            position: config::Position::parse_or_default(&file_cfg.position),
            ten_bit: file_cfg.ten_bit,
            instance: 0,
            card: None,
        },
        video_port,
        input_port,
        codec: capture::Codec::from_encoder(&encoder).name().to_string(),
        token: token.clone(),
        mode_tx: mode_tx.clone(),
        shutdown_rx: shutdown_tx.subscribe(),
    };
    let wifi_address = file_cfg.wifi_address.clone();
    let adb_transport = file_cfg.adb_transport.clone();
    let settings_tx_adb = settings_tx.clone();
    let adb_handle = tokio::spawn(async move {
        adb_monitor(video_port, input_port, auto_launch, tablet_tx, adb_token, relaunch, extra, wifi_address, adb_transport, settings_tx_adb, serial_tx).await;
    });

    println!();
    println!("================================================");
    println!("  uscreen daemon running (PID: {})", pid);
    println!("================================================");
    println!("  On your tablet, open the UScreen app");
    println!("  ADB ports will be auto-forwarded if possible.");
    println!("  Otherwise, run:");
    println!("    adb reverse tcp:8890 tcp:8890");
    println!("    adb reverse tcp:8891 tcp:8891");
    println!("================================================");
    println!();

    // `uscreen stop` (and the GUI) send SIGTERM, not SIGINT — without a
    // handler for it, the kernel kills the process with its default
    // disposition and none of our cleanup (which is what kills the
    // evdi_helper/ffmpeg children via kill_on_drop) ever runs, orphaning
    // them to fight over the shared FIFO with the next daemon that starts.
    let mut sigterm = signal::unix::signal(signal::unix::SignalKind::terminate())?;
    // Quit from the tray raises the same flag the signal handlers do, so it
    // has to be waited on here too — otherwise the pipeline winds down while
    // the process itself stays alive with nothing left to run.
    let mut quit_rx = shutdown_tx.subscribe();
    tokio::select! {
        _ = signal::ctrl_c() => {}
        _ = sigterm.recv() => {}
        _ = async { while quit_rx.changed().await.is_ok() && !*quit_rx.borrow() {} } => {}
    }
    info!("Shutting down...");

    // Ask the capture pipeline to wind down, and give it a bounded moment to
    // actually reap its children before pulling the rug out.
    let _ = shutdown_tx.send(true);
    if tokio::time::timeout(std::time::Duration::from_secs(5), cap_handle)
        .await
        .is_err()
    {
        warn!("Capture pipeline did not stop within 5s");
    }

    osk::restore().await;

    stream_handle.abort();
    input_handle.abort();
    adb_handle.abort();
    save_handle.abort();
    mode_save_handle.abort();
    tray_handle.abort();
    for h in [orientation_handle, rotation_handle].into_iter().flatten() {
        h.abort();
    }
    if let Some(h) = update_handle {
        h.abort();
    }

    // Clean up PID file
    // Only if it is still ours. Winding down takes a few seconds, and a
    // daemon started in the meantime has already written its own PID here;
    // deleting that leaves the new daemon untracked - doctor calls it an
    // orphan and `uscreen stop` can no longer find it.
    remove_pid_file_if_ours(&pid_path, pid);

    info!("uscreen daemon stopped");
    Ok(())
}

/// PIDs of every other `uscreen start` process of this user, found by
/// process name plus argument rather than by grepping full command lines -
/// `pgrep -f 'uscreen start'` also matched the shells running it, which is
/// how `uscreen stop` used to kill the terminal it was typed into.
fn other_daemons() -> Vec<u32> {
    use std::os::unix::fs::MetadataExt;
    let me = std::process::id();
    let uid = unsafe { libc::getuid() };
    let mut out = Vec::new();
    let Ok(dir) = std::fs::read_dir("/proc") else { return out };
    for e in dir.flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
        if pid == me { continue; }
        let base = e.path();
        let Ok(comm) = std::fs::read_to_string(base.join("comm")) else { continue };
        if comm.trim() != "uscreen" { continue; }
        let Ok(cmd) = std::fs::read(base.join("cmdline")) else { continue };
        // A daemon is `uscreen start` — or plain `uscreen`, since no
        // subcommand means start. Only the other subcommands are not daemons.
        let args: Vec<&[u8]> = cmd.split(|b| *b == 0).skip(1).collect();
        let other_subcommand = args.iter().any(|a| {
            matches!(*a, b"stop" | b"status" | b"list-displays" | b"doctor" | b"wifi" | b"check-encoder" | b"--help" | b"-h" | b"--version" | b"-V")
        });
        if other_subcommand { continue; }
        // Same user only: another account's daemon is not ours to touch.
        if std::fs::metadata(&base).map(|m| m.uid()).unwrap_or(u32::MAX) != uid { continue; }
        out.push(pid);
    }
    out
}

fn remove_pid_file_if_ours(pid_path: &std::path::Path, pid: u32) {
    let ours = std::fs::read_to_string(pid_path)
        .ok()
        .and_then(|t| t.trim().parse::<u32>().ok())
        .map(|p| p == pid)
        .unwrap_or(false);
    if ours {
        let _ = std::fs::remove_file(pid_path);
    }
}

fn get_pid_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(format!("{}/.local/share/uscreen/uscreen.pid", home))
}

/// Resolve the helper binary.
///
/// An explicitly given `--helper` always wins. It used to lose to the copy in
/// `~/.local/bin`, so a freshly built helper was silently ignored in favour of
/// whatever was last installed — the kind of thing that costs an afternoon.
fn find_helper(path: &std::path::Path) -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();

    if path.exists() {
        if let Ok(canon) = path.canonicalize() {
            return canon;
        }
        return path.to_path_buf();
    }

    // The helper that belongs to *this* install first, derived from where
    // this binary lives: next to it (install.sh puts both in ~/.local/bin),
    // or ../lib/uscreen and ../lib64/uscreen (packages put uscreen in
    // /usr/bin and the helper under /usr/lib*/uscreen). Only then the
    // generic locations. A packaged /usr/bin/uscreen must never pick up a
    // stale ~/.local/bin/evdi_helper left by an earlier install.sh - one
    // built against the old, too-short evdi header, say.
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("evdi_helper"));
            if let Some(prefix) = dir.parent() {
                candidates.push(prefix.join("lib/uscreen/evdi_helper"));
                candidates.push(prefix.join("lib64/uscreen/evdi_helper"));
                candidates.push(prefix.join("libexec/uscreen/evdi_helper"));
            }
        }
    }
    candidates.extend(
        [
            format!("{}/.local/bin/evdi_helper", home),
            "/usr/lib/uscreen/evdi_helper".to_string(),
            "/usr/lib64/uscreen/evdi_helper".to_string(),
            "/usr/libexec/uscreen/evdi_helper".to_string(),
            "/usr/local/lib/uscreen/evdi_helper".to_string(),
        ]
        .into_iter()
        .map(PathBuf::from),
    );
    for p in candidates {
        if p.exists() {
            return p;
        }
    }

    let alt = PathBuf::from("host/evdi/evdi_helper");
    if alt.exists() {
        if let Ok(canon) = alt.canonicalize() {
            return canon;
        }
        return alt;
    }

    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent();
        for _ in 0..5 {
            if let Some(d) = dir {
                let from_exe = d.join("host").join("evdi").join("evdi_helper");
                if from_exe.exists() {
                    if let Ok(canon) = from_exe.canonicalize() {
                        return canon;
                    }
                    return from_exe;
                }
                dir = d.parent();
            } else {
                break;
            }
        }
    }

    path.to_path_buf()
}

/// Keeps watching for the tablet. On every (re)connect: set up reverse port
/// forwarding and optionally launch the UScreen app — plug in and it works.
///
/// Presence is published on `tablet_tx` so the capture manager can bring the
/// virtual display up and down along with the tablet.
/// Everything needed to bring up a pipeline for a second (third, ...)
/// tablet on demand. The first tablet is wired at startup like it always
/// was; these are spawned when another serial shows up and torn down when
/// it goes.
struct ExtraSessionTemplate {
    slot_count: u32,
    evdi_cards: Vec<u32>,
    cap_template: capture::CaptureConfig,
    video_port: u16,
    input_port: u16,
    codec: String,
    token: Option<String>,
    mode_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
}

/// One extra tablet's running pipeline.
struct ExtraSession {
    instance: u32,
    /// This tablet's own settings, so its remembered panel can be applied to
    /// it and whatever it reports can be written back under its serial.
    settings_tx: watch::Sender<capture::EncoderSettings>,
    tablet_tx: watch::Sender<bool>,
    relaunch: std::sync::Arc<tokio::sync::Notify>,
    stop_tx: watch::Sender<bool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    video_port: u16,
    input_port: u16,
}

impl ExtraSession {
    async fn stop(self) {
        let _ = self.tablet_tx.send(false);
        let _ = self.stop_tx.send(true);
        // Let the capture manager disable its output and reap its children
        // before the tasks are dropped.
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        for t in &self.tasks {
            t.abort();
        }
        for t in self.tasks {
            let _ = t.await;
        }
    }
}

/// Bring up capture, stream and input for tablet number `instance`.
/// Ports are the base ports plus 2 per instance; the tablet side keeps
/// using 8890/8891, since `adb reverse` maps them per device.
fn spawn_extra_session(t: &ExtraSessionTemplate, instance: u32) -> Option<ExtraSession> {
    let mut cfg = t.cap_template.clone();
    cfg.instance = instance;
    // The slot-to-card mapping stays the same for the lifetime of the daemon.
    cfg.card = Some(*t.evdi_cards.get(instance as usize)?);
    let video_port = t.video_port + 2 * instance as u16;
    let input_port = t.input_port + 2 * instance as u16;

    let (settings_tx, settings_rx) = watch::channel(capture::EncoderSettings {
        encoder: cfg.encoder.clone(),
        fps: cfg.fps,
        bitrate: cfg.bitrate,
        width: cfg.width,
        height: cfg.height,
        quality: cfg.quality,
        width_mm: cfg.width_mm,
        height_mm: cfg.height_mm,
        stream_scale: cfg.stream_scale,
    });
    let settings_tx_keep = settings_tx.clone();
    let mut cap = capture::CaptureManager::new(cfg.clone());
    let card_rx = cap.card_rx();
    let codec_config = cap.codec_config_arc();
    let latency = cap.latency_tracker();
    let relaunch = std::sync::Arc::new(tokio::sync::Notify::new());
    let stream_srv = stream::StreamServer::new(
        stream::StreamConfig { video_port, token: t.token.clone() },
        codec_config,
        cap.idr_request_flag(),
    );
    let input_srv = input::InputServer::new(
        input::InputConfig {
            port: input_port,
            instance,
            token: t.token.clone(),
            codec: t.codec.clone(),
            virtual_width: cfg.width,
            virtual_height: cfg.height,
            pointer_handoff: config::FileConfig::load().pointer_handoff,
        },
        Some(settings_tx),
        t.mode_tx.clone(),
        latency,
        relaunch.clone(),
        card_rx,
    );

    let (tablet_tx, mut tablet_rx) = watch::channel(false);
    let (gate_tx, gate_rx) = watch::channel(false);
    let (stop_tx, stop_rx) = watch::channel(false);
    let mut mode_rx = t.mode_tx.subscribe();
    let mut tasks = Vec::new();
    tasks.push(tokio::spawn(async move {
        let mut last = false;
        loop {
            let active = *tablet_rx.borrow() && !*mode_rx.borrow();
            if active != last {
                last = active;
                let _ = gate_tx.send(active);
            }
            tokio::select! {
                r = tablet_rx.changed() => if r.is_err() { break },
                r = mode_rx.changed() => if r.is_err() { break },
            }
        }
    }));
    let (video_tx, _) = broadcast::channel(8);
    let video_rx = video_tx.subscribe();
    // Either the whole daemon stopping or this session being torn down
    // must wind the capture pipeline down cleanly.
    let mut daemon_stop = t.shutdown_rx.clone();
    let (cap_stop_tx, cap_stop_rx) = watch::channel(false);
    let mut stop_rx_c = stop_rx.clone();
    tasks.push(tokio::spawn(async move {
        tokio::select! {
            _ = daemon_stop.changed() => {}
            _ = stop_rx_c.changed() => {}
        }
        let _ = cap_stop_tx.send(true);
    }));
    tasks.push(tokio::spawn(async move {
        if let Err(e) = cap.stream_frames(video_tx, settings_rx, gate_rx, cap_stop_rx).await {
            error!("Capture manager {} failed: {}", instance, e);
        }
    }));
    tasks.push(tokio::spawn(async move {
        if let Err(e) = stream_srv.run(video_rx).await {
            error!("Stream server {} failed: {}", instance, e);
        }
    }));
    tasks.push(tokio::spawn(async move {
        if let Err(e) = input_srv.run().await {
            error!("Input server {} failed: {}", instance, e);
        }
    }));
    info!(
        "Tablet slot {} ready: video port {}, input port {}{}",
        instance + 1,
        video_port,
        input_port,
        cfg.card
            .map(|c| {
                if vdisplay::is_headless_card(c) {
                    format!(", headless output {}", vdisplay::headless_name(c))
                } else {
                    format!(", EVDI card{}", c)
                }
            })
            .unwrap_or_default()
    );
    Some(ExtraSession {
        instance,
        tablet_tx,
        relaunch,
        stop_tx,
        tasks,
        video_port,
        input_port,
        settings_tx: settings_tx_keep,
    })
}

/// Keeps watching for tablets. The first serial seen gets the pipeline wired
/// at startup; with max_tablets > 1, further serials each get a pipeline of
/// their own for as long as they stay attached.
///
/// Presence is published on `tablet_tx` so the capture manager can bring the
/// virtual display up and down along with the tablet.
#[allow(clippy::too_many_arguments)]
async fn adb_monitor(
    video_port: u16,
    input_port: u16,
    auto_launch: bool,
    tablet_tx: watch::Sender<bool>,
    token: Option<String>,
    relaunch: std::sync::Arc<tokio::sync::Notify>,
    extra: ExtraSessionTemplate,
    // `ip:port` remembered by `uscreen wifi`, or empty.
    wifi_address: String,
    // `auto`, `usb` or `wifi`; see `select_devices`.
    adb_transport: String,
    settings_tx: watch::Sender<capture::EncoderSettings>,
    serial_tx: watch::Sender<Option<String>>,
) {
    let mut current: Option<String> = None;
    let mut last_relaunch = std::time::Instant::now() - std::time::Duration::from_secs(60);
    // How many times the token has been re-delivered to this tablet. An app
    // too old to send one fails auth on every reconnect, and without a cap
    // that is an `am start` every five seconds for as long as it stays
    // plugged in. Reset whenever a tablet (re)connects.
    // Exponential backoff rather than a hard cap: after the app is updated
    // the next delivery must still happen without re-plugging the tablet,
    // but an app that can never authenticate must not cost an `am start`
    // every five seconds forever. 5s, 10s, 20s ... up to ten minutes.
    let mut relaunches: u32 = 0;
    let mut relaunch_wait = std::time::Duration::from_secs(5);
    const RELAUNCH_WAIT_MAX: std::time::Duration = std::time::Duration::from_secs(600);
    // Polls since the app process was last checked. A tablet that is plugged
    // in but whose app has gone (swiped out of recents, killed by Android to
    // free memory, crashed) used to stay a blank screen until the cable was
    // pulled and put back; now the app comes back by itself. Checked every
    // fifth poll, so a missing app costs one `adb shell` every ten seconds.
    let mut polls_since_check: u32 = 0;
    const APP_CHECK_EVERY: u32 = 5;
    // Said once per disappearance, not every ten seconds.
    let mut wifi_announced = false;
    // Further tablets, by serial.
    let mut extras: std::collections::HashMap<String, ExtraSession> = std::collections::HashMap::new();

    if tokio::process::Command::new("adb").arg("version").output().await.is_err() {
        error!("adb is not installed — the tablet can never be found. Install android-tools (or adb) and restart.");
    }

    // Hardware serial of each network device, asked once per address.
    let mut hardware_ids: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut app_states = std::collections::HashMap::new();
    let mut last_app_scan = std::time::Instant::now();

    loop {
        let fake_tablets = std::env::var("USCREEN_FAKE_TABLET").ok();
        let mut devices = match adb_devices().await {
            Some(devices) => devices,
            None if fake_tablets.is_some() => Vec::new(),
            None => {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                continue;
            }
        };
        let attached = devices.clone();
        // Test hook: pretend a serial is attached so a second pipeline can be
        // exercised with one physical tablet and a loopback client.
        if let Some(fake) = fake_tablets {
            for f in fake.split(',').map(str::trim).filter(|f| !f.is_empty()) {
                if !devices.iter().any(|d| d == f) {
                    devices.push(f.to_string());
                }
            }
        }
        devices = select_devices(devices, &adb_transport, &mut hardware_ids).await;
        app_states.retain(|serial, _| devices.contains(serial));
        let refresh = last_app_scan.elapsed() >= std::time::Duration::from_secs(10);
        if refresh {
            last_app_scan = std::time::Instant::now();
        }
        let scanned = refresh || devices.iter().any(|serial| !app_states.contains_key(serial));
        let probes = devices
            .iter()
            .filter(|s| !is_fake_serial(s) && (refresh || !app_states.contains_key(*s)))
            .map(|serial| async move { (serial, app_available(serial, auto_launch).await) });
        for (serial, status) in futures_util::future::join_all(probes).await {
            let previous = app_states.entry(serial.clone()).or_default();
            // A transient ADB failure is not evidence that the app is gone.
            if status.is_some() {
                *previous = status;
            }
        }
        let candidates = if scanned { devices.clone() } else { Vec::new() };
        devices = eligible_tablets(devices, &app_states);
        let mut found = pick_device(&devices, current.as_deref());

        if let Some(old) = current.as_ref() {
            if found.as_ref() != Some(old)
                && attached.contains(old)
                && !release_forwarding(old, video_port, input_port).await
            {
                found = current.clone();
            }
        }

        // Stop an extra first if it is about to become the primary. If its
        // transport is still up, keep the slot until its old ports are gone.
        let gone: Vec<_> = extras
            .keys()
            .filter(|s| !devices.contains(*s) || found.as_ref() == Some(*s))
            .cloned()
            .collect();
        for serial in gone {
            let session = &extras[&serial];
            if attached.contains(&serial)
                && !release_forwarding(&serial, session.video_port, session.input_port).await
            {
                continue;
            }
            if let Some(session) = extras.remove(&serial) {
                info!("Tablet {} disconnected ({})", session.instance + 1, serial);
                session.stop().await;
            }
        }
        if found.as_ref().is_some_and(|s| extras.contains_key(s)) {
            found = None;
        }

        match (&current, &found) {
            // Newly attached, or a different tablet than before.
            (None, Some(serial)) => {
                info!(
                    "Tablet connected over {} ({})",
                    transport_of(serial).label(),
                    serial
                );
                announce_transport(serial);
                let _ = serial_tx.send(Some(serial.clone()));
                apply_tablet_profile(serial, &settings_tx).await;
                if !is_fake_serial(serial) {
                    on_tablet_connected(serial, video_port, input_port, auto_launch, token.as_deref()).await;
                }
                let _ = tablet_tx.send(true);
                current = found.clone();
                relaunches = 0;
                relaunch_wait = std::time::Duration::from_secs(5);
            }
            (Some(old), Some(serial)) if old != serial => {
                // Usually not a different tablet at all: pulling the cable on a
                // tablet that also has `adb tcpip` running swaps one serial for
                // another on the same device.
                if transport_of(old) != transport_of(serial) {
                    info!(
                        "Tablet moved from {} to {} ({})",
                        transport_of(old).label(),
                        transport_of(serial).label(),
                        serial
                    );
                } else {
                    info!("Different tablet connected ({} → {})", old, serial);
                }
                announce_transport(serial);
                let _ = serial_tx.send(Some(serial.clone()));
                apply_tablet_profile(serial, &settings_tx).await;
                on_tablet_connected(serial, video_port, input_port, auto_launch, token.as_deref()).await;
                let _ = tablet_tx.send(true);
                current = found.clone();
                relaunches = 0;
                relaunch_wait = std::time::Duration::from_secs(5);
            }
            (Some(old), None) => {
                info!("Tablet disconnected ({})", old);
                let _ = serial_tx.send(None);
                let _ = tablet_tx.send(false);
                current = None;
            }
            _ => {}
        }

        // Further tablets. Anything beyond the first that has a free slot.
        if extra.slot_count > 1 {
            for serial in devices.iter().filter(|s| current.as_ref() != Some(*s)).cloned() {
                if extras.contains_key(&serial) {
                    continue;
                }
                let used: Vec<u32> = extras.values().map(|s| s.instance).collect();
                let Some(instance) = (1..extra.slot_count).find(|i| !used.contains(i)) else {
                    warn!("Tablet {} attached but all {} slots are taken", serial, extra.slot_count);
                    continue;
                };
                info!("Tablet {} connected over {} ({})", instance + 1, transport_of(&serial).label(), serial);
                let Some(sess) = spawn_extra_session(&extra, instance) else {
                    continue;
                };
                apply_tablet_profile(&serial, &sess.settings_tx).await;
                // Remember what this one reports, under its own serial. The
                // main saver only watches the first tablet's settings.
                {
                    let mut rx = sess.settings_tx.subscribe();
                    let serial_for_save = serial.clone();
                    tokio::spawn(async move {
                        while rx.changed().await.is_ok() {
                            let s = rx.borrow().clone();
                            if s.width == 0 || s.height == 0 {
                                continue;
                            }
                            let mut cfg = config::FileConfig::load();
                            if !cfg.auto_resolution {
                                continue;
                            }
                            let p = cfg.tablets.entry(serial_for_save.clone()).or_default();
                            let before = p.clone();
                            p.width = s.width;
                            p.height = s.height;
                            if s.width_mm > 0 && s.height_mm > 0 {
                                p.width_mm = s.width_mm;
                                p.height_mm = s.height_mm;
                            }
                            if *p != before {
                                let _ = cfg.save();
                            }
                        }
                    });
                }
                let is_fake = std::env::var("USCREEN_FAKE_TABLET")
                    .map(|f| f.split(',').any(|x| x.trim() == serial))
                    .unwrap_or(false);
                if !is_fake {
                    on_tablet_connected(&serial, sess.video_port, sess.input_port, auto_launch, token.as_deref()).await;
                }
                let _ = sess.tablet_tx.send(true);
                extras.insert(serial, sess);
            }
        }

        // A restart can assign a different tablet to a slot while ADB still
        // forwards the previous tablet to it. Inspect only canonical devices:
        // both transports of one tablet can share the same reverse listeners.
        let unassigned = candidates.iter().filter(|serial| {
            current.as_ref() != Some(*serial)
                && !extras.contains_key(*serial)
                && !is_fake_serial(serial)
                && (!is_network_serial(serial) || hardware_ids.contains_key(*serial))
        });
        futures_util::future::join_all(unassigned.map(|serial| {
            release_stale_forwarding(serial, video_port, input_port, extra.slot_count.max(1))
        })).await;

        // Poll every two seconds, but wake at once if a client turned up
        // without the token: the app was started by hand, and launching it
        // again over adb is how it gets one. Rate-limited so a misbehaving
        // client cannot make us hammer adb.
        let extra_relaunch = async {
            let notifies: Vec<_> = extras.values().map(|s| s.relaunch.clone()).collect();
            if notifies.is_empty() {
                std::future::pending::<()>().await;
            }
            let futs = notifies.iter().map(|n| Box::pin(n.notified()));
            futures_util::future::select_all(futs).await;
        };
        tokio::select! {
            _ = tokio::time::sleep(tokio::time::Duration::from_secs(2)) => {
                polls_since_check += 1;
                if polls_since_check < APP_CHECK_EVERY {
                    continue;
                }
                polls_since_check = 0;
                // Nothing attached, but this tablet has been set up for
                // Wi-Fi: try to get it back. adb answers instantly when the
                // tablet is not reachable, so this costs nothing while it is
                // off or out of range.
                if current.is_none() && !wifi_address.is_empty() && adb_transport != "usb" {
                    let out = tokio::process::Command::new("adb")
                        .args(["connect", &wifi_address])
                        .output()
                        .await;
                    if let Ok(o) = out {
                        let said = String::from_utf8_lossy(&o.stdout);
                        if said.contains("connected") && !wifi_announced {
                            info!("Reconnected to the tablet over Wi-Fi ({})", wifi_address);
                            wifi_announced = true;
                        }
                    }
                }
                // An adb server that was killed or restarted (an IDE closing
                // it, `adb kill-server`) takes the port forwards with it while
                // the tablet stays attached, so nothing above notices. Put
                // them back; the app keeps retrying and reconnects by itself.
                for (extra_serial, sess) in extras.iter() {
                    if devices.contains(extra_serial) && !is_fake_serial(extra_serial) {
                        restore_forwarding(extra_serial, sess.video_port, sess.input_port).await;
                    }
                }
                let Some(serial) = current.as_deref() else { continue };
                if !devices.iter().any(|device| device == serial) {
                    continue;
                }
                if !is_fake_serial(serial) {
                    restore_forwarding(serial, video_port, input_port).await;
                }
                if !auto_launch || is_fake_serial(serial) {
                    continue;
                }
                match app_running(serial).await {
                    Some(true) if last_relaunch.elapsed() >= relaunch_wait => {
                        // Stayed up for as long as the current wait: the next
                        // disappearance starts the backoff from the beginning
                        // again. Resetting on every poll would re-front an app
                        // that is alive but never authenticates every 5 s.
                        relaunch_wait = std::time::Duration::from_secs(5);
                    }
                    Some(false) if last_relaunch.elapsed() >= relaunch_wait => {
                        last_relaunch = std::time::Instant::now();
                        info!(
                            "The app is not running on the tablet — launching it again (next try in {:?} if it does not stay up)",
                            (relaunch_wait * 2).min(RELAUNCH_WAIT_MAX)
                        );
                        launch_app(serial, token.as_deref()).await;
                        relaunch_wait = (relaunch_wait * 2).min(RELAUNCH_WAIT_MAX);
                    }
                    _ => {}
                }
            }
            _ = relaunch.notified() => {
                if let Some(serial) = current.as_deref() {
                    if devices.iter().any(|device| device == serial)
                        && last_relaunch.elapsed() >= relaunch_wait
                        && (auto_launch || app_visible(serial).await == Some(true))
                    {
                        last_relaunch = std::time::Instant::now();
                        relaunches += 1;
                        if relaunches == 3 {
                            warn!(
                                "A client keeps connecting without a valid token. Update the \
                                 UScreen app on the tablet (1.1.0 or newer); the token will be \
                                 delivered again, less and less often, until it works."
                            );
                        }
                        info!("Delivering the session token to the app (attempt {}, next in {:?})", relaunches, relaunch_wait.min(RELAUNCH_WAIT_MAX));
                        launch_app(serial, token.as_deref()).await;
                        relaunch_wait = (relaunch_wait * 2).min(RELAUNCH_WAIT_MAX);
                    }
                }
            }
            _ = extra_relaunch => {
                // Deliver the token to every extra tablet; cheap and rare.
                for (serial, _) in extras.iter() {
                    if devices.contains(serial) && !is_fake_serial(serial)
                        && (auto_launch || app_visible(serial).await == Some(true))
                    {
                        launch_app(serial, token.as_deref()).await;
                    }
                }
            }
        }
    }
}

/// Switch the tablet's adb to TCP and remember where it lives, so the daemon
/// can pick it up over Wi-Fi on its own from then on.
///
/// This is deliberately the adb route rather than a port of our own. The
/// video and input ports stay on loopback, reachable only through the tunnel
/// adb builds, so nothing new is exposed to the network and the tablet still
/// has to be a device this computer is authorised to talk to.
async fn setup_wifi(off: bool) -> Result<()> {
    let mut cfg = config::FileConfig::load();

    if off {
        if !cfg.wifi_address.is_empty() {
            let _ = tokio::process::Command::new("adb")
                .args(["disconnect", &cfg.wifi_address])
                .output()
                .await;
        }
        cfg.wifi_address = String::new();
        cfg.save()?;
        println!("Wi-Fi off. Plug the cable in to use the tablet again.");
        return Ok(());
    }

    let Some(serial) = adb_devices().await.unwrap_or_default()
        .into_iter().find(|s| transport_of(s) == Transport::Usb)
    else {
        anyhow::bail!(
            "No tablet on USB. Plug the cable in for this one step — the tablet has to be told \
             to listen on the network, and only the cable can tell it."
        );
    };

    println!("Switching {} to Wi-Fi…", serial);
    let out = tokio::process::Command::new("adb")
        .args(["-s", &serial, "tcpip", "5555"])
        .output()
        .await?;
    if !out.status.success() {
        anyhow::bail!("adb tcpip failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    // adbd restarts, taking the USB connection with it for a moment.
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;

    let Some(ip) = tablet_ip(&serial).await else {
        anyhow::bail!(
            "The tablet is listening, but its address could not be read. Find it under \
             Settings → About tablet → Status, then put `wifi_address = \"<ip>:5555\"` in \
             ~/.config/uscreen/config.toml."
        );
    };
    let address = format!("{}:5555", ip);

    let out = tokio::process::Command::new("adb").args(["connect", &address]).output().await?;
    let said = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !said.contains("connected") {
        anyhow::bail!("adb connect {} did not take: {}", address, said);
    }

    cfg.wifi_address = address.clone();
    cfg.save()?;
    println!("Connected to {}. The cable can come out.", address);
    println!(
        "The daemon reconnects to this address by itself whenever the cable is not in, \
         so this is a one-off — until the tablet reboots, which puts its adb back on USB \
         and means running this once more.\n\
         Wi-Fi is a fallback: the median latency matches the cable but single frames \
         arrive much later. `uscreen wifi --off` forgets the address."
    );
    Ok(())
}

/// The tablet's own address on the wireless network.
async fn tablet_ip(serial: &str) -> Option<String> {
    // `ip route` is present on every Android that adb can reach, and the
    // route to the default gateway carries the source address we want.
    // Asked for wlan0 first, since a tablet on USB may also have a tethering
    // interface whose address is useless here.
    for args in [
        vec!["-s", serial, "shell", "ip", "-f", "inet", "addr", "show", "wlan0"],
        vec!["-s", serial, "shell", "ip", "route", "get", "1.1.1.1"],
        vec!["-s", serial, "shell", "ip", "-f", "inet", "addr"],
    ] {
        let Ok(out) = tokio::process::Command::new("adb").args(&args).output().await else {
            continue;
        };
        let text = String::from_utf8_lossy(&out.stdout);
        // "inet 192.168.1.42/24 …" or "… src 192.168.1.42 …"
        let mut words = text.split_whitespace().peekable();
        while let Some(w) = words.next() {
            if w != "inet" && w != "src" {
                continue;
            }
            let Some(value) = words.peek() else { continue };
            let ip = value.split('/').next().unwrap_or(value);
            if ip.starts_with("127.") || !ip.contains('.') {
                continue;
            }
            if ip.split('.').count() == 4 && ip.split('.').all(|o| o.parse::<u8>().is_ok()) {
                return Some(ip.to_string());
            }
        }
    }
    None
}

/// Set up the display this tablet had last time, before anything is built.
///
/// Without it the helper comes up with the previous tablet's mode and EDID,
/// the app reports the real panel a second later, and the whole pipeline is
/// torn down and rebuilt — twice, since the physical size arrives with it.
/// On a slow machine that was half a minute of black screen at every start.
async fn apply_tablet_profile(serial: &str, settings_tx: &watch::Sender<capture::EncoderSettings>) {
    let mut cfg = config::FileConfig::load();
    let Some(p) = cfg.tablets.get(serial).cloned() else {
        // First time this tablet is seen: note it, so the file shows what is
        // known even before it has reported anything.
        if !is_fake_serial(serial) {
            let label = tokio::process::Command::new("adb")
                .args(["-s", serial, "shell", "getprop", "ro.product.model"])
                .output()
                .await
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default();
            cfg.tablets.entry(serial.to_string()).or_default().label = label;
            let _ = cfg.save();
        }
        return;
    };
    settings_tx.send_if_modified(|current| {
        let updated = settings_for_tablet(current, &p, cfg.auto_resolution);
        if updated == *current {
            return false;
        }
        info!(
            "Known tablet {}{}: {}x{} ({}x{} mm) — building the display for it straight away",
            serial,
            if p.label.is_empty() { String::new() } else { format!(" ({})", p.label) },
            updated.width, updated.height, updated.width_mm, updated.height_mm
        );
        *current = updated;
        true
    });
}

fn settings_for_tablet(
    current: &capture::EncoderSettings,
    p: &config::TabletProfile,
    auto_resolution: bool,
) -> capture::EncoderSettings {
    let mut s = current.clone();
    if !p.has_display() {
        return s;
    }
    if auto_resolution {
        s.width = p.width;
        s.height = p.height;
    }
    if p.width_mm > 0 && p.height_mm > 0 {
        s.width_mm = p.width_mm;
        s.height_mm = p.height_mm;
    }
    if let Some(v) = p.fps { s.fps = v; }
    if let Some(v) = p.bitrate { s.bitrate = v; }
    if let Some(v) = p.quality { s.quality = v; }
    if let Some(v) = p.stream_scale { s.stream_scale = v.max(1); }
    s
}

async fn app_running(serial: &str) -> Option<bool> {
    let (code, text) = app_query(serial, &["pidof", "com.uscreen"]).await?;
    match code {
        0 => Some(text.split_whitespace().any(|pid| pid.parse::<u32>().is_ok())),
        1 if text.trim().is_empty() => Some(false),
        _ => None,
    }
}

/// Resolve the foreground Android user to a numeric ID via `am get-current-user`.
///
/// Android 8.1 rejects `--user current` in `pm path` (requiring a numeric ID)
/// and Android 9 looks up `USER_CURRENT` (-2) as a nonexistent user. Passing
/// the resolved numeric user ID works across Android 8.1+ (minSdk 27) and
/// detects apps installed only for a secondary foreground user; `None` lets
/// callers fall back to the unqualified upstream probe.
pub(crate) async fn current_android_user(serial: &str) -> Option<u32> {
    let (code, text) = app_query(serial, &["am", "get-current-user"]).await?;
    if code != 0 {
        return None;
    }
    parse_android_user_id(&text)
}

/// Parse the numeric Android user ID printed by `am get-current-user`.
/// Accepts only a plain non-negative decimal integer (after trimming); any
/// warning text, sign, or non-numeric reply returns `None`.
pub(crate) fn parse_android_user_id(text: &str) -> Option<u32> {
    let trimmed = text.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    trimmed.parse::<u32>().ok()
}

fn package_probe_command(user: Option<u32>) -> String {
    match user {
        Some(id) => format!(
            "pm path --user {id} com.uscreen; printf '\\n{PACKAGE_PROBE_STATUS}%s\\n' \"$?\""
        ),
        None => format!(
            "pm path com.uscreen; printf '\\n{PACKAGE_PROBE_STATUS}%s\\n' \"$?\""
        ),
    }
}

/// Installed for automatic launch, visible for manual use. A failed query can
/// leave a previous observation intact but cannot admit a new tablet.
async fn app_available(serial: &str, auto_launch: bool) -> Option<bool> {
    if !auto_launch {
        return app_visible(serial).await;
    }
    // Legacy ADB shells can report a successful client exit even if the remote
    // operation failed or its output was interrupted. Check Android's exit code.
    let user = current_android_user(serial).await;
    let command = package_probe_command(user);
    let (code, text) = app_query(serial, &[&command]).await?;
    if code != 0 {
        return None;
    }
    parse_package_probe_result(&text)
}

const PACKAGE_PROBE_STATUS: &str = "USCREEN_PACKAGE_STATUS=";

fn parse_package_probe_result(text: &str) -> Option<bool> {
    let (output, status) = text.strip_suffix('\n')?.rsplit_once('\n')?;
    match status.trim_end_matches('\r').strip_prefix(PACKAGE_PROBE_STATUS)? {
        "0" if output.lines().any(|line| line.starts_with("package:/")) => Some(true),
        "1" if output.trim().is_empty() => Some(false),
        _ => None,
    }
}

async fn app_visible(serial: &str) -> Option<bool> {
    let (code, text) = app_query(serial, &["dumpsys", "activity", "-p", "com.uscreen", "activities"]).await?;
    if code != 0 {
        return None;
    }
    parse_app_visibility(&text)
}

/// Android can keep the process and foreground service alive after Back or
/// Home. The Activity owns the control and video connections until onStop.
fn parse_app_visibility(text: &str) -> Option<bool> {
    if !text.lines().any(|line| line.starts_with("ACTIVITY MANAGER ACTIVITIES")) {
        return None;
    }
    let mut observed = false;
    let mut has_activity = false;
    for line in text.lines().map(str::trim_start) {
        has_activity |= line.starts_with("* Hist") && line.contains(" com.uscreen/");
        // New Android releases distinguish requested visibility from the
        // last composed frame. Older releases report it on the keysPaused line.
        let visibility = if line.starts_with("mVisibleRequested=") {
            line.split_whitespace().next()
                .and_then(|field| field.strip_prefix("mVisibleRequested="))
        } else if line.starts_with("keysPaused=") {
            line.split_whitespace().find_map(|field| field.strip_prefix("visible="))
        } else {
            None
        };
        match visibility {
            Some("true") => return Some(true),
            Some("false") => observed = true,
            _ => {}
        }
    }
    if observed || !has_activity { Some(false) } else { None }
}

async fn app_query(serial: &str, args: &[&str]) -> Option<(i32, String)> {
    let mut command = tokio::process::Command::new("adb");
    command.args(["-s", serial, "shell"]).args(args).kill_on_drop(true);
    let out = tokio::time::timeout(std::time::Duration::from_secs(2), command.output())
        .await.ok()?.ok()?;
    if !out.stderr.is_empty() {
        return None;
    }
    Some((out.status.code()?, String::from_utf8_lossy(&out.stdout).into_owned()))
}

/// Measured on a quiet network: the median roughly doubles, but the 95th
/// percentile goes from about 28ms to over 150ms and individual frames have
/// been seen at three quarters of a second. Worth saying out loud, because
/// "it works" and "it is pleasant to draw on" are not the same claim.
fn announce_transport(serial: &str) {
    if transport_of(serial) == Transport::Network {
        warn!("Running over Wi-Fi. Expect occasional stutter — the cable is much steadier.");
    }
}

async fn on_tablet_connected(
    serial: &str,
    video_port: u16,
    input_port: u16,
    auto_launch: bool,
    token: Option<&str>,
) {
    match setup_adb_forwarding(serial, video_port, input_port).await {
        Ok(_) => {
            info!("ADB port forwarding set up ({}, {})", video_port, input_port);
            if auto_launch {
                launch_app(serial, token).await;
            }
        }
        Err(e) => warn!("ADB forwarding failed: {}", e),
    }
}

/// Start (or re-front) the app, handing it the session token as an intent
/// extra. The activity is singleTask, so a running app receives it through
/// onNewIntent rather than being restarted.
///
/// The command goes to `adb shell` on stdin, not as arguments. Anything in
/// argv is readable by every local process for as long as the adb client
/// runs (/proc/<pid>/cmdline is world-readable), which would hand the token
/// to exactly the attacker it exists to keep out — and a failed auth on the
/// control socket can make the daemon spawn this on demand.
async fn launch_app(serial: &str, token: Option<&str>) {
    use tokio::io::AsyncWriteExt;
    let mut cmd = String::from("am start -n com.uscreen/.MainActivity");
    if let Some(t) = token {
        // Hex only, so no quoting is needed and nothing can break out.
        cmd.push_str(" --es token ");
        cmd.push_str(t);
    }
    cmd.push_str(" >/dev/null 2>&1; exit\n");

    let child = tokio::process::Command::new("adb")
        .args(["-s", serial, "shell"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            warn!("Could not run adb: {}", e);
            return;
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(cmd.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }
    match tokio::time::timeout(std::time::Duration::from_secs(15), child.wait()).await {
        Ok(Ok(st)) if st.success() => info!("UScreen app launched on tablet"),
        _ => warn!("Could not launch the app (is it installed?)"),
    }
}

/// Serial of the first fully-online device, or `None`.
///
/// Deliberately not `adb get-state`: that command fails outright with
/// "more than one device/emulator" as soon as a second device (a phone, an
/// emulator) is attached, which used to turn plug-and-play off with no
/// indication of why.
/// How the tablet is reached. Nothing in the pipeline is tied to either — it
/// speaks to whatever adb is connected to — but the difference is worth a
/// dozen milliseconds, so it is worth naming.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Transport {
    Usb,
    Network,
}

impl Transport {
    fn label(self) -> &'static str {
        match self {
            Transport::Usb => "USB",
            Transport::Network => "Wi-Fi",
        }
    }
}

/// A network device's serial is its `host:port`, or — for Android 11's
/// wireless debugging, which adb finds by mDNS — a name like
/// `adb-R52WA0A0KED-aBcDeF._adb-tls-connect._tcp`, which has no colon. A USB
/// serial is neither. That is the whole distinction adb gives us without a
/// second call.
pub fn is_network_serial(serial: &str) -> bool {
    serial.contains(':') || serial.contains("._adb")
}

fn transport_of(serial: &str) -> Transport {
    if is_network_serial(serial) {
        Transport::Network
    } else {
        Transport::Usb
    }
}

/// Pick the tablet to drive, preferring USB.
///
/// Both can be present at once — `adb tcpip` leaves the cable working — and
/// the order adb happens to list them in is not something to hang a latency
/// difference on. USB wins whenever it is there.
fn is_fake_serial(serial: &str) -> bool {
    std::env::var("USCREEN_FAKE_TABLET")
        .map(|f| f.split(',').any(|x| x.trim() == serial))
        .unwrap_or(false)
}

/// Which of the attached devices to drive.
///
/// Stay with the one already in use for as long as it is still attached.
/// adb lists two devices in no fixed order, and taking `first()` on every
/// poll meant that any reshuffle — a phone's USB re-enumerating when its
/// screen sleeps is enough — looked like a different tablet being plugged in:
/// the port forwards moved, the stream on the real tablet froze on its last
/// frame, and the app went black when it reconnected. That is the shape of
/// the black screen in #10, reported with two Samsung devices attached.
///
/// The eligible list already puts USB ahead of network devices.
fn pick_device(devices: &[String], current: Option<&str>) -> Option<String> {
    if let Some(cur) = current {
        if devices.iter().any(|d| d == cur) {
            return Some(cur.to_string());
        }
    }
    devices.first().cloned()
}

fn eligible_tablets(
    devices: Vec<String>,
    app_states: &std::collections::HashMap<String, Option<bool>>,
) -> Vec<String> {
    devices.into_iter()
        .filter(|serial| app_states.get(serial) == Some(&Some(true)) || is_fake_serial(serial))
        .collect()
}

/// Narrow adb's list to the devices to drive: honour `adb_transport`, then
/// keep one entry per physical tablet.
///
/// A tablet with `adb tcpip` running shows up twice, as its USB serial and as
/// `ip:port`. With `max_tablets` above 1 the second entry used to be taken for
/// another tablet and got a pipeline of its own: two helpers on one device,
/// one display never fed, a black screen (#31). `ro.serialno` is the same on
/// both links, so a network entry whose hardware serial is already listed is
/// dropped. The list arrives USB first, so USB wins in `auto`.
async fn select_devices(
    devices: Vec<String>,
    transport: &str,
    hardware_ids: &mut std::collections::HashMap<String, String>,
) -> Vec<String> {
    let devices = filter_by_transport(devices, transport);
    for d in &devices {
        if is_network_serial(d) && !is_fake_serial(d) && !hardware_ids.contains_key(d) {
            let out = tokio::process::Command::new("adb")
                .args(["-s", d, "shell", "getprop", "ro.serialno"])
                .output()
                .await;
            if let Ok(o) = out {
                let id = String::from_utf8_lossy(&o.stdout).trim().to_string();
                if !id.is_empty() {
                    hardware_ids.insert(d.clone(), id);
                }
            }
        }
    }
    hardware_ids.retain(|k, _| devices.contains(k));
    dedupe_by_hardware(devices, hardware_ids)
}

fn filter_by_transport(devices: Vec<String>, transport: &str) -> Vec<String> {
    devices
        .into_iter()
        .filter(|d| match transport {
            "usb" => !is_network_serial(d),
            "wifi" => is_network_serial(d),
            _ => true,
        })
        .collect()
}

/// Keep the first entry of every physical tablet. A USB serial is its own
/// hardware serial; a network entry is looked up in `hardware_ids` and, when
/// the lookup has not worked, stays (better two entries than a lost tablet).
fn dedupe_by_hardware(
    devices: Vec<String>,
    hardware_ids: &std::collections::HashMap<String, String>,
) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    devices
        .into_iter()
        .filter(|d| {
            let id = hardware_ids.get(d).cloned().unwrap_or_else(|| d.clone());
            seen.insert(id)
        })
        .collect()
}

/// Every device in state "device", USB entries first.
async fn adb_devices() -> Option<Vec<String>> {
    let out = tokio::process::Command::new("adb").arg("devices").output().await.ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut ready: Vec<String> = text
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let serial = parts.next()?;
            let state = parts.next()?;
            (state == "device").then(|| serial.to_string())
        })
        .collect();
    ready.sort_by_key(|s| transport_of(s) != Transport::Usb);
    Some(ready)
}

#[allow(dead_code)]
async fn adb_device_serial() -> Option<String> {
    let out = tokio::process::Command::new("adb")
        .arg("devices")
        .output()
        .await
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let ready: Vec<&str> = text
        .lines()
        .skip(1) // "List of devices attached"
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let serial = parts.next()?;
            let state = parts.next()?;
            (state == "device").then_some(serial)
        })
        .collect();

    ready
        .iter()
        .find(|s| transport_of(s) == Transport::Usb)
        .or_else(|| ready.first())
        .map(|s| s.to_string())
}

fn adb_reverse_commands(serial: &str, video_port: u16, input_port: u16) -> [tokio::process::Command; 2] {
    // Android always connects to these device-side ports; only the host
    // listeners change between tablet sessions (or with configured ports).
    [(8890, video_port), (8891, input_port)].map(|(device_port, host_port)| {
        let remote = format!("tcp:{device_port}");
        let local = format!("tcp:{host_port}");
        let mut command = tokio::process::Command::new("adb");
        command.args(["-s", serial, "reverse", &remote, &local]);
        command
    })
}

/// Whether `adb reverse --list` shows the tablet's fixed ports 8890 and 8891
/// pointing at this session's listeners.
fn reverse_present(list: &str, video_port: u16, input_port: u16) -> bool {
    reverse_maps(list, 8890, video_port) && reverse_maps(list, 8891, input_port)
}

fn reverse_maps(list: &str, device: u16, host: u16) -> bool {
    let remote = format!("tcp:{device}");
    let local = format!("tcp:{host}");
    list.lines().any(|line| {
        let mut fields = line.split_whitespace().rev();
        fields.next() == Some(local.as_str())
            && fields.next() == Some(remote.as_str())
            && fields.next().is_some()
    })
}

async fn adb_reverse_list(serial: &str) -> Option<String> {
    let mut command = tokio::process::Command::new("adb");
    command.args(["-s", serial, "reverse", "--list"]).kill_on_drop(true);
    let out = tokio::time::timeout(std::time::Duration::from_secs(2), command.output())
        .await.ok()?.ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A device that stays attached after its session ends must lose only our old
/// forwards before those listener ports can be assigned to another tablet.
async fn release_forwarding(serial: &str, video_port: u16, input_port: u16) -> bool {
    let Some(list) = adb_reverse_list(serial).await else { return false };
    for (device_port, host_port) in [(8890, video_port), (8891, input_port)] {
        if !reverse_maps(&list, device_port, host_port) {
            continue;
        }
        let mut command = tokio::process::Command::new("adb");
        command.args(["-s", serial, "reverse", "--remove", &format!("tcp:{device_port}")])
            .kill_on_drop(true);
        match tokio::time::timeout(std::time::Duration::from_secs(2), command.output()).await {
            Ok(Ok(out)) if out.status.success() => {}
            _ => return false,
        }
    }
    true
}

/// Reclaim only complete pairs targeting a slot of this daemon. Leave other
/// users of adb reverse, including a different configured port range, alone.
async fn release_stale_forwarding(serial: &str, video_port: u16, input_port: u16, slots: u32) {
    let Some(list) = adb_reverse_list(serial).await else { return };
    for slot in 0..slots {
        // capacity() has already checked that both ports fit in u16.
        let offset = (slot * 2) as u16;
        let (video, input) = (video_port + offset, input_port + offset);
        if reverse_present(&list, video, input) {
            if release_forwarding(serial, video, input).await {
                info!("Removed stale UScreen ADB forwarding on {}", serial);
            }
            break;
        }
    }
}

/// Set the port forwards up again when they have disappeared from a tablet
/// that is still attached. Does nothing when adb cannot answer.
async fn restore_forwarding(serial: &str, video_port: u16, input_port: u16) {
    let Some(list) = adb_reverse_list(serial).await else { return };
    if reverse_present(&list, video_port, input_port) {
        return;
    }
    match setup_adb_forwarding(serial, video_port, input_port).await {
        Ok(_) => info!(
            "ADB port forwarding on {} was gone (adb server restarted?) — set up again",
            serial
        ),
        Err(e) => warn!("ADB forwarding could not be restored on {}: {}", serial, e),
    }
}

async fn setup_adb_forwarding(serial: &str, video_port: u16, input_port: u16) -> Result<()> {
    for mut command in adb_reverse_commands(serial, video_port, input_port) {
        let r = command.output().await?;
        if !r.status.success() {
            anyhow::bail!(
                "adb reverse failed: {}",
                String::from_utf8_lossy(&r.stderr).trim()
            );
        }
    }
    Ok(())
}

/// How long `uscreen stop` waits for a daemon to finish tearing down.
const STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Whether a process is still doing anything. A zombie has already exited.
fn process_running(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{}/stat", pid))
        .ok()
        .and_then(|s| s.rsplit_once(") ").map(|(_, rest)| !rest.starts_with('Z')))
        .unwrap_or(false)
}

/// Stop every daemon of this user and wait until it is gone, so that whatever
/// starts next (the service's `ExecStartPre`, a restart from the settings
/// window) does not run into the one still shutting down.
async fn stop_daemon() -> Result<()> {
    let daemons = other_daemons();
    if daemons.is_empty() {
        info!("uscreen daemon is not running");
    }
    for &pid in &daemons {
        info!("Stopping uscreen daemon (PID: {})", pid);
        unsafe { libc::kill(pid as i32, libc::SIGTERM); }
    }

    let started = std::time::Instant::now();
    while daemons.iter().any(|&pid| process_running(pid)) {
        if started.elapsed() >= STOP_TIMEOUT {
            anyhow::bail!("uscreen daemon did not exit within {:?}", STOP_TIMEOUT);
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    let pid_path = get_pid_path();
    if let Ok(text) = std::fs::read_to_string(&pid_path) {
        // Only a file that no longer names a live daemon is removed.
        let live = text.trim().parse::<u32>().is_ok_and(|p| other_daemons().contains(&p));
        if !live {
            let _ = std::fs::remove_file(&pid_path);
        }
    }
    if !daemons.is_empty() {
        info!("uscreen daemon stopped");
    }
    Ok(())
}

async fn show_status() -> Result<()> {
    let pid_path = get_pid_path();
    let my_pid = std::process::id();

    if pid_path.exists() {
        let pid_str = std::fs::read_to_string(&pid_path)?;
        let pid: u32 = pid_str.trim().parse().unwrap_or(0);

        if pid > 0 && pid != my_pid {
            // Check if the process is actually running
            let proc_path = format!("/proc/{}", pid);
            if std::path::Path::new(&proc_path).exists() {
                println!("uscreen is running (PID: {})", pid);
            } else {
                println!("uscreen is not running (stale PID file)");
                let _ = std::fs::remove_file(&pid_path);
            }
        } else {
            println!("uscreen is not running");
        }
    } else {
        // Fallback: pgrep excluding self
        let pids = other_daemons()
            .iter()
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        if !pids.is_empty() {
            println!("uscreen is running (PID: {})", pids);
        } else {
            println!("uscreen is not running");
        }
    }
    Ok(())
}

async fn list_displays() -> Result<()> {
    println!("=== Available displays ===");
    if let Ok(out) = tokio::process::Command::new("kscreen-doctor")
        .args(["-o"])
        .output()
        .await
    {
        println!("{}", String::from_utf8_lossy(&out.stdout));
    }

    if let Ok(out) = tokio::process::Command::new("wpctl")
        .args(["status"])
        .output()
        .await
    {
        println!("--- PipeWire ---");
        println!("{}", String::from_utf8_lossy(&out.stdout));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_respects_manual_resolution_and_restores_tablet_settings() {
        let current = capture::EncoderSettings {
            width: 1920, height: 1200, width_mm: 0, height_mm: 0, fps: 30,
            encoder: "libx264".into(), bitrate: 30000, quality: 18, stream_scale: 1,
        };
        let mut profile = config::TabletProfile {
            width: 2560, height: 1600, width_mm: 266, height_mm: 166,
            fps: Some(60), ..Default::default()
        };
        for (auto, size) in [(false, (1920, 1200)), (true, (2560, 1600))] {
            let s = settings_for_tablet(&current, &profile, auto);
            assert_eq!((s.width, s.height), size);
            assert_eq!((s.width_mm, s.height_mm, s.fps), (266, 166, 60));
        }
        // Manual mode may never have learned panel dimensions.
        profile.width = 0;
        profile.height = 0;
        assert_eq!(settings_for_tablet(&current, &profile, false), current);
    }

    #[test]
    fn backend_setting_defaults_to_auto_and_sanitizes_unknown_values() {
        for (source, expected) in [
            ("", "auto"),
            ("backend = \"evdi\"", "evdi"),
            ("backend = \"headless\"", "headless"),
            ("backend = \"HEADLESS\"", "headless"),
            ("backend = \"unknown\"", "auto"),
        ] {
            let mut config: config::FileConfig = toml::from_str(source).unwrap();
            config.sanitize();
            assert_eq!(config.backend, expected, "source: {source}");
        }
    }

    #[test]
    fn automatic_tablet_limit_is_default_and_numbers_round_trip() {
        for (source, expected) in [
            ("", toml::Value::String("auto".into())),
            ("max_tablets = \"auto\"", toml::Value::String("auto".into())),
            ("max_tablets = 3", toml::Value::Integer(3)),
        ] {
            let mut config: config::FileConfig = toml::from_str(source).unwrap();
            config.sanitize();
            let serialized = toml::Value::try_from(config).unwrap();
            assert_eq!(serialized["max_tablets"], expected);
        }
        assert_eq!(config::TabletLimit::Auto.capacity(6, 8890, 8891), 6);
        assert_eq!(config::TabletLimit::Fixed(3).capacity(6, 8890, 8891), 3);
        assert_eq!(config::TabletLimit::Auto.capacity(0, 8890, 8891), 0);
        assert_eq!(config::TabletLimit::Auto.capacity(6, 8890, 8892), 1);
        assert_eq!(config::TabletLimit::Auto.capacity(6, 65532, 65533), 2);
    }

    #[test]
    fn a_device_without_the_app_cannot_take_a_tablet_slot() {
        let devices = ["spare-pad", "left", "s5e", "unknown", "right"].map(String::from).into();
        let app_states = std::collections::HashMap::from([
            ("spare-pad".into(), Some(false)),
            ("left".into(), Some(true)),
            ("s5e".into(), Some(true)),
            ("unknown".into(), None),
            ("right".into(), Some(true)),
        ]);
        let tablets = eligible_tablets(devices, &app_states);
        assert_eq!(tablets, ["left", "s5e", "right"]);
        assert_eq!(pick_device(&tablets, Some("s5e")).as_deref(), Some("s5e"));
        assert_eq!(pick_device(&tablets, None).as_deref(), Some("left"));
    }

    #[test]
    fn android_user_id_parsing_accepts_only_non_negative_integers() {
        assert_eq!(parse_android_user_id("0\n"), Some(0));
        assert_eq!(parse_android_user_id("10\r\n"), Some(10));
        assert_eq!(parse_android_user_id("  12  "), Some(12));
        for invalid in ["", "   ", "-1", "+0", "current", "10 extra", "0\nwarning", "99999999999999999999"] {
            assert_eq!(parse_android_user_id(invalid), None, "{invalid:?}");
        }
    }

    #[test]
    fn package_probe_command_uses_numeric_user_or_falls_back_unqualified() {
        assert_eq!(
            package_probe_command(Some(0)),
            format!("pm path --user 0 com.uscreen; printf '\\n{PACKAGE_PROBE_STATUS}%s\\n' \"$?\"")
        );
        assert_eq!(
            package_probe_command(Some(10)),
            format!("pm path --user 10 com.uscreen; printf '\\n{PACKAGE_PROBE_STATUS}%s\\n' \"$?\"")
        );
        assert_eq!(
            package_probe_command(None),
            format!("pm path com.uscreen; printf '\\n{PACKAGE_PROBE_STATUS}%s\\n' \"$?\"")
        );
    }

    #[test]
    fn package_probe_requires_a_complete_android_reply() {
        for (reply, expected) in [
            ("package:/data/app/base.apk\r\n\r\nUSCREEN_PACKAGE_STATUS=0\r\n", Some(true)),
            ("package:/data/app/base.apk\npackage:/data/app/split.apk\n\nUSCREEN_PACKAGE_STATUS=0\n", Some(true)),
            ("\r\nUSCREEN_PACKAGE_STATUS=1\r\n", Some(false)),
            ("", None),
            ("package:/data/app/base.apk\n", None),
            ("\nUSCREEN_PACKAGE_STATUS=0\n", None),
            ("warning\n\nUSCREEN_PACKAGE_STATUS=1\n", None),
            ("\nUSCREEN_PACKAGE_STATUS=127\n", None),
            ("\nUSCREEN_PACKAGE_STATUS=", None),
            ("\nUSCREEN_PACKAGE_STATUS=1", None),
            ("\nUSCREEN_PACKAGE_STATUS=1\ntrailing output\n", None),
        ] {
            assert_eq!(parse_package_probe_result(reply), expected, "{reply:?}");
        }
    }

    #[test]
    fn manual_slots_follow_app_visibility_even_if_the_process_lives_on() {
        let header = "ACTIVITY MANAGER ACTIVITIES (dumpsys activity activities)\n";
        let record = "    * Hist  #0: ActivityRecord{123 u0 com.uscreen/.MainActivity t1 d0}\n";
        for (details, expected) in [
            ("mVisibleRequested=true mVisible=true mClientVisible=true", Some(true)),
            ("mVisibleRequested=false mVisible=true mClientVisible=true", Some(false)),
            ("keysPaused=false inHistory=true visible=true sleeping=false", Some(true)),
            ("keysPaused=false inHistory=true visible=false sleeping=false", Some(false)),
            ("state=UNKNOWN", None),
        ] {
            assert_eq!(parse_app_visibility(&format!("{header}{record}      {details}")), expected);
        }
        assert_eq!(parse_app_visibility(header), Some(false));
        assert_eq!(parse_app_visibility("Permission Denial: cannot dump activity"), None);
    }

    #[test]
    fn adb_reverse_keeps_android_ports_fixed_for_each_host_session() {
        for (video, input) in [(8890, 8891), (8892, 8893), (8894, 8895), (9000, 9001)] {
            let commands = adb_reverse_commands("test-tablet", video, input);
            for (command, device, host) in [(&commands[0], 8890, video), (&commands[1], 8891, input)] {
                let args: Vec<_> = command.as_std().get_args().map(|a| a.to_str().unwrap()).collect();
                assert_eq!(args, ["-s", "test-tablet", "reverse", &format!("tcp:{device}"), &format!("tcp:{host}")]);
            }
        }
    }

    #[test]
    fn tells_network_serials_from_usb_ones() {
        assert!(is_network_serial("192.168.1.20:5555"));
        assert!(is_network_serial("adb-R52WA0A0KED-aBcDeF._adb-tls-connect._tcp"));
        assert!(is_network_serial("adb-R52WA0A0KED-aBcDeF._adb-tls-pairing._tcp"));
        assert!(!is_network_serial("R52WA0A0KED"));
        assert!(!is_network_serial("emulator-5554"));
    }

    #[test]
    fn reverse_list_is_checked_for_both_ports() {
        let both = "UsbFfs tcp:8890 tcp:8890\nUsbFfs tcp:8891 tcp:8891\n";
        assert!(reverse_present(both, 8890, 8891));
        assert!(!reverse_present("", 8890, 8891));
        assert!(!reverse_present("UsbFfs tcp:8890 tcp:8890\n", 8890, 8891));
        // A second tablet keeps the device-side ports and moves the host side.
        let second = "UsbFfs tcp:8890 tcp:8892\nUsbFfs tcp:8891 tcp:8893\n";
        assert!(reverse_present(second, 8892, 8893));
        assert!(!reverse_present(second, 8890, 8891));
        let partial = "UsbFfs tcp:8890 tcp:8892\nUsbFfs tcp:8891 tcp:8897\n";
        assert!(reverse_maps(partial, 8890, 8892));
        assert!(!reverse_maps(partial, 8891, 8893));
    }

    #[test]
    fn one_tablet_over_usb_and_wifi_is_listed_once() {
        let devices = vec!["R52W10ABCDE".to_string(), "192.168.1.20:5555".to_string()];
        let ids = std::collections::HashMap::from([(
            "192.168.1.20:5555".to_string(),
            "R52W10ABCDE".to_string(),
        )]);
        assert_eq!(dedupe_by_hardware(devices, &ids), vec!["R52W10ABCDE".to_string()]);
    }

    #[test]
    fn different_tablets_and_unresolved_entries_are_kept() {
        let devices = vec![
            "AAA".to_string(),
            "BBB".to_string(),
            "192.168.1.20:5555".to_string(),
            "192.168.1.21:5555".to_string(),
        ];
        let ids = std::collections::HashMap::from([(
            "192.168.1.20:5555".to_string(),
            "CCC".to_string(),
        )]);
        assert_eq!(dedupe_by_hardware(devices.clone(), &ids), devices);
    }

    #[test]
    fn transport_setting_filters_the_list() {
        let devices = vec!["AAA".to_string(), "10.0.0.2:5555".to_string()];
        assert_eq!(filter_by_transport(devices.clone(), "usb"), vec!["AAA".to_string()]);
        assert_eq!(filter_by_transport(devices.clone(), "wifi"), vec!["10.0.0.2:5555".to_string()]);
        assert_eq!(filter_by_transport(devices.clone(), "auto"), devices);
        assert_eq!(transport_of("R52WA0A0KED"), Transport::Usb);
        assert_eq!(transport_of("adb-X-y._adb-tls-connect._tcp"), Transport::Network);
    }
}
