#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

#[path = "../../shared/backend.rs"]
mod backend;
#[path = "../../shared/tablet_limit.rs"]
mod tablet_limit;
use backend::Backend;
use tablet_limit::TabletLimit;

/// Mirror of the daemon's config file (~/.config/uscreen/config.toml).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
struct FileConfig {
    encoder: String,
    fps: u32,
    bitrate: u32,
    width: u32,
    height: u32,
    quality: u32,
    stream_scale: u32,
    pen_only: bool,
    /// Which side of the desktop the virtual screen sits on. Kept here even
    /// though this window does not need it for anything else: the GUI writes
    /// the whole file back, so a field it does not know about is a field it
    /// silently erases.
    position: String,
    ten_bit: bool,
    require_token: bool,
    check_updates: bool,
    max_tablets: TabletLimit,
    /// `ip:port` remembered by `uscreen wifi`. Same rule as `position`: the
    /// GUI rewrites the whole file, so leaving this out wiped the Wi-Fi
    /// setup on every save.
    wifi_address: String,
    /// Mirrors the daemon's field; see the rule above about unknown fields.
    backend: String,
    /// Mirrors the daemon's field; see the rule above about unknown fields.
    adb_transport: String,
    /// Mirrors the daemon's field; see the rule above about unknown fields.
    vaapi_device: String,
    /// Per-tablet profiles. The GUI does not edit them, but it rewrites the
    /// whole file, so a field it does not know is a field it deletes.
    #[serde(default)]
    tablets: toml::value::Table,
    /// Mirrors the daemon's field; see the rule above about unknown fields.
    pointer_handoff: bool,
    /// Mirrors the daemon's field; see the rule above about unknown fields.
    follow_rotation: bool,
    auto_resolution: bool,
    video_port: u16,
    input_port: u16,
    auto_launch_app: bool,
}

impl Default for FileConfig {
    fn default() -> Self {
        Self {
            encoder: "h264_nvenc".into(),
            fps: 60,
            bitrate: 20000,
            width: 2960,
            height: 1848,
            quality: DEFAULT_QUALITY,
            stream_scale: 1,
            pen_only: false,
            position: "right".into(),
            ten_bit: false,
            require_token: true,
            check_updates: true,
            max_tablets: TabletLimit::Auto,
            wifi_address: String::new(),
            backend: "auto".into(),
            adb_transport: "auto".into(),
            vaapi_device: String::new(),
            tablets: toml::value::Table::new(),
            pointer_handoff: true,
            follow_rotation: false,
            auto_resolution: true,
            video_port: 8890,
            input_port: 8891,
            auto_launch_app: true,
        }
    }
}

fn config_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join(".config/uscreen/config.toml")
}

// Kept in sync with `host/src/config.rs`. TODO: share that module instead of
// mirroring it here — the duplication is what let these drift in the first place.
const MAX_BITRATE_KBPS: u32 = 60_000;
const MIN_BITRATE_KBPS: u32 = 1_000;
const MAX_FPS: u32 = 90;
const MIN_FPS: u32 = 10;
const DEFAULT_QUALITY: u32 = 18;
const MIN_QUALITY: u32 = 12;
const MAX_QUALITY: u32 = 32;

impl FileConfig {
    fn load() -> Self {
        let mut cfg: Self = std::fs::read_to_string(config_path())
            .ok()
            .and_then(|t| toml::from_str(&t).ok())
            .unwrap_or_default();
        // Older installs persisted 200 Mbps / 90 fps pushed from the tablet.
        // Without this the GUI would display that value and write it straight
        // back on the next save.
        cfg.bitrate = cfg.bitrate.clamp(MIN_BITRATE_KBPS, MAX_BITRATE_KBPS);
        cfg.fps = cfg.fps.clamp(MIN_FPS, MAX_FPS);
        cfg.quality = cfg.quality.clamp(MIN_QUALITY, MAX_QUALITY);
        cfg.stream_scale = cfg.stream_scale.clamp(1, 4);
        cfg.max_tablets.sanitize();
        cfg
    }

    fn save(&self) -> std::io::Result<()> {
        let path = config_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, toml::to_string_pretty(self).unwrap_or_default())
    }
}

/// Whether the systemd user service is enabled, i.e. whether plugging the
/// cable in is enough on its own.
fn autostart_enabled() -> bool {
    Command::new("systemctl")
        .args(["--user", "is-enabled", "uscreen.service"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "enabled")
        .unwrap_or(false)
}

fn set_autostart(on: bool) -> Result<(), String> {
    let verb = if on { "enable" } else { "disable" };
    let out = Command::new("systemctl")
        .args(["--user", verb, "--now", "uscreen.service"])
        .output()
        .map_err(|e| format!("systemctl failed: {}", e))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

#[derive(Default, Clone)]
struct Status {
    daemon_running: bool,
    daemon_pid: u32,
    tablet_connected: bool,
    tablet_model: String,
    /// -1 = evdi module not loaded, otherwise the device count
    evdi_count: i32,
    hyprland_active: bool,
    has_hypr_helper: bool,
    ffmpeg_ok: bool,
    adb_ok: bool,
    autostart: bool,
}

/// Result of evaluating the active display backend and setup requirements for
/// the GUI, using the same preference and backend-selection rules as the daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DisplaySetup {
    backend: Backend,
    /// Whether to show the EVDI setup warning and "Enable virtual display" button.
    needs_evdi_setup: bool,
    /// Non-EVDI setup issue when the Hyprland headless backend was explicitly
    /// requested but cannot run on this session.
    headless_issue: Option<&'static str>,
}

fn evaluate_display_setup(
    config_backend: &str,
    env_backend: Option<&str>,
    evdi_count: i32,
    hyprland_active: bool,
    has_hypr_helper: bool,
) -> DisplaySetup {
    let pref = backend::resolve_preference(None, env_backend, config_backend);
    let has_evdi = evdi_count > 0;
    let resolved = backend::resolve_backend(pref, has_evdi, hyprland_active, has_hypr_helper);
    match resolved {
        Backend::Evdi => DisplaySetup {
            backend: Backend::Evdi,
            needs_evdi_setup: !has_evdi,
            headless_issue: None,
        },
        Backend::Headless => {
            let headless_issue = if !has_hypr_helper {
                Some("Hyprland headless backend is selected, but hypr_helper was not found (build it with `make build-hypr-helper`).")
            } else if !hyprland_active {
                Some("Hyprland headless backend is selected, but no running Hyprland session was detected.")
            } else {
                None
            };
            DisplaySetup {
                backend: Backend::Headless,
                needs_evdi_setup: false,
                headless_issue,
            }
        }
    }
}

fn home() -> String {
    std::env::var("HOME").unwrap_or_default()
}

fn pid_path() -> PathBuf {
    PathBuf::from(format!("{}/.local/share/uscreen/uscreen.pid", home()))
}

fn find_uscreen_bin() -> Option<PathBuf> {
    // The daemon installed beside this window is the one that matches it. A
    // leftover copy in ~/.local/bin must not shadow a packaged update.
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("uscreen");
            if sibling.exists() {
                return Some(sibling);
            }
        }
    }
    let installed = PathBuf::from(format!("{}/.local/bin/uscreen", home()));
    if installed.exists() {
        return Some(installed);
    }
    // Fall back to PATH
    if Command::new("uscreen").arg("--version").output().is_ok() {
        return Some(PathBuf::from("uscreen"));
    }
    None
}

