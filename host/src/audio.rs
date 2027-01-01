//! The computer's sound on the tablet (`audio`, off by default).
//!
//! While a tablet is attached there is an extra sound output, "Tablet
//! (UScreen)". Nothing is rerouted, the user picks it like any other output.
//! What is played into it goes to the app on the tablet the way the picture
//! does: a loopback port, `adb reverse`, and the session token first.
//!
//! The output is PipeWire's pipe-tunnel module, which writes raw samples into
//! a FIFO in the private runtime directory. It lives in a PipeWire client
//! process of our own instead of in the session's PipeWire. That way it can
//! come and go with the tablet without touching the user's PipeWire
//! configuration, and it is gone the moment that process is: with no tablet
//! there is no dead output left to send sound into.
//!
//! When the session's PipeWire goes away the module unloads itself, but the
//! process around it runs on, without an output. So the daemon keeps a
//! connection to PipeWire of its own: when that closes, the process is
//! replaced as soon as PipeWire answers again.
//!
//! On the wire it is bare 48 kHz stereo, 16 bit little endian, about
//! 1.5 Mbit/s. There is no framing, so only whole sample frames are ever
//! sent or skipped.

use anyhow::{Context, Result};
use bytes::Bytes;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::pipe;
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, watch};
use tracing::{info, warn};

/// The port the app connects to on the tablet. Fixed, like 8890 and 8891;
/// `adb reverse` maps it to `audio_port` here.
pub const DEVICE_PORT: u16 = 8898;

/// Two channels of 16 bits.
const FRAME_BYTES: usize = 4;
/// Pieces of sound kept for a client that is behind, about 5 ms each. What
/// does not fit is skipped: late sound is worse than missing sound.
const QUEUED_CHUNKS: usize = 32;
/// Small for the same reason: a slow link has to show up here as a blocked
/// write, not as sound waiting in the kernel.
const SEND_BUFFER_BYTES: libc::c_int = 16 * 1024;

/// An output that dies sooner than this never worked (no module); one that
/// ran longer is started again.
const STARTED_AFTER: Duration = Duration::from_secs(3);
const RETRY_AFTER: Duration = Duration::from_secs(3);
/// How often the port forward is looked at. It disappears with the adb server.
const CHECK_FORWARD_EVERY: Duration = Duration::from_secs(10);

pub struct AudioConfig {
    pub port: u16,
    /// This run's session token; `None` disables the check.
    pub token: Option<String>,
}

/// Whether `port` is also the video or input port of one of the tablet slots.
pub fn port_is_taken(port: u16, video_port: u16, input_port: u16, slots: u32) -> bool {
    (0..slots).any(|slot| {
        let offset = slot * 2;
        u32::from(port) == u32::from(video_port) + offset
            || u32::from(port) == u32::from(input_port) + offset
    })
}

fn pipewire_conf(fifo: &Path) -> String {
    format!(
        r#"# Written by the UScreen daemon on every start; edits are lost.
context.spa-libs = {{
    audio.convert.* = audioconvert/libspa-audioconvert
    support.*       = support/libspa-support
}}
context.modules = [
    {{ name = libpipewire-module-rt flags = [ ifexists nofail ] }}
    {{ name = libpipewire-module-protocol-native }}
    {{ name = libpipewire-module-client-node }}
    {{ name = libpipewire-module-adapter }}
    {{ name = libpipewire-module-pipe-tunnel
        args = {{
            tunnel.mode = sink
            pipe.filename = "{}"
            audio.format = S16LE
            audio.rate = 48000
            audio.channels = 2
            audio.position = [ FL FR ]
            node.latency = 480/48000
            stream.props = {{
                node.name = "uscreen-tablet"
                node.description = "Tablet (UScreen)"
            }}
        }}
    }}
]
"#,
        fifo.display()
    )
}

/// Have the kernel kill the child when the daemon dies, also when the daemon
/// was killed and could not clean up (`kill_on_drop` never runs then).
///
/// The signal follows the thread that spawns, not the process. The daemon
/// spawns from a tokio worker, and those live until the runtime shuts down.
fn die_with_daemon(command: &mut std::process::Command) {
    let daemon = std::process::id();
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Killed between fork and prctl: that death sends no signal any
            // more, but this process already has another parent.
            if libc::getppid() as u32 != daemon {
                libc::_exit(1);
            }
            Ok(())
        });
    }
}

/// A new, empty FIFO that only this user can open. New each time, so that
/// half a sample left by the process before cannot shift all that follows.
fn make_fifo(path: &Path) -> Result<pipe::Receiver> {
    let _ = std::fs::remove_file(path);
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: `name` is a valid C string for the duration of the call.
    if unsafe { libc::mkfifo(name.as_ptr(), 0o600) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("cannot create {}", path.display()));
    }
    // Opened for writing too, so there is no end of file between writers.
    pipe::OpenOptions::new()
        .read_write(true)
        .open_receiver(path)
        .with_context(|| format!("cannot open {}", path.display()))
}