fn command_exists(name: &str) -> bool {
    Command::new("which")
        .arg(name)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[allow(clippy::field_reassign_with_default)]
fn poll_status() -> Status {
    let mut s = Status::default();

    s.evdi_count = std::fs::read_to_string("/sys/devices/evdi/count")
        .ok()
        .and_then(|t| t.trim().parse::<i32>().ok())
        .unwrap_or(-1);
    s.hyprland_active = backend::hyprland_active();
    s.has_hypr_helper = backend::find_hypr_helper(None, None).is_some();
    s.ffmpeg_ok = command_exists("ffmpeg");
    s.autostart = autostart_enabled();
    s.adb_ok = command_exists("adb");

    if let Ok(pid_str) = std::fs::read_to_string(pid_path()) {
        if let Ok(pid) = pid_str.trim().parse::<u32>() {
            if PathBuf::from(format!("/proc/{}", pid)).exists() {
                s.daemon_running = true;
                s.daemon_pid = pid;
            }
        }
    }

    // Not `adb get-state`: it fails outright as soon as two devices are
    // reachable, which is the normal state with `adb tcpip` in use - the
    // window would have said "no tablet" while the daemon was streaming.
    if let Ok(out) = Command::new("adb").args(["devices", "-l"]).output() {
        let text = String::from_utf8_lossy(&out.stdout);
        let ready: Vec<&str> = text
            .lines()
            .skip(1)
            .filter(|l| l.split_whitespace().nth(1) == Some("device"))
            .collect();
        // Prefer the USB entry (no colon in the serial), like the daemon does.
        if let Some(line) = ready
            .iter()
            .find(|l| !l.split_whitespace().next().unwrap_or("").contains(':'))
            .or(ready.first())
        {
            s.tablet_connected = true;
            if let Some(model) = line.split_whitespace().find_map(|t| t.strip_prefix("model:")) {
                s.tablet_model = model.replace('_', " ");
            }
        }
    }
    s
}

/// One-time privileged setup via the desktop's graphical password prompt:
/// pre-create an EVDI device now and at every boot.
fn run_system_setup() -> Result<(), String> {
    let script = "set -e; \
        echo 'options evdi initial_device_count=2' > /etc/modprobe.d/uscreen-evdi.conf; \
        printf 'evdi\nuinput\n' > /etc/modules-load.d/uscreen.conf; \
        modprobe uinput || true; modprobe evdi; \
        if [ \"$(cat /sys/devices/evdi/count 2>/dev/null || echo 0)\" = \"0\" ]; then echo 1 > /sys/devices/evdi/add; fi";
    let out = Command::new("pkexec")
        .args(["sh", "-c", script])
        .output()
        .map_err(|e| format!("pkexec failed to run: {}", e))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "Setup failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SystemdUnitState {
    load_state: String,
    active_state: String,
    unit_file_state: String,
    exec_start_path: Option<PathBuf>,
}

impl SystemdUnitState {
    fn is_loaded(&self) -> bool {
        self.load_state == "loaded"
    }

    fn is_active(&self) -> bool {
        matches!(
            self.active_state.as_str(),
            "active" | "activating" | "reloading"
        )
    }

    fn is_enabled(&self) -> bool {
        self.unit_file_state == "enabled"
    }
}

fn parse_systemd_unit_state(output: &str) -> SystemdUnitState {
    let mut state = SystemdUnitState::default();
    for line in output.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "LoadState" => state.load_state = value.to_string(),
            "ActiveState" => state.active_state = value.to_string(),
            "UnitFileState" => state.unit_file_state = value.to_string(),
            "ExecStart" => {
                if let Some(rest) = value.split("path=").nth(1) {
                    let path = rest.split([';', '}']).next().unwrap_or("").trim();
                    if !path.is_empty() {
                        state.exec_start_path = Some(PathBuf::from(path));
                    }
                }
            }
            _ => {}
        }
    }
    state
}

fn same_binary_path(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}

fn should_use_systemd_for_stop(state: &SystemdUnitState) -> bool {
    state.is_loaded() && state.is_active()
}

fn should_use_systemd_for_start(state: &SystemdUnitState, uscreen_bin: Option<&Path>) -> bool {
    if !state.is_loaded() {
        return false;
    }
    if state.is_active() || state.is_enabled() {
        return true;
    }
    match (state.exec_start_path.as_deref(), uscreen_bin) {
        (Some(unit_bin), Some(bin)) => same_binary_path(unit_bin, bin),
        _ => false,
    }
}

fn should_use_systemd_for_restart(state: &SystemdUnitState, uscreen_bin: Option<&Path>) -> bool {
    should_use_systemd_for_stop(state) || should_use_systemd_for_start(state, uscreen_bin)
}

fn systemd_unit_state() -> Option<SystemdUnitState> {
    let out = Command::new("systemctl")
        .args([
            "--user",
            "show",
            "--property=LoadState,ActiveState,UnitFileState,ExecStart",
            "uscreen.service",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(parse_systemd_unit_state(&String::from_utf8_lossy(&out.stdout)))
}

fn run_systemctl_user(action: &str) -> Result<(), String> {
    let out = Command::new("systemctl")
        .args(["--user", action, "uscreen.service"])
        .output()
        .map_err(|e| format!("systemctl failed: {}", e))?;
    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if stderr.is_empty() {
            format!("systemctl --user {} uscreen.service failed: {}", action, out.status)
        } else {
            stderr
        })
    }
}

fn pid_file_running() -> bool {
    std::fs::read_to_string(pid_path())
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .is_some_and(|pid| PathBuf::from(format!("/proc/{}", pid)).exists())
}

fn start_daemon() -> Result<(), String> {
    let bin = find_uscreen_bin();
    if let Some(state) = systemd_unit_state() {
        if should_use_systemd_for_start(&state, bin.as_deref()) {
            return run_systemctl_user("start");
        }
    }
    let bin = bin.ok_or("uscreen binary not found — run `make install`")?;
    let log_dir = PathBuf::from(format!("{}/.local/share/uscreen", home()));
    let _ = std::fs::create_dir_all(&log_dir);
    let log = std::fs::File::create(log_dir.join("daemon.log")).map_err(|e| e.to_string())?;
    let log_err = log.try_clone().map_err(|e| e.to_string())?;
    let mut child = Command::new(bin)
        .arg("start")
        .stdout(log)
        .stderr(log_err)
        .stdin(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed to start daemon: {}", e))?;
    // The daemon detaches and keeps running in the background, but the
    // std::process::Child handle must still be waited on or the kernel
    // leaves a zombie behind once it exits. Reap it on a background thread
    // instead of blocking the GUI.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn stop_daemon() -> Result<(), String> {
    if let Some(state) = systemd_unit_state() {
        if should_use_systemd_for_stop(&state) {
            run_systemctl_user("stop")?;
            if !pid_file_running() {
                return Ok(());
            }
        }
    }
    let bin = find_uscreen_bin().ok_or("uscreen binary not found")?;
    Command::new(bin)
        .arg("stop")
        .output()
        .map_err(|e| format!("Failed to stop daemon: {}", e))?;
    Ok(())
}

/// The daemon runs as the systemd user service right now.
fn service_active() -> bool {
    Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", "uscreen.service"])
        .status()
        .is_ok_and(|s| s.success())
}

/// Restart the daemon so it reads the new settings. Under the systemd user
/// service systemd does it: stopping the service's daemon from here and
/// starting one of our own left it unmanaged, and when this window had been
/// opened from the tray, systemd cleaned up the stopped service by killing
/// everything still in it — this window and the daemon it had just started.
fn restart_daemon() -> Result<(), String> {
    let bin = find_uscreen_bin();
    let use_systemd = systemd_unit_state()
        .is_some_and(|state| should_use_systemd_for_restart(&state, bin.as_deref()))
        || service_active();
    if use_systemd {
        return run_systemctl_user("restart");
    }
    let _ = stop_daemon();
    std::thread::sleep(Duration::from_millis(500));
    start_daemon()
}

fn check_encoder(encoder: &str, vaapi_device: &str, ten_bit: bool) -> Result<(), String> {
    let bin = find_uscreen_bin().ok_or("uscreen binary not found — run `make install`")?;
    let mut args = vec!["check-encoder", "--vaapi-device", vaapi_device];
    if ten_bit {
        args.push("--ten-bit");
    }
    args.extend(["--", encoder]);
    let out = Command::new(bin)
        .args(&args)
        .output()
        .map_err(|e| format!("Could not check encoder: {}", e))?;
    if out.status.success() {
        Ok(())
    } else {
        let reason = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if reason.is_empty() { format!("Encoder check failed: {}", out.status) } else { reason })
    }
}

struct EncoderCheck {
    cfg: FileConfig,
    file_contents: Result<Vec<u8>, std::io::ErrorKind>,
    restart: bool,
    stale: bool,
    result: mpsc::Receiver<Result<(), String>>,
}

struct App {
    cfg: FileConfig,
    saved_cfg: FileConfig,
    backend_env: Option<String>,
    status: Arc<Mutex<Status>>,
    message: String,
    /// Why the last "Enable virtual display" run failed, shown in the setup box.
    setup_error: String,
    encoder_check: Option<EncoderCheck>,
    encoder_error: Option<String>,
    /// Newer release, if the check made when the window opened found one.
    update: Arc<Mutex<Option<String>>>,
}

const RELEASES_API: &str = "https://api.github.com/repos/majmichu1/UScreen/releases/latest";
const RELEASES_PAGE: &str = "https://github.com/majmichu1/UScreen/releases/latest";

fn os_release_name() -> String {
    std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|t| t.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=").map(|v| v.trim_matches('"').to_string())))
        .unwrap_or_default()
        + " / " + &std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default()
        + " (" + &std::env::var("XDG_SESSION_TYPE").unwrap_or_default() + ")"
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn version_parts(v: &str) -> (u32, u32, u32) {
    let mut it = v.trim().trim_start_matches('v').split('.').map(|p| p.parse().unwrap_or(0));
    (it.next().unwrap_or(0), it.next().unwrap_or(0), it.next().unwrap_or(0))
}

/// One request when the window opens. Reports; never installs.
fn check_for_update() -> Option<String> {
    let out = Command::new("curl")
        .args(["-sS", "--max-time", "4", "-H", "Accept: application/vnd.github+json",
               "-H", concat!("User-Agent: uscreen-gui/", env!("CARGO_PKG_VERSION")), RELEASES_API])
        .output().ok()?;
    if !out.status.success() { return None; }
    let body = String::from_utf8_lossy(&out.stdout);
    let tag = body.split("\"tag_name\"").nth(1)?.split('"').nth(1)?.trim_start_matches('v').to_string();
    (version_parts(&tag) > version_parts(env!("CARGO_PKG_VERSION"))).then_some(tag)
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let cfg = FileConfig::load();
        let backend_env = std::env::var("USCREEN_BACKEND").ok();
        let status = Arc::new(Mutex::new(Status::default()));

        let update = Arc::new(Mutex::new(None));
        if cfg.check_updates {
            let slot = update.clone();
            std::thread::spawn(move || {
                if let Some(v) = check_for_update() {
                    if let Ok(mut g) = slot.lock() { *g = Some(v); }
                }
            });
        }

        // Background poller: daemon + adb state every 2 seconds
        let status_bg = status.clone();
        let repaint_ctx = cc.egui_ctx.clone();
        std::thread::spawn(move || loop {
            let s = poll_status();
            if let Ok(mut guard) = status_bg.lock() {
                *guard = s;
            }
            repaint_ctx.request_repaint();
            std::thread::sleep(Duration::from_secs(2));
        });

        Self {
            saved_cfg: cfg.clone(),
            cfg,
            backend_env,
            status,
            message: String::new(),
            setup_error: String::new(),
            encoder_check: None,
            encoder_error: None,
            update,
        }
    }

    fn apply(&mut self, restart: bool) {
        if self.encoder_check.is_some() {
            return;
        }
        let file_contents = std::fs::read(config_path()).map_err(|e| e.kind());
        if let Err(kind) = file_contents.as_ref() {
            if *kind != std::io::ErrorKind::NotFound {
                self.message = format!("Cannot read settings before checking encoder: {}", kind);
                return;
            }
        }
        let encoder = self.cfg.encoder.clone();
        let vaapi_device = self.cfg.vaapi_device.clone();
        let ten_bit = self.cfg.ten_bit && encoder.contains("hevc");
        let (tx, result) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(check_encoder(&encoder, &vaapi_device, ten_bit));
        });
        self.encoder_check = Some(EncoderCheck {
            cfg: self.cfg.clone(),
            file_contents,
            restart,
            stale: false,
            result,
        });
        self.encoder_error = None;
        self.message = "Checking encoder…".into();
    }

    fn poll_encoder_check(&mut self) {
        let Some(check) = self.encoder_check.as_mut() else { return };
        // Remember intermediate edits too, even if the user changes back.
        check.stale |= self.cfg != check.cfg;
        let result = match check.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("Encoder check stopped without a result".into()),
        };
        let check = self.encoder_check.take().unwrap();
        let file_contents = std::fs::read(config_path()).map_err(|e| e.kind());
        if check.stale || file_contents != check.file_contents {
            self.message = "Settings changed during the encoder check. Apply again.".into();
            return;
        }
        if let Err(reason) = result {
            self.encoder_error = Some(format!(
                "Cannot use {}: {}\n\nSettings were not saved. The running daemon was left unchanged.",
                check.cfg.encoder, reason
            ));
            self.message = "Encoder check failed — settings were not saved".into();
            return;
        }
        match self.cfg.save() {
            Ok(_) => {
                self.saved_cfg = self.cfg.clone();
                self.message = "Settings saved".into();
                if check.restart {
                    match restart_daemon() {
                        Ok(_) => self.message = "Settings saved — daemon restarted".into(),
                        Err(e) => self.message = e,
                    }
                }
            }
            Err(e) => self.message = format!("Save failed: {}", e),
        }
    }
}

fn scale_label(n: u32) -> &'static str {
    match n {
        3 => "Third — very soft",
        _ => "Quarter — very soft",
    }
}