struct Sink {
    child: Child,
    /// Never written to; it is there to notice PipeWire going away.
    pipewire: UnixStream,
    started: Instant,
}

fn start(pipewire: UnixStream) -> Result<(Sink, pipe::Receiver)> {
    let dir = crate::runtime::runtime_dir();
    let fifo = dir.join("audio.fifo");
    let samples = make_fifo(&fifo)?;
    let conf = dir.join("audio.conf");
    std::fs::write(&conf, pipewire_conf(&fifo))
        .with_context(|| format!("cannot write {}", conf.display()))?;
    let mut command = Command::new("pipewire");
    command.arg("-c").arg(&conf).kill_on_drop(true);
    die_with_daemon(command.as_std_mut());
    let child = command.spawn().context("cannot run pipewire")?;
    Ok((Sink { child, pipewire, started: Instant::now() }, samples))
}

enum Ended {
    Exited(String),
    PipeWireGone,
}

/// Wait until the sink stops being one.
async fn ended(sink: &mut Sink) -> Ended {
    let mut buf = [0u8; 64];
    loop {
        tokio::select! {
            status = sink.child.wait() => {
                return Ended::Exited(status.map(|s| s.to_string()).unwrap_or_else(|e| e.to_string()));
            }
            n = sink.pipewire.read(&mut buf) => {
                if matches!(n, Ok(0) | Err(_)) {
                    return Ended::PipeWireGone;
                }
            }
        }
    }
}

/// The session's PipeWire socket, found the way libpipewire finds it.
fn pipewire_socket() -> PathBuf {
    let var = |name| std::env::var_os(name).filter(|v| !v.is_empty());
    let dir = var("PIPEWIRE_RUNTIME_DIR").or_else(|| var("XDG_RUNTIME_DIR")).unwrap_or_default();
    // An absolute PIPEWIRE_REMOTE replaces the directory.
    PathBuf::from(dir).join(var("PIPEWIRE_REMOTE").unwrap_or_else(|| "pipewire-0".into()))
}

/// Hand out what the output plays, in whole sample frames. Reads also while
/// nobody listens: the sound of that time is over, not waiting.
async fn pump(mut samples: impl AsyncRead + Unpin, sound: &broadcast::Sender<Bytes>) -> std::io::Result<()> {
    let mut buf = [0u8; 4096];
    let mut have = 0;
    loop {
        let n = samples.read(&mut buf[have..]).await?;
        if n == 0 {
            return Ok(());
        }
        have += n;
        let whole = have - have % FRAME_BYTES;
        if whole > 0 {
            // An error only means that no client is connected.
            let _ = sound.send(Bytes::copy_from_slice(&buf[..whole]));
            buf.copy_within(whole..have, 0);
            have -= whole;
        }
    }
}

/// Keep the output there. Never returns; a setup that fails outright is tried
/// once, and again only after the setting or the tablet changed.
async fn keep_output(sound: &broadcast::Sender<Bytes>) {
    // PipeWire did not answer; said once, then tried until it does.
    let mut waiting = false;
    loop {
        let pipewire = match UnixStream::connect(pipewire_socket()).await {
            Ok(pipewire) => pipewire,
            Err(e) => {
                if !waiting {
                    warn!("Sound on the tablet: PipeWire does not answer ({}), waiting for it", e);
                }
                waiting = true;
                tokio::time::sleep(RETRY_AFTER).await;
                continue;
            }
        };
        waiting = false;
        let (mut sink, samples) = match start(pipewire) {
            Ok(started) => started,
            Err(e) => {
                warn!("Sound on the tablet: {:#}", e);
                return std::future::pending().await;
            }
        };
        info!("Sound on the tablet: output \"Tablet (UScreen)\" is there");
        let end = tokio::select! {
            end = ended(&mut sink) => end,
            r = pump(samples, sound) => Ended::Exited(format!("its pipe closed: {:?}", r)),
        };
        match end {
            Ended::Exited(status) if sink.started.elapsed() < STARTED_AFTER => {
                warn!("Sound on the tablet: pipewire stopped at once ({}). `uscreen doctor` checks what it needs.", status);
                return std::future::pending().await;
            }
            Ended::Exited(status) => {
                warn!("Sound on the tablet: pipewire stopped ({}), starting it again", status);
            }
            Ended::PipeWireGone => {
                warn!("Sound on the tablet: PipeWire went away, making the output again");
            }
        }
        let _ = sink.child.kill().await;
        tokio::time::sleep(RETRY_AFTER).await;
    }
}