fn status_dot(ui: &mut egui::Ui, on: bool, label: &str, detail: &str) {
    ui.horizontal(|ui| {
        let color = if on {
            egui::Color32::from_rgb(76, 175, 80)
        } else {
            egui::Color32::from_rgb(120, 120, 130)
        };
        let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
        ui.painter().circle_filled(rect.center(), 5.0, color);
        ui.label(egui::RichText::new(label).strong());
        if !detail.is_empty() {
            ui.label(egui::RichText::new(detail).weak());
        }
    });
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_secs(1));
        let status = self.status.lock().map(|s| s.clone()).unwrap_or_default();

        egui::CentralPanel::default().show(ctx, |ui| {
            // The settings run longer than a small window, and longer than a
            // 1080p screen at 100 % once every section is open. Without this
            // egui simply clips: no scrollbar, and the wheel does nothing (#14).
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.add_space(6.0);
            ui.heading(egui::RichText::new("UScreen").size(26.0));
            ui.label(egui::RichText::new("USB second display for your tablet").weak());
            ui.horizontal(|ui| {
                if ui.small_button("Report compatibility").on_hover_text(
                    "Opens a GitHub issue pre-filled with your setup. Nothing is sent until you submit it.").clicked()
                {
                    let body = format!(
                        "Result: \n\nDistribution and desktop: {}\nGPU and encoder: {}\nTablet, Android, stylus: {}\nUScreen version: {}\n\nLatency line from the log (optional):\n\nNotes:\n",
                        os_release_name(), self.cfg.encoder, status.tablet_model, env!("CARGO_PKG_VERSION"));
                    let url = format!(
                        "https://github.com/majmichu1/UScreen/issues/new?template=compatibility.yml&title={}&body={}",
                        urlencode("Compatibility: "), urlencode(&body));
                    let _ = Command::new("xdg-open").arg(url).spawn();
                }
                if ui.small_button("Star on GitHub").clicked() {
                    let _ = Command::new("xdg-open").arg("https://github.com/majmichu1/UScreen").spawn();
                }
            });
            if let Some(v) = self.update.lock().ok().and_then(|g| g.clone()) {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(format!("Update available: {}", v)).strong());
                    if ui.link("open release page").clicked() {
                        let _ = Command::new("xdg-open").arg(RELEASES_PAGE).spawn();
                    }
                });
            }
            ui.add_space(12.0);

            // ----- First-run system setup -----
            let display_setup = evaluate_display_setup(
                &self.saved_cfg.backend,
                self.backend_env.as_deref(),
                status.evdi_count,
                status.hyprland_active,
                status.has_hypr_helper,
            );
            let missing_pkgs = !status.ffmpeg_ok || !status.adb_ok;
            if display_setup.needs_evdi_setup
                || display_setup.headless_issue.is_some()
                || missing_pkgs
            {
                egui::Frame::group(ui.style())
                    .fill(egui::Color32::from_rgb(50, 38, 22))
                    .inner_margin(12.0)
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.label(
                            egui::RichText::new("Setup needed")
                                .strong()
                                .color(egui::Color32::from_rgb(255, 180, 80)),
                        );
                        if missing_pkgs {
                            let mut pkgs = vec![];
                            if !status.ffmpeg_ok {
                                pkgs.push("ffmpeg");
                            }
                            if !status.adb_ok {
                                pkgs.push("android-tools (adb)");
                            }
                            ui.label(format!(
                                "Install with your package manager: {}",
                                pkgs.join(", ")
                            ));
                        }
                        if display_setup.needs_evdi_setup {
                            ui.label(if status.evdi_count < 0 {
                                "The EVDI kernel module is not loaded (install evdi/evdi-dkms)."
                            } else {
                                "The virtual display device needs to be enabled (one time)."
                            });
                            if ui.button("Enable virtual display (asks for password)").clicked()
                            {
                                match run_system_setup() {
                                    Ok(_) => {
                                        self.setup_error.clear();
                                        self.message = "System setup complete".into();
                                    }
                                    Err(e) => self.setup_error = e,
                                }
                            }
                            if !self.setup_error.is_empty() {
                                ui.colored_label(
                                    egui::Color32::from_rgb(220, 90, 90),
                                    &self.setup_error,
                                );
                            }
                        } else if let Some(issue) = display_setup.headless_issue {
                            ui.label(issue);
                        }
                    });
                ui.add_space(10.0);
            }

            // ----- Status -----
            egui::Frame::group(ui.style())
                .inner_margin(12.0)
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    status_dot(
                        ui,
                        status.daemon_running,
                        if status.daemon_running { "Daemon running" } else { "Daemon stopped" },
                        &if status.daemon_running {
                            format!("PID {}", status.daemon_pid)
                        } else {
                            String::new()
                        },
                    );
                    ui.add_space(4.0);
                    status_dot(
                        ui,
                        status.tablet_connected,
                        if status.tablet_connected { "Tablet connected" } else { "No tablet detected" },
                        &status.tablet_model,
                    );
                    if !status.tablet_connected {
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(
                                "Plug in via USB and enable USB debugging on the tablet",
                            )
                            .weak()
                            .size(11.0),
                        );
                    }
                    if display_setup.backend == Backend::Headless
                        && display_setup.headless_issue.is_none()
                    {
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new("Display backend: Hyprland headless")
                                .weak()
                                .size(11.0),
                        );
                    }
                });

            ui.add_space(10.0);

            // ----- Start / Stop -----
            ui.horizontal(|ui| {
                if self.encoder_check.is_some() { ui.disable(); }
                let big = egui::vec2(ui.available_width(), 34.0);
                if status.daemon_running {
                    if ui
                        .add_sized(big, egui::Button::new(egui::RichText::new("Stop").size(16.0)))
                        .clicked()
                    {
                        match stop_daemon() {
                            Ok(_) => self.message = "Daemon stopped".into(),
                            Err(e) => self.message = e,
                        }
                    }
                } else if ui
                    .add_sized(big, egui::Button::new(egui::RichText::new("Start").size(16.0)))
                    .clicked()
                {
                    match start_daemon() {
                        Ok(_) => self.message = "Daemon starting…".into(),
                        Err(e) => self.message = e,
                    }
                }
            });

            ui.add_space(14.0);
            ui.separator();
            ui.add_space(8.0);

            // ----- Settings -----
            ui.label(egui::RichText::new("Settings").strong().size(15.0));
            ui.add_space(8.0);

            egui::Grid::new("settings")
                .num_columns(2)
                .spacing([16.0, 10.0])
                .show(ui, |ui| {
                    ui.label("Encoder");
                    egui::ComboBox::from_id_salt("encoder")
                        .selected_text(match self.cfg.encoder.as_str() {
                            "h264_nvenc" => "NVIDIA H.264 (NVENC)",
                            "hevc_nvenc" => "NVIDIA HEVC (NVENC)",
                            "h264_vaapi" | "vaapih264enc" => "AMD / Intel H.264 (VAAPI)",
                            "hevc_vaapi" => "AMD / Intel HEVC (VAAPI)",
                            "libx264" => "CPU (libx264)",
                            other => other,
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.cfg.encoder,
                                "h264_nvenc".to_string(),
                                "NVIDIA H.264 (NVENC)",
                            );
                            ui.selectable_value(
                                &mut self.cfg.encoder,
                                "hevc_nvenc".to_string(),
                                "NVIDIA HEVC (NVENC)",
                            );
                            ui.selectable_value(
                                &mut self.cfg.encoder,
                                "h264_vaapi".to_string(),
                                "AMD / Intel H.264 (VAAPI)",
                            );
                            ui.selectable_value(
                                &mut self.cfg.encoder,
                                "hevc_vaapi".to_string(),
                                "AMD / Intel HEVC (VAAPI)",
                            );
                            ui.selectable_value(
                                &mut self.cfg.encoder,
                                "libx264".to_string(),
                                "CPU (libx264)",
                            );
                        });
                    ui.end_row();

                    ui.label("Quality");
                    ui.vertical(|ui| {
                        // Shown the intuitive way round — dragging right means
                        // sharper — while the stored value is the encoder's
                        // quantiser, where lower is better.
                        let mut sharpness =
                            (MAX_QUALITY - self.cfg.quality.clamp(MIN_QUALITY, MAX_QUALITY)) as f32;
                        let span = (MAX_QUALITY - MIN_QUALITY) as f32;
                        if ui
                            .add(egui::Slider::new(&mut sharpness, 0.0..=span).show_value(false))
                            .changed()
                        {
                            self.cfg.quality = MAX_QUALITY - sharpness.round() as u32;
                        }
                        ui.label(
                            egui::RichText::new(
                                "This, not the bitrate, sets how sharp text looks",
                            )
                            .weak()
                            .size(11.0),
                        );
                    });
                    ui.end_row();

                    ui.label("Bitrate ceiling");
                    ui.vertical(|ui| {
                        let mut mbps = self.cfg.bitrate as f32 / 1000.0;
                        // Capped at what the USB transport actually sustains:
                        // past that the encoder just outruns the link and the
                        // extra bits turn into queueing delay, not sharpness.
                        if ui
                            .add(egui::Slider::new(&mut mbps, 5.0..=60.0).suffix(" Mbps"))
                            .changed()
                        {
                            self.cfg.bitrate = (mbps * 1000.0) as u32;
                        }
                        ui.label(
                            egui::RichText::new(
                                "Only a cap for bursts — a desktop streams well below it",
                            )
                            .weak()
                            .size(11.0),
                        );
                    });
                    ui.end_row();

                    ui.label("Frame rate");
                    // 120 is not offered: EDID 1.4 stores the pixel clock in 16
                    // bits and 2960x1848@120 overflows it, so the virtual mode
                    // is capped at 90 Hz.
                    egui::ComboBox::from_id_salt("fps")
                        .selected_text(format!("{} fps", self.cfg.fps))
                        .show_ui(ui, |ui| {
                            for f in [30u32, 60, 90] {
                                ui.selectable_value(&mut self.cfg.fps, f, format!("{} fps", f));
                            }
                        });
                    ui.end_row();

                    ui.label("Security");
                    ui.vertical(|ui| {
                        ui.checkbox(&mut self.cfg.require_token, "Require the session token");
                        ui.label(egui::RichText::new(
                            "Off only for an app older than 1.1.0. Without it any local process \
                             can read the screen and inject input.").small().weak());
                    });
                    ui.end_row();

                    ui.label("Updates");
                    ui.checkbox(&mut self.cfg.check_updates, "Check for a newer release on start");
                    ui.end_row();

                    ui.label("Connection");
                    ui.vertical(|ui| {
                        egui::ComboBox::from_id_salt("adb_transport")
                            .selected_text(match self.cfg.adb_transport.as_str() {
                                "usb" => "USB only",
                                "wifi" => "Wi-Fi only",
                                _ => "Automatic (USB first)",
                            })
                            .show_ui(ui, |ui| {
                                for (v, label) in [
                                    ("auto", "Automatic (USB first)"),
                                    ("usb", "USB only"),
                                    ("wifi", "Wi-Fi only"),
                                ] {
                                    ui.selectable_value(&mut self.cfg.adb_transport, v.to_string(), label);
                                }
                            });
                        ui.label(egui::RichText::new(
                            "Which adb link the tablet is driven over. Applies on the next start.")
                            .small().weak());
                    });
                    ui.end_row();

                    ui.label("Position");
                    egui::ComboBox::from_id_salt("position")
                        .selected_text(match self.cfg.position.as_str() {
                            "left" => "Left of the other screens",
                            "above" => "Above the other screens",
                            "below" => "Below the other screens",
                            _ => "Right of the other screens",
                        })
                        .show_ui(ui, |ui| {
                            for (v, label) in [
                                ("right", "Right of the other screens"),
                                ("left", "Left of the other screens"),
                                ("above", "Above the other screens"),
                                ("below", "Below the other screens"),
                            ] {
                                ui.selectable_value(&mut self.cfg.position, v.to_string(), label);
                            }
                        });
                    ui.end_row();

                    ui.label("Colour depth");
                    ui.vertical(|ui| {
                        let hevc = self.cfg.encoder.contains("hevc");
                        ui.add_enabled(
                            hevc,
                            egui::Checkbox::new(&mut self.cfg.ten_bit, "10-bit (HEVC Main10)"),
                        );
                        ui.label(
                            egui::RichText::new(if hevc {
                                "Smooths banding on gradients. The desktop itself is 8-bit, \
                                 so this adds precision, not colour."
                            } else {
                                "Needs the HEVC encoder — H.264 here is 8-bit only."
                            })
                            .small()
                            .weak(),
                        );
                    });
                    ui.end_row();

                    ui.label("Resolution");
                    ui.vertical(|ui| {
                        ui.checkbox(&mut self.cfg.auto_resolution, "Auto (match the tablet)");
                        ui.horizontal(|ui| {
                            ui.add_enabled(
                                !self.cfg.auto_resolution,
                                egui::DragValue::new(&mut self.cfg.width)
                                    .range(640..=8192)
                                    .speed(8),
                            );
                            ui.label("×");
                            ui.add_enabled(
                                !self.cfg.auto_resolution,
                                egui::DragValue::new(&mut self.cfg.height)
                                    .range(480..=8192)
                                    .speed(8),
                            );
                        });
                        if self.cfg.auto_resolution {
                            ui.label(
                                egui::RichText::new(format!(
                                    "currently {} × {}",
                                    self.cfg.width, self.cfg.height
                                ))
                                .weak()
                                .size(11.0),
                            );
                        }
                    });
                    ui.end_row();

                    ui.label("Mode");
                    ui.vertical(|ui| {
                        ui.checkbox(
                            &mut self.cfg.pen_only,
                            "Graphics tablet instead of a second screen",
                        );
                        ui.label(
                            egui::RichText::new(
                                "Nothing is streamed: the pen drives this machine's own \
                                 screen, so there is no display latency at all. Pressure, \
                                 tilt and the eraser still work.",
                            )
                            .weak()
                            .size(11.0),
                        );
                    });
                    ui.end_row();

                    ui.label("Stream detail");
                    ui.vertical(|ui| {
                        egui::ComboBox::from_id_salt("stream_scale")
                            .selected_text(match self.cfg.stream_scale {
                                1 => "Full — sharpest",
                                2 => "Half — lowest latency",
                                n => scale_label(n),
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut self.cfg.stream_scale, 1,
                                    "Full — sharpest");
                                ui.selectable_value(&mut self.cfg.stream_scale, 2,
                                    "Half — lowest latency");
                            });
                        ui.label(
                            egui::RichText::new(
                                "The desktop keeps its full resolution either way. Half sends \
                                 a quarter of the pixels, which the tablet decodes sooner — \
                                 good for games, softer for text.",
                            )
                            .weak()
                            .size(11.0),
                        );
                    });
                    ui.end_row();

                    ui.label("Plug & play");
                    ui.vertical(|ui| {
                        ui.checkbox(
                            &mut self.cfg.auto_launch_app,
                            "Open the app on the tablet automatically",
                        );
                        ui.label(egui::RichText::new(
                            "With app auto-launch on, authorized ADB tablets with UScreen installed can get a slot. \
                             With it off, closing the tablet app frees its slot. USB and Wi-Fi count once per tablet.")
                            .small().weak());
                        ui.horizontal(|ui| {
                            ui.label("Tablet limit");
                            let label = match self.cfg.max_tablets {
                                TabletLimit::Auto => "Automatic".into(),
                                TabletLimit::Fixed(limit) => limit.to_string(),
                            };
                            egui::ComboBox::from_id_salt("tablet_limit")
                                .selected_text(label)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut self.cfg.max_tablets,
                                        TabletLimit::Auto,
                                        "Automatic",
                                    );
                                    for limit in 1..=TabletLimit::MAX_FIXED {
                                        ui.selectable_value(
                                            &mut self.cfg.max_tablets,
                                            TabletLimit::Fixed(limit),
                                            limit.to_string(),
                                        );
                                    }
                                });
                        });
                        ui.label(egui::RichText::new(
                            "Automatic uses the available EVDI displays. A number sets a maximum.")
                            .small().weak());
                        ui.checkbox(
                            &mut self.cfg.pointer_handoff,
                            "Leave the mouse cursor where the pen was lifted",
                        )
                        .on_hover_text(
                            "Off: the pen and touch only drive the tablet's screen, \
                             and the mouse cursor stays wherever it was.",
                        );
                        ui.checkbox(
                            &mut self.cfg.follow_rotation,
                            "Turn the tablet's screen with the tablet",
                        )
                        .on_hover_text(
                            "Held in portrait, the desktop stands up. Follows the tablet's \
                             auto-rotate setting. GNOME on Wayland only for now.",
                        );
                        let mut auto = status.autostart;
                        if ui
                            .add_enabled(self.encoder_check.is_none(),
                                egui::Checkbox::new(&mut auto, "Start UScreen with the desktop"))
                            .changed()
                        {
                            match set_autostart(auto) {
                                Ok(_) => {
                                    self.message = if auto {
                                        "Autostart on — plugging the cable in is now enough".into()
                                    } else {
                                        "Autostart off".into()
                                    }
                                }
                                Err(e) => self.message = e,
                            }
                        }
                    });
                    ui.end_row();
                });

            ui.add_space(12.0);

            let dirty = self.cfg != self.saved_cfg;
            ui.horizontal(|ui| {
                let label = if status.daemon_running {
                    "Apply & restart"
                } else {
                    "Save"
                };
                if ui
                    .add_enabled(dirty && self.encoder_check.is_none(), egui::Button::new(label))
                    .clicked()
                {
                    self.apply(status.daemon_running);
                }
                if dirty && ui.button("Discard").clicked() {
                    self.cfg = self.saved_cfg.clone();
                }
            });

            if !self.message.is_empty() {
                ui.add_space(8.0);
                ui.label(egui::RichText::new(&self.message).weak());
            }

            // In the flow, not pinned to the bottom: a bottom-up layout
            // inside a scroll area put this on top of whatever the last
            // line was — the status message, in the report (#16).
            ui.add_space(12.0);
            ui.label(
                egui::RichText::new(format!("config: {}", config_path().display()))
                    .weak()
                    .size(10.0),
            );
            });
        });
        self.poll_encoder_check();
        if let Some(error) = self.encoder_error.clone() {
            egui::Window::new("Encoder unavailable")
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.colored_label(ui.visuals().warn_fg_color, error);
                    if ui.button("OK").clicked() {
                        self.encoder_error = None;
                    }
                });
        }
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([400.0, 600.0])
            .with_min_inner_size([360.0, 520.0])
            .with_app_id("uscreen")
            // Window icon from the same picture as the launcher and tray, so
            // the task bar shows it even where the theme icon is not installed.
            .with_icon(egui::IconData {
                rgba: include_bytes!("../../packaging/icons/uscreen-64.rgba").to_vec(),
                width: 64,
                height: 64,
            }),
        ..Default::default()
    };
    eframe::run_native(
        "UScreen",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gui_keeps_automatic_tablet_slots_when_saving_other_settings() {
        for (mode, expected) in [
            ("\"auto\"", toml::Value::String("auto".into())),
            ("3", toml::Value::Integer(3)),
        ] {
            let source = format!("max_tablets = {mode}\nbackend = \"headless\"\nencoder = \"libx264\"\nfps = 30\n");
            let mut config: FileConfig = toml::from_str(&source).unwrap();
            assert_eq!(config.encoder, "libx264");
            assert_eq!(config.backend, "headless");
            config.fps = 45;
            let saved = toml::Value::try_from(config).unwrap();
            assert_eq!(saved["max_tablets"], expected);
            assert_eq!(saved["backend"], toml::Value::String("headless".into()));
            assert_eq!(saved["fps"].as_integer(), Some(45));
        }
    }

    fn isolated(name: &str, script: &str) -> bool {
        if std::env::var("USCREEN_ENCODER_TEST_CASE").as_deref() == Ok(name) {
            return true;
        }
        let root = std::env::temp_dir().join(format!("uscreen-{name}-{}", std::process::id()));
        std::fs::create_dir_all(root.join(".local/bin")).unwrap();
        if !script.is_empty() {
            let bin = root.join(".local/bin/uscreen");
            std::fs::write(&bin, script).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let result = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("tests::{name}"), "--nocapture"])
            .env("HOME", &root)
            .env("PATH", &root)
            .env("USCREEN_ENCODER_TEST_CASE", name)
            .status().unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert!(result.success());
        false
    }

    fn app_with_encoder(encoder: &str) -> App {
        let saved = FileConfig { encoder: "libx264".into(), ..FileConfig::default() };
        saved.save().unwrap();
        App {
            cfg: FileConfig { encoder: encoder.into(), ..saved.clone() },
            saved_cfg: saved,
            backend_env: None,
            status: Arc::new(Mutex::new(Status::default())),
            message: String::new(),
            setup_error: String::new(),
            encoder_check: None,
            encoder_error: None,
            update: Arc::new(Mutex::new(None)),
        }
    }

    fn wait_for_check(app: &mut App) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while app.encoder_check.is_some() {
            app.poll_encoder_check();
            assert!(std::time::Instant::now() < deadline, "Encoder check did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn unavailable_encoder_preserves_saved_settings() {
        // Keep HOME and the host executable isolated from the user's daemon.
        if std::env::var_os("USCREEN_ENCODER_TEST_CHILD").is_none() {
            let root = std::env::temp_dir().join(format!("uscreen-encoder-test-{}", std::process::id()));
            std::fs::create_dir_all(root.join(".local/bin")).unwrap();
            let bin = root.join(".local/bin/uscreen");
            std::fs::write(&bin, "#!/bin/sh\necho 'Cannot load libcuda.so.1' >&2\nexit 1\n").unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
            let result = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tests::unavailable_encoder_preserves_saved_settings", "--nocapture"])
                .env("HOME", &root)
                .env("USCREEN_ENCODER_TEST_CHILD", "1")
                .status().unwrap();
            std::fs::remove_dir_all(root).unwrap();
            assert!(result.success());
            return;
        }

        let saved = FileConfig { encoder: "libx264".into(), ..FileConfig::default() };
        saved.save().unwrap();
        let original = std::fs::read(config_path()).unwrap();
        let mut app = App {
            cfg: FileConfig { encoder: "h264_nvenc".into(), ..saved.clone() },
            saved_cfg: saved.clone(),
            backend_env: None,
            status: Arc::new(Mutex::new(Status::default())),
            message: String::new(),
            setup_error: String::new(),
            encoder_check: None,
            encoder_error: None,
            update: Arc::new(Mutex::new(None)),
        };
        app.apply(false);
        assert_eq!(std::fs::read(config_path()).unwrap(), original,
            "An unchecked encoder must not replace the saved config");
        assert_eq!(app.saved_cfg, saved);
    }

    #[test]
    fn failed_check_warns_without_restarting() {
        if !isolated("failed_check_warns_without_restarting", "#!/bin/sh\nif [ \"$1\" = check-encoder ]; then\n echo 'Cannot load libcuda.so.1' >&2\n exit 1\nfi\necho \"$1\" >> \"$HOME/daemon-actions\"\n") { return; }
        let mut app = app_with_encoder("h264_nvenc");
        let original = std::fs::read(config_path()).unwrap();
        app.apply(true);
        wait_for_check(&mut app);
        let warning = app.encoder_error.as_deref().expect("A visible warning is required");
        assert!(warning.contains("h264_nvenc") && warning.contains("Cannot load libcuda.so.1"));
        assert_eq!(std::fs::read(config_path()).unwrap(), original);
        assert_eq!(app.saved_cfg.encoder, "libx264");
        assert!(!PathBuf::from(home()).join("daemon-actions").exists());
    }

    /// A fake `systemctl` on the isolated PATH: `is-active` answers
    /// `active_code`, every call is written down.
    fn fake_systemctl(active_code: i32) {
        let path = PathBuf::from(std::env::var("PATH").unwrap()).join("systemctl");
        std::fs::write(&path, format!(
            "#!/bin/sh\necho \"$*\" >> \"$HOME/systemctl-calls\"\nif [ \"$2\" = is-active ]; then exit {active_code}; fi\nexit 0\n"
        )).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn written(file: &str) -> String {
        std::fs::read_to_string(PathBuf::from(home()).join(file)).unwrap_or_default()
    }

    #[test]
    fn restart_goes_through_systemd_when_the_service_runs() {
        if !isolated("restart_goes_through_systemd_when_the_service_runs",
            "#!/bin/sh\necho \"$1\" >> \"$HOME/daemon-actions\"\nexit 0\n") { return; }
        fake_systemctl(0);
        let mut app = app_with_encoder("h264_nvenc");
        app.apply(true);
        wait_for_check(&mut app);
        assert!(written("systemctl-calls").contains("--user restart uscreen.service"));
        // Neither stopped nor started by hand: that is what left the window
        // and the new daemon to be killed with the service.
        let actions = written("daemon-actions");
        assert!(!actions.lines().any(|a| a == "stop" || a == "start"), "{actions}");
    }

    #[test]
    fn restart_by_hand_without_the_service() {
        if !isolated("restart_by_hand_without_the_service",
            "#!/bin/sh\necho \"$1\" >> \"$HOME/daemon-actions\"\nexit 0\n") { return; }
        fake_systemctl(3);
        let mut app = app_with_encoder("h264_nvenc");
        app.apply(true);
        wait_for_check(&mut app);
        assert!(!written("systemctl-calls").contains("restart"));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !written("daemon-actions").lines().any(|a| a == "start") {
            assert!(std::time::Instant::now() < deadline, "the daemon was not started again");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(written("daemon-actions").lines().any(|a| a == "stop"));
    }

    #[test]
    fn successful_check_saves_the_selection() {
        if !isolated("successful_check_saves_the_selection", "#!/bin/sh\nexit 0\n") { return; }
        let mut app = app_with_encoder("h264_nvenc");
        app.apply(false);
        wait_for_check(&mut app);
        assert_eq!(FileConfig::load().encoder, "h264_nvenc");
        assert_eq!(app.saved_cfg, app.cfg);
        assert!(app.encoder_error.is_none());
    }

    #[test]
    fn edits_during_slow_check_discard_the_result() {
        if !isolated("edits_during_slow_check_discard_the_result", "#!/bin/sh\n/usr/bin/sleep 1\nexit 0\n") { return; }
        let mut app = app_with_encoder("h264_nvenc");
        let original = std::fs::read(config_path()).unwrap();
        let started = std::time::Instant::now();
        app.apply(false);
        assert!(started.elapsed() < Duration::from_millis(500), "Checking must not block the GUI thread");
        app.cfg.bitrate = 30_000;
        app.poll_encoder_check();
        app.cfg.bitrate = 20_000;
        wait_for_check(&mut app);
        assert_eq!(std::fs::read(config_path()).unwrap(), original);
        assert_eq!(app.saved_cfg.encoder, "libx264");
        assert!(app.message.contains("Apply again"));
    }

    #[test]
    fn missing_host_warns_without_saving() {
        if !isolated("missing_host_warns_without_saving", "") { return; }
        let mut app = app_with_encoder("h264_nvenc");
        app.apply(false);
        wait_for_check(&mut app);
        assert!(app.encoder_error.as_deref().unwrap().contains("uscreen binary not found"));
        assert_eq!(FileConfig::load().encoder, "libx264");
    }

    #[test]
    fn review_probe_passes_the_exact_gui_device() {
        if !isolated("review_probe_passes_the_exact_gui_device", "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$HOME/probe-args\"\nexit 1\n") { return; }
        let mut app = app_with_encoder("h264_vaapi");
        let mut disk = FileConfig::load();
        disk.vaapi_device = "/dev/dri/renderD129".into();
        disk.save().unwrap();
        let original = std::fs::read(config_path()).unwrap();
        for device in ["/dev/dri/renderD128", ""] {
            app.cfg.vaapi_device = device.into();
            app.apply(false);
            wait_for_check(&mut app);
            assert_eq!(std::fs::read_to_string(PathBuf::from(home()).join("probe-args")).unwrap(),
                format!("check-encoder\n--vaapi-device\n{device}\n--\nh264_vaapi\n"));
            assert_eq!(std::fs::read(config_path()).unwrap(), original);
        }
    }

    #[test]
    fn probe_passes_ten_bit_only_for_hevc() {
        if !isolated("probe_passes_ten_bit_only_for_hevc", "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$HOME/probe-args\"\nexit 1\n") { return; }
        let mut app = app_with_encoder("hevc_vaapi");
        app.cfg.ten_bit = true;
        app.apply(false);
        wait_for_check(&mut app);
        assert_eq!(
            std::fs::read_to_string(PathBuf::from(home()).join("probe-args")).unwrap(),
            "check-encoder\n--vaapi-device\n\n--ten-bit\n--\nhevc_vaapi\n"
        );
    }

    #[test]
    fn review_concurrent_disk_updates_are_preserved() {
        if !isolated("review_concurrent_disk_updates_are_preserved", "#!/bin/sh\n/usr/bin/sleep 1\nexit 0\n") { return; }
        let mut app = app_with_encoder("h264_vaapi");
        app.cfg.vaapi_device = "/dev/dri/renderD128".into();
        app.apply(false);
        let mut external = FileConfig::load();
        external.vaapi_device = "/dev/dri/renderD129".into();
        external.save().unwrap();
        let original = std::fs::read(config_path()).unwrap();
        wait_for_check(&mut app);
        assert_eq!(std::fs::read(config_path()).unwrap(), original,
            "An asynchronous check must not overwrite a configuration written during its probe");
        assert_eq!(app.saved_cfg.vaapi_device, "");
        assert!(app.message.contains("Apply again"));
    }

    #[test]
    fn review_autostart_is_disabled_during_a_probe() {
        if !isolated("review_autostart_is_disabled_during_a_probe", "") { return; }
        let mut app = app_with_encoder("libx264");
        app.status.lock().unwrap().autostart = true;
        let (_tx, result) = mpsc::channel();
        app.encoder_check = Some(EncoderCheck {
            cfg: app.cfg.clone(),
            file_contents: std::fs::read(config_path()).map_err(|e| e.kind()),
            restart: true, stale: false, result,
        });
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut frame = eframe::Frame::_new_kittest();
        for checking in [true, false] {
            if !checking { app.encoder_check = None; }
            let output = ctx.run(egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 3000.0))),
                ..Default::default()
            }, |ctx| eframe::App::update(&mut app, ctx, &mut frame));
            let tree = output.platform_output.accesskit_update.unwrap();
            let checkbox = tree.nodes.iter().map(|(_, node)| node)
                .find(|node| node.label() == Some("Start UScreen with the desktop"))
                .expect("Autostart checkbox must be present in the rendered UI");
            assert_eq!(checkbox.is_disabled(), checking,
                "Autostart must not stop the daemon underneath an in-flight Apply & restart");
        }
    }

    #[test]
    fn evdi_setup_banner_follows_daemon_backend_selection() {
        // Non-Hyprland with no EVDI -> always needs EVDI setup (helper irrelevant).
        for evdi_count in [-1, 0] {
            for has_helper in [false, true] {
                let setup = evaluate_display_setup("auto", None, evdi_count, false, has_helper);
                assert_eq!(setup.backend, Backend::Evdi);
                assert!(setup.needs_evdi_setup);
                assert!(setup.headless_issue.is_none());
            }
        }

        // Hyprland + hypr_helper + no EVDI -> headless backend suppresses EVDI setup.
        for evdi_count in [-1, 0] {
            let setup = evaluate_display_setup("auto", None, evdi_count, true, true);
            assert_eq!(setup.backend, Backend::Headless);
            assert!(!setup.needs_evdi_setup);
            assert!(setup.headless_issue.is_none());
        }

        // Hyprland + hypr_helper missing + no EVDI -> falls back to EVDI setup.
        for evdi_count in [-1, 0] {
            let setup = evaluate_display_setup("auto", None, evdi_count, true, false);
            assert_eq!(setup.backend, Backend::Evdi);
            assert!(setup.needs_evdi_setup);
            assert!(setup.headless_issue.is_none());
        }

        // Forced EVDI (config or env) keeps EVDI setup even on Hyprland with hypr_helper.
        for (cfg, env) in [("evdi", None), ("auto", Some("evdi")), ("headless", Some("evdi"))] {
            let setup = evaluate_display_setup(cfg, env, -1, true, true);
            assert_eq!(setup.backend, Backend::Evdi);
            assert!(setup.needs_evdi_setup);
            assert!(setup.headless_issue.is_none());
        }

        // Forced headless (config or env) with Hyprland + helper suppresses EVDI setup.
        for (cfg, env, evdi_count) in [
            ("headless", None, -1),
            ("auto", Some("headless"), -1),
            ("evdi", Some("headless"), -1),
            ("headless", None, 2),
        ] {
            let setup = evaluate_display_setup(cfg, env, evdi_count, true, true);
            assert_eq!(setup.backend, Backend::Headless);
            assert!(!setup.needs_evdi_setup);
            assert!(setup.headless_issue.is_none());
        }

        // Forced headless without hypr_helper or outside Hyprland never prompts for EVDI,
        // and reports the missing headless prerequisite instead.
        let missing_helper = evaluate_display_setup("headless", None, -1, true, false);
        assert_eq!(missing_helper.backend, Backend::Headless);
        assert!(!missing_helper.needs_evdi_setup);
        assert!(missing_helper.headless_issue.is_some_and(|s| s.contains("hypr_helper")));

        let no_hyprland = evaluate_display_setup("headless", None, -1, false, true);
        assert_eq!(no_hyprland.backend, Backend::Headless);
        assert!(!no_hyprland.needs_evdi_setup);
        assert!(no_hyprland.headless_issue.is_some_and(|s| s.contains("Hyprland")));

        // EVDI already available -> EVDI backend selected with no EVDI setup banner.
        for hyprland_active in [false, true] {
            for cfg in ["auto", "evdi"] {
                let setup = evaluate_display_setup(cfg, None, 2, hyprland_active, true);
                assert_eq!(setup.backend, Backend::Evdi);
                assert!(!setup.needs_evdi_setup);
                assert!(setup.headless_issue.is_none());
            }
        }

        // Empty or unknown USCREEN_BACKEND falls through to config.toml.
        let fallback = evaluate_display_setup("headless", Some("bogus"), -1, true, true);
        assert_eq!(fallback.backend, Backend::Headless);
        assert!(!fallback.needs_evdi_setup);
        let fallback_evdi = evaluate_display_setup("evdi", Some(""), -1, true, true);
        assert_eq!(fallback_evdi.backend, Backend::Evdi);
        assert!(fallback_evdi.needs_evdi_setup);
    }

    fn render_texts(app: &mut App) -> Vec<String> {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut frame = eframe::Frame::_new_kittest();
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 3000.0),
                )),
                ..Default::default()
            },
            |ctx| eframe::App::update(app, ctx, &mut frame),
        );
        output
            .platform_output
            .accesskit_update
            .unwrap()
            .nodes
            .into_iter()
            .flat_map(|(_, node)| {
                [
                    node.label().map(str::to_owned),
                    node.value().map(str::to_owned),
                ]
                .into_iter()
                .flatten()
            })
            .collect()
    }

    fn app_with_status(config_backend: &str, backend_env: Option<&str>, status: Status) -> App {
        let cfg = FileConfig {
            backend: config_backend.into(),
            ..FileConfig::default()
        };
        App {
            saved_cfg: cfg.clone(),
            cfg,
            backend_env: backend_env.map(str::to_owned),
            status: Arc::new(Mutex::new(status)),
            message: String::new(),
            setup_error: String::new(),
            encoder_check: None,
            encoder_error: None,
            update: Arc::new(Mutex::new(None)),
        }
    }

    #[test]
    fn evdi_setup_banner_is_suppressed_in_ui_when_hyprland_headless_is_active() {
        const EVDI_MSG: &str = "The EVDI kernel module is not loaded (install evdi/evdi-dkms).";
        const EVDI_BTN: &str = "Enable virtual display (asks for password)";
        const HEADLESS_STATUS: &str = "Display backend: Hyprland headless";

        // Hyprland + hypr_helper + no EVDI -> EVDI banner & button hidden, headless status shown.
        let mut headless_app = app_with_status(
            "auto",
            None,
            Status {
                evdi_count: -1,
                hyprland_active: true,
                has_hypr_helper: true,
                ffmpeg_ok: true,
                adb_ok: true,
                ..Status::default()
            },
        );
        let labels = render_texts(&mut headless_app);
        assert!(!labels.iter().any(|l| l == "Setup needed"), "labels: {labels:?}");
        assert!(!labels.iter().any(|l| l == EVDI_MSG));
        assert!(!labels.iter().any(|l| l == EVDI_BTN));
        assert!(labels.iter().any(|l| l == HEADLESS_STATUS));

        // Missing package on Hyprland headless still shows package warning without EVDI button.
        let mut missing_pkg_app = app_with_status(
            "auto",
            None,
            Status {
                evdi_count: -1,
                hyprland_active: true,
                has_hypr_helper: true,
                ffmpeg_ok: false,
                adb_ok: true,
                ..Status::default()
            },
        );
        let labels = render_texts(&mut missing_pkg_app);
        assert!(labels.iter().any(|l| l == "Setup needed"));
        assert!(labels.iter().any(|l| l.contains("ffmpeg")));
        assert!(!labels.iter().any(|l| l == EVDI_MSG));
        assert!(!labels.iter().any(|l| l == EVDI_BTN));

        // Non-Hyprland, Hyprland without hypr_helper, and forced EVDI all show EVDI banner & button.
        for (desc, cfg_backend, env_backend, hyprland_active, has_hypr_helper) in [
            ("non-Hyprland", "auto", None, false, true),
            ("Hyprland without hypr_helper", "auto", None, true, false),
            ("forced EVDI via config", "evdi", None, true, true),
            ("forced EVDI via env", "auto", Some("evdi"), true, true),
        ] {
            let mut app = app_with_status(
                cfg_backend,
                env_backend,
                Status {
                    evdi_count: -1,
                    hyprland_active,
                    has_hypr_helper,
                    ffmpeg_ok: true,
                    adb_ok: true,
                    ..Status::default()
                },
            );
            let labels = render_texts(&mut app);
            assert!(labels.iter().any(|l| l == "Setup needed"), "{desc}: {labels:?}");
            assert!(labels.iter().any(|l| l == EVDI_MSG), "{desc}: {labels:?}");
            assert!(labels.iter().any(|l| l == EVDI_BTN), "{desc}: {labels:?}");
            assert!(!labels.iter().any(|l| l == HEADLESS_STATUS), "{desc}: {labels:?}");
        }

        // Forced headless without hypr_helper explains missing helper without EVDI button.
        let mut missing_helper_app = app_with_status(
            "headless",
            None,
            Status {
                evdi_count: -1,
                hyprland_active: true,
                has_hypr_helper: false,
                ffmpeg_ok: true,
                adb_ok: true,
                ..Status::default()
            },
        );
        let labels = render_texts(&mut missing_helper_app);
        assert!(labels.iter().any(|l| l == "Setup needed"));
        assert!(labels.iter().any(|l| l.contains("hypr_helper")));
        assert!(!labels.iter().any(|l| l == EVDI_MSG));
        assert!(!labels.iter().any(|l| l == EVDI_BTN));
        assert!(!labels.iter().any(|l| l == HEADLESS_STATUS));

        // EVDI available -> no Setup needed banner and no headless status line.
        let mut evdi_ready_app = app_with_status(
            "auto",
            None,
            Status {
                evdi_count: 2,
                hyprland_active: true,
                has_hypr_helper: true,
                ffmpeg_ok: true,
                adb_ok: true,
                ..Status::default()
            },
        );
        let labels = render_texts(&mut evdi_ready_app);
        assert!(!labels.iter().any(|l| l == "Setup needed"));
        assert!(!labels.iter().any(|l| l == EVDI_BTN));
        assert!(!labels.iter().any(|l| l == HEADLESS_STATUS));
    }

    #[test]
    fn parses_systemd_unit_state_and_decides_when_to_use_service() {
        let active = parse_systemd_unit_state(
            "LoadState=loaded\nActiveState=active\nUnitFileState=enabled\n\
             ExecStart={ path=/usr/bin/uscreen ; argv[]=/usr/bin/uscreen start ; ignore_errors=no }\n",
        );
        assert!(active.is_loaded());
        assert!(active.is_active());
        assert!(active.is_enabled());
        assert_eq!(active.exec_start_path, Some(PathBuf::from("/usr/bin/uscreen")));
        assert!(should_use_systemd_for_stop(&active));
        assert!(should_use_systemd_for_start(&active, Some(Path::new("/tmp/other/uscreen"))));
        assert!(should_use_systemd_for_restart(&active, Some(Path::new("/tmp/other/uscreen"))));

        // Disabled but installed unit matching this binary still uses systemd so logs reach journal.
        let disabled_matching = parse_systemd_unit_state(
            "LoadState=loaded\nActiveState=inactive\nUnitFileState=disabled\n\
             ExecStart={ path=/usr/bin/uscreen ; argv[]=/usr/bin/uscreen start }\n",
        );
        assert!(!should_use_systemd_for_stop(&disabled_matching));
        assert!(should_use_systemd_for_start(&disabled_matching, Some(Path::new("/usr/bin/uscreen"))));
        assert!(!should_use_systemd_for_start(&disabled_matching, Some(Path::new("/tmp/dev/uscreen"))));

        // Missing unit falls back to direct binary control.
        let missing = parse_systemd_unit_state(
            "LoadState=not-found\nActiveState=inactive\nUnitFileState=\n",
        );
        assert!(!should_use_systemd_for_stop(&missing));
        assert!(!should_use_systemd_for_start(&missing, Some(Path::new("/usr/bin/uscreen"))));
        assert!(!should_use_systemd_for_restart(&missing, Some(Path::new("/usr/bin/uscreen"))));
    }

    #[test]
    fn gui_controls_systemd_unit_instead_of_taking_over_when_service_is_active() {
        if !isolated(
            "gui_controls_systemd_unit_instead_of_taking_over_when_service_is_active",
            "#!/bin/sh\nif [ \"$1\" = check-encoder ]; then exit 0; fi\necho \"$*\" >> \"$HOME/direct-uscreen\"\n",
        ) {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let root = PathBuf::from(home());
        let systemctl = root.join("systemctl");
        std::fs::write(
            &systemctl,
            r#"#!/bin/sh
if [ "$1" = "--user" ] && [ "$2" = "show" ]; then
    echo "LoadState=loaded"
    echo "ActiveState=active"
    echo "UnitFileState=enabled"
    echo "ExecStart={ path=$HOME/.local/bin/uscreen ; argv[]=$HOME/.local/bin/uscreen start }"
    exit 0
fi
printf '%s\n' "$*" >> "$HOME/systemctl-actions"
exit 0
"#,
        )
        .unwrap();
        std::fs::set_permissions(&systemctl, std::fs::Permissions::from_mode(0o700)).unwrap();

        let mut app = app_with_encoder("h264_nvenc");
        app.apply(true);
        wait_for_check(&mut app);
        assert_eq!(app.message, "Settings saved — daemon restarted");

        start_daemon().unwrap();
        stop_daemon().unwrap();

        let actions = std::fs::read_to_string(root.join("systemctl-actions")).unwrap();
        assert_eq!(
            actions,
            "--user restart uscreen.service\n--user start uscreen.service\n--user stop uscreen.service\n"
        );
        assert!(
            !root.join("direct-uscreen").exists(),
            "GUI must not bypass systemd and spawn uscreen directly when uscreen.service is active"
        );
    }
}