/// Accept the app. One client hears the sound: the last one that showed the
/// token, so an app that reconnects never waits for its old connection.
async fn serve(listener: TcpListener, token: Option<String>, sound: &broadcast::Sender<Bytes>) {
    // Dropped with this future, which ends the clients too.
    let mut clients = tokio::task::JoinSet::new();
    let newest = Arc::new(watch::channel(0u64).0);
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((socket, _)) => {
                    clients.spawn(client(socket, token.clone(), sound.clone(), newest.clone()));
                }
                Err(e) => {
                    warn!("Sound on the tablet: accept failed: {}", e);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            Some(_) = clients.join_next() => {}
        }
    }
}

async fn client(
    mut socket: TcpStream,
    token: Option<String>,
    sound: broadcast::Sender<Bytes>,
    newest: Arc<watch::Sender<u64>>,
) {
    if let Some(expected) = token.as_deref() {
        if !crate::stream::presents_token(&mut socket, expected).await {
            warn!("Sound on the tablet: a client did not present a valid session token, dropped");
            return;
        }
    }
    let _ = socket.set_nodelay(true);
    crate::stream::set_send_buffer(&socket, SEND_BUFFER_BYTES);

    let mut me = 0;
    newest.send_modify(|n| {
        *n += 1;
        me = *n;
    });
    let mut newer = newest.subscribe();
    info!("Sound on the tablet: the app is listening");
    tokio::select! {
        _ = send(socket, sound.subscribe()) => info!("Sound on the tablet: the app stopped listening"),
        _ = newer.wait_for(|n| *n != me) => {}
    }
}

/// Send until the client is gone. It has nothing more to say, so anything
/// that ends the read side ends the connection.
async fn send(mut socket: TcpStream, mut sound: broadcast::Receiver<Bytes>) {
    let (mut from, mut to) = socket.split();
    let mut buf = [0u8; 64];
    loop {
        tokio::select! {
            chunk = sound.recv() => match chunk {
                Ok(chunk) => if to.write_all(&chunk).await.is_err() { return },
                // Behind: go on with what is current.
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return,
            },
            n = from.read(&mut buf) => if matches!(n, Ok(0) | Err(_)) { return },
        }
    }
}

/// Keep the tablet's port forwarded to ours, and tell the app through
/// `ready_tx` once it can connect.
async fn keep_forwarded(serial: &str, port: u16, ready_tx: &watch::Sender<bool>) {
    if crate::is_fake_serial(serial) {
        ready_tx.send_replace(true);
        return;
    }
    // A forward left on another tablet, by a daemon that was killed, would
    // have its app compete for the sound.
    for other in crate::adb_devices().await.unwrap_or_default() {
        if other != serial {
            crate::release_reverse(&other, DEVICE_PORT, port).await;
        }
    }
    let mut failed = false;
    loop {
        match crate::ensure_reverse(serial, DEVICE_PORT, port).await {
            Ok(()) => {
                failed = false;
                ready_tx.send_if_modified(|ready| !std::mem::replace(ready, true));
            }
            Err(e) => {
                if !failed {
                    warn!("Sound on the tablet: port {} is not forwarded: {:#}", DEVICE_PORT, e);
                }
                failed = true;
            }
        }
        tokio::time::sleep(CHECK_FORWARD_EVERY).await;
    }
}

/// Everything that exists while the setting is on and `serial` is attached.
/// Dropping the future takes all of it away.
async fn session(cfg: &AudioConfig, serial: &str, ready_tx: &watch::Sender<bool>) {
    // Loopback only, for the reason given in `stream.rs`.
    let listener = match TcpListener::bind(("127.0.0.1", cfg.port)).await {
        Ok(listener) => listener,
        Err(e) => {
            warn!("Sound on the tablet: cannot listen on port {}: {}. Set another `audio_port`.", cfg.port, e);
            return std::future::pending().await;
        }
    };
    let (sound, _) = broadcast::channel(QUEUED_CHUNKS);
    tokio::join!(
        keep_output(&sound),
        serve(listener, cfg.token.clone(), &sound),
        keep_forwarded(serial, cfg.port, ready_tx),
    );
}

/// Keep the output there exactly while the setting is on and a tablet is
/// attached. `on_rx` is the setting, switchable from the tray while running;
/// `serial_rx` names the attached tablet. `ready_tx` is what the input server
/// tells the app: whether there is sound to connect to.
pub async fn run(
    cfg: AudioConfig,
    mut on_rx: watch::Receiver<bool>,
    mut serial_rx: watch::Receiver<Option<String>>,
    ready_tx: watch::Sender<bool>,
) {
    loop {
        let on = *on_rx.borrow_and_update();
        let wanted = serial_rx.borrow_and_update().clone().filter(|_| on);
        let active = async {
            match &wanted {
                Some(serial) => session(&cfg, serial, &ready_tx).await,
                None => std::future::pending().await,
            }
        };
        let alive = tokio::select! {
            _ = active => true,
            r = on_rx.changed() => r.is_ok(),
            r = serial_rx.changed() => r.is_ok(),
        };
        if let Some(serial) = &wanted {
            ready_tx.send_replace(false);
            info!("Sound on the tablet: output removed");
            if !crate::is_fake_serial(serial) {
                crate::release_reverse(serial, DEVICE_PORT, cfg.port).await;
            }
        }
        if !alive {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// The process outlives its module, so its exit alone says nothing.
    #[tokio::test]
    async fn sink_ends_when_pipewire_closes_the_connection() {
        let (pipewire, server) = UnixStream::pair().unwrap();
        let child = Command::new("sleep").arg("60").kill_on_drop(true).spawn().unwrap();
        let mut sink = Sink { child, pipewire, started: Instant::now() };
        drop(server);
        assert!(matches!(ended(&mut sink).await, Ended::PipeWireGone));
    }

    /// The kernel looks at the spawning thread, so a thread that ends stands
    /// in for a daemon that was killed.
    #[test]
    fn child_dies_with_the_one_who_spawned_it() {
        use std::os::unix::process::ExitStatusExt;
        let mut child = std::thread::spawn(|| {
            let mut command = std::process::Command::new("sleep");
            command.arg("60");
            die_with_daemon(&mut command);
            command.spawn().unwrap()
        })
        .join()
        .unwrap();
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    }

    /// There is no framing: one odd byte would turn all that follows into noise.
    #[tokio::test]
    async fn only_whole_sample_frames_are_handed_out() {
        let (mut write, read) = tokio::io::duplex(64);
        let (sound, mut rx) = broadcast::channel(8);
        let pumping = tokio::spawn(async move { pump(read, &sound).await });
        write.write_all(&[1, 2, 3, 4, 5, 6]).await.unwrap();
        assert_eq!(rx.recv().await.unwrap()[..], [1, 2, 3, 4]);
        write.write_all(&[7, 8, 9]).await.unwrap();
        assert_eq!(rx.recv().await.unwrap()[..], [5, 6, 7, 8]);
        drop(write);
        pumping.await.unwrap().unwrap();
    }

    async fn serving() -> (std::net::SocketAddr, broadcast::Sender<Bytes>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (sound, _) = broadcast::channel(QUEUED_CHUNKS);
        let tx = sound.clone();
        tokio::spawn(async move { serve(listener, Some(TOKEN.into()), &tx).await });
        (addr, sound)
    }

    async fn listeners(sound: &broadcast::Sender<Bytes>, n: usize) {
        while sound.receiver_count() != n {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn sound_only_goes_to_a_client_with_the_token() {
        let (addr, sound) = serving().await;
        let mut wrong = TcpStream::connect(addr).await.unwrap();
        wrong.write_all(&[b'0'; 64]).await.unwrap();
        let mut buf = [0u8; 4];
        assert!(!matches!(wrong.read(&mut buf).await, Ok(n) if n > 0));
        assert_eq!(sound.receiver_count(), 0);

        let mut right = TcpStream::connect(addr).await.unwrap();
        right.write_all(TOKEN.as_bytes()).await.unwrap();
        listeners(&sound, 1).await;
        sound.send(Bytes::from_static(&[1, 2, 3, 4])).unwrap();
        right.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf, [1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn a_new_client_replaces_the_old_one() {
        let (addr, sound) = serving().await;
        let mut old = TcpStream::connect(addr).await.unwrap();
        old.write_all(TOKEN.as_bytes()).await.unwrap();
        listeners(&sound, 1).await;
        let mut new = TcpStream::connect(addr).await.unwrap();
        new.write_all(TOKEN.as_bytes()).await.unwrap();
        let mut buf = [0u8; 4];
        assert!(!matches!(old.read(&mut buf).await, Ok(n) if n > 0));
        listeners(&sound, 1).await;
        sound.send(Bytes::from_static(&[1, 2, 3, 4])).unwrap();
        new.read_exact(&mut buf).await.unwrap();
    }

    #[test]
    fn the_sound_port_must_not_be_a_port_of_a_tablet_slot() {
        // The default is the first port after four slots.
        assert!(!port_is_taken(8898, 8890, 8891, 4));
        assert!(port_is_taken(8896, 8890, 8891, 4));
        assert!(port_is_taken(8897, 8890, 8891, 4));
        assert!(!port_is_taken(8896, 8890, 8891, 1));
        assert!(!port_is_taken(8898, 65535, 65534, 4));
    }
}
