//! The tablet's cameras as webcams of this computer, like a monitor with a
//! built-in webcam.
//!
//! Each useful camera becomes a v4l2loopback device named after the tablet
//! and the lens ("Samsung SM-X700 — Front", "— Back", "— Wide"), so it shows
//! up in every app's webcam list. While no app reads it, a still image keeps
//! it listed: an empty v4l2loopback device with `exclusive_caps` is hidden
//! from browsers and Electron apps. When an app starts reading, scrcpy
//! (`--video-source=camera --v4l2-sink`) takes over; when the last one stops,
//! the camera goes off again. The driver says when readers come and go
//! (`V4L2_EVENT_PRI_CLIENT_USAGE`), so nothing is polled for that.
//!
//! The camera follows the tablet's rotation the way its own auto-rotate
//! setting says (see `rotation.rs`). Turned upside down while in use the
//! image turns at once; a quarter turn changes the image's size, which an app
//! cannot take while it reads, so it applies the next time one opens it.
//!
//! The tablet is reached through whichever adb serial the daemon drives it
//! by, so USB and Wi-Fi work alike; moving from one to the other keeps the
//! webcams and only restarts the camera. Unplugged, a webcam still open in an
//! app shows a "Tablet unplugged" image until the app lets it go.
//!
//! Off by default (`webcam` in the config): it needs scrcpy and v4l2loopback.
//! Like any webcam, any local process that opens one of these devices turns
//! the tablet's camera on.

use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::process::{Child, Command};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use crate::rotation::Orientation;

/// Every webcam's format: the usual 16:9 of a monitor webcam.
const WIDTH: u32 = 1920;
const HEIGHT: u32 = 1080;
const FPS: u32 = 30;
/// Frames per second of the still image: enough to keep the webcam listed.
/// Given on ffmpeg's input, or the image is decoded 25 times a second only
/// to drop most of the frames (half a CPU core per webcam).
const STANDBY_FPS: u32 = 2;
/// v4l2loopback cuts a device name at 31 bytes.
const MAX_LABEL_BYTES: usize = 31;
/// A camera that sees this much wider than the main one of the same side is
/// a different lens (ultra wide), not a crop of it.
const DISTINCT_FOV_DEG: f64 = 15.0;
/// How often a crashed camera is noticed and an unplugged webcam let go of.
const TICK: Duration = Duration::from_secs(2);
/// After this many failed camera starts in a row, wait for the next reader.
const MAX_CAMERA_FAILURES: u32 = 3;
/// How long webcams outlive the tablet's going away. Pulling the cable with
/// adb over Wi-Fi set up is reported as a disconnect, then a connection over
/// Wi-Fi a couple of seconds later: within this the same tablet takes its
/// webcams back, and apps reading them carry on.
const UNPLUG_GRACE: Duration = Duration::from_secs(10);

// --- What the tablet says ---------------------------------------------------

/// A camera as `scrcpy --list-cameras` lists it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Camera {
    pub id: u32,
    pub facing: Facing,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Facing {
    Front,
    Back,
    External,
}

impl Facing {
    fn label(self) -> &'static str {
        match self {
            Facing::Front => "Front",
            Facing::Back => "Back",
            Facing::External => "External",
        }
    }
}

/// `--camera-id=0    (back, 4128x3096, fps=[10, 15, 30])`
pub fn parse_cameras(text: &str) -> Vec<Camera> {
    text.lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("--camera-id=")?;
            let (id, rest) = rest.split_once(char::is_whitespace)?;
            let inside = rest.trim().strip_prefix('(')?;
            let mut parts = inside.split(',').map(str::trim);
            let facing = match parts.next()? {
                "front" => Facing::Front,
                "back" => Facing::Back,
                "external" => Facing::External,
                _ => return None,
            };
            let (w, h) = parts.next()?.split_once('x')?;
            Some(Camera { id: id.parse().ok()?, facing, width: w.parse().ok()?, height: h.parse().ok()? })
        })
        .collect()
}

/// Horizontal field of view of each camera id, from `dumpsys media.camera`:
/// focal length and sensor width are on the line after their key, in each
/// camera's "static information" section.
pub fn parse_fields_of_view(text: &str) -> HashMap<u32, f64> {
    let mut out = HashMap::new();
    let mut current: Option<u32> = None;
    let (mut focal, mut width) = (None::<f64>, None::<f64>);
    let mut flush = |id: Option<u32>, focal: Option<f64>, width: Option<f64>| {
        if let (Some(id), Some(f), Some(w)) = (id, focal, width) {
            if f > 0.0 {
                out.insert(id, (2.0 * (w / (2.0 * f)).atan()).to_degrees());
            }
        }
    };
    let lines: Vec<&str> = text.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        if line.contains("static information") {
            flush(current, focal, width);
            // "== Camera HAL device device@3.5/legacy/3 (v3.5) static information: =="
            current = line
                .split_whitespace()
                .find(|w| w.starts_with("device@"))
                .and_then(|w| w.rsplit('/').next())
                .and_then(|id| id.parse().ok());
            focal = None;
            width = None;
            continue;
        }
        let first_value = || {
            let next = lines.get(i + 1)?;
            let inside = next.split_once('[')?.1.split_once(']')?.0;
            inside.split_whitespace().next()?.parse::<f64>().ok()
        };
        if line.contains("android.lens.info.availableFocalLengths") {
            focal = first_value();
        } else if line.contains("android.sensor.info.physicalSize") {
            width = first_value();
        }
    }
    flush(current, focal, width);
    out
}

/// One webcam per useful camera, named after the device and the lens.
///
/// Per side, the camera with the most pixels is the main one. Another camera
/// of the same side becomes "Wide" when it sees noticeably wider; one that
/// sees narrower through the same optics is only a crop of the main one and
/// is left out.
pub fn choose(device: &str, cameras: &[Camera], fov: &HashMap<u32, f64>) -> Vec<(Camera, String)> {
    let mut chosen: Vec<(Camera, &'static str)> = Vec::new();
    for facing in [Facing::Front, Facing::Back, Facing::External] {
        let side: Vec<&Camera> = cameras.iter().filter(|c| c.facing == facing).collect();
        let Some(main) = side.iter().max_by_key(|c| u64::from(c.width) * u64::from(c.height)) else {
            continue;
        };
        chosen.push((**main, facing.label()));
        let Some(main_fov) = fov.get(&main.id) else { continue };
        for cam in side.iter().filter(|c| c.id != main.id) {
            if fov.get(&cam.id).is_some_and(|f| f - main_fov > DISTINCT_FOV_DEG) {
                chosen.push((**cam, "Wide"));
            }
        }
    }
    fit_labels(device, &chosen)
}

/// "Maker Model — Lens" for every camera, the same way for all: maker and
/// model, else the model alone, else the lens alone, so that the part which
/// tells the cameras apart is never cut.
fn fit_labels(device: &str, chosen: &[(Camera, &str)]) -> Vec<(Camera, String)> {
    let model = device.split_once(' ').map_or(device, |(_, m)| m);
    for name in [device, model] {
        let labels: Vec<String> = chosen.iter().map(|(_, lens)| format!("{name} — {lens}")).collect();
        if labels.iter().all(|l| l.len() <= MAX_LABEL_BYTES) {
            return chosen.iter().map(|(c, _)| *c).zip(labels).collect();
        }
    }
    chosen.iter().map(|(c, lens)| (*c, lens.to_string())).collect()
}

/// Clockwise turn that makes the image upright, from the rotation the tablet
/// should be seen at (Android quarter turns). Measured on a Galaxy Tab S8:
/// landscape with the camera on top (1) needs none, portrait with the camera
/// on the left (2) needs 90°; front and back cameras alike.
pub fn capture_orientation(rotation: u8) -> u32 {
    u32::from((rotation + 3) % 4) * 90
}

/// Webcam frame size: turned a quarter, the 16:9 image stands up.
pub fn output_size(rotation: u8) -> (u32, u32) {
    if (rotation + 3) % 2 == 1 { (HEIGHT, WIDTH) } else { (WIDTH, HEIGHT) }
}

// --- The tablet, over adb ----------------------------------------------------

async fn output(program: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let mut cmd = Command::new(program);
    cmd.args(args).kill_on_drop(true);
    let out = tokio::time::timeout(timeout, cmd.output()).await.ok()?.ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn getprop(serial: &str, key: &str) -> String {
    output("adb", &["-s", serial, "shell", "getprop", key], Duration::from_secs(5))
        .await
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// Maker and model, as a USB webcam shows them ("Samsung SM-X700"). Never
/// the device name from Android's settings, which can be anything.
async fn device_name(serial: &str) -> String {
    let maker = getprop(serial, "ro.product.manufacturer").await;
    let model = getprop(serial, "ro.product.model").await;
    let mut chars = maker.chars();
    let maker: String = chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default();
    let name = [maker, model].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
    if name.is_empty() { "Android".into() } else { name }
}

async fn tablet_webcams(serial: &str) -> Vec<(Camera, String)> {
    let listed = output("scrcpy", &["-s", serial, "--list-cameras", "--no-audio"], Duration::from_secs(30))
        .await
        .unwrap_or_default();
    let cameras = parse_cameras(&listed);
    let dump = output("adb", &["-s", serial, "shell", "dumpsys", "media.camera"], Duration::from_secs(20))
        .await
        .unwrap_or_default();
    choose(&device_name(serial).await, &cameras, &parse_fields_of_view(&dump))
}

// --- Virtual webcams ---------------------------------------------------------

async fn loopback_add(label: &str) -> Option<PathBuf> {
    let out = Command::new("v4l2loopback-ctl").args(["add", "-n", label, "-x", "1"]).output().await.ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let path = PathBuf::from(text.lines().rev().find(|l| l.starts_with("/dev/video"))?.trim());
    if !out.status.success() {
        return None;
    }
    // udev hands the node to the logged-in user a moment after it appears.
    for _ in 0..50 {
        if std::fs::OpenOptions::new().read(true).write(true).open(&path).is_ok() {
            return Some(path);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    warn!("{} was created but cannot be opened", path.display());
    loopback_delete(&path).await;
    None
}

async fn loopback_delete(path: &Path) -> bool {
    let path = path.to_string_lossy();
    Command::new("v4l2loopback-ctl").args(["delete", &path]).output().await.is_ok_and(|o| o.status.success())
}

/// Webcams a killed earlier run left behind, by the paths it wrote down.
fn state_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    dir.join("uscreen-webcams")
}

fn save_state(feeds: &[Feed]) {
    let text: String = feeds.iter().map(|f| format!("{}\n", f.path.display())).collect();
    let _ = std::fs::write(state_path(), text);
}

async fn remove_leftovers() {
    let Ok(text) = std::fs::read_to_string(state_path()) else { return };
    for path in text.lines().filter(|l| l.starts_with("/dev/video")) {
        if loopback_delete(Path::new(path)).await {
            info!("Removed a webcam left by an earlier run: {}", path);
        }
    }
    let _ = std::fs::remove_file(state_path());
}

// ioctl numbers for 64-bit Linux (videodev2.h): struct v4l2_event_subscription
// is 32 bytes, struct v4l2_event 136.
const VIDIOC_SUBSCRIBE_EVENT: libc::c_ulong = 0x4020_565A;
const VIDIOC_DQEVENT: libc::c_ulong = 0x8088_5659;
/// v4l2loopback.c: V4L2_EVENT_PRIVATE_START + 0x08E00000 + 1.
const EVENT_CLIENT_USAGE: u32 = 0x0800_0000 + 0x08E0_0000 + 1;
const SUB_FL_SEND_INITIAL: u32 = 1;

/// Watch how many apps read `path`, on a thread of its own, until `stop`.
/// Each change is sent as `(id, readers)`.
fn watch_readers(
    id: u64,
    path: &Path,
    tx: mpsc::UnboundedSender<(u64, u32)>,
    stop: Arc<AtomicBool>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    let fd: OwnedFd = std::fs::OpenOptions::new().read(true).write(true).open(path)?.into();
    let mut sub = [0u32; 8];
    sub[0] = EVENT_CLIENT_USAGE;
    sub[2] = SUB_FL_SEND_INITIAL;
    // SAFETY: `sub` is a v4l2_event_subscription-sized buffer the call reads.
    if unsafe { libc::ioctl(fd.as_raw_fd(), VIDIOC_SUBSCRIBE_EVENT, sub.as_ptr()) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(std::thread::spawn(move || {
        let mut pfd = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLPRI, revents: 0 };
        while !stop.load(Ordering::Relaxed) {
            // SAFETY: one valid pollfd.
            if unsafe { libc::poll(&mut pfd, 1, 250) } <= 0 {
                continue;
            }
            let mut event = [0u8; 136];
            // SAFETY: `event` is a v4l2_event-sized buffer the call fills.
            if unsafe { libc::ioctl(fd.as_raw_fd(), VIDIOC_DQEVENT, event.as_mut_ptr()) } < 0 {
                continue;
            }
            let readers = u32::from_ne_bytes([event[8], event[9], event[10], event[11]]);
            if tx.send((id, readers)).is_err() {
                return;
            }
        }
    }))
}

// --- One webcam --------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Still {
    Standby,
    Unplugged,
}

/// The still image of that kind and size, drawn once with ffmpeg and kept.
async fn still_image(kind: Still, (w, h): (u32, u32)) -> PathBuf {
    let (name, text) = match kind {
        Still::Standby => ("standby", "Tablet camera on standby"),
        Still::Unplugged => ("unplugged", "Tablet unplugged"),
    };
    let dir = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir)
        .join("uscreen");
    let path = dir.join(format!("webcam-{name}-{w}x{h}.png"));
    if !path.exists() {
        let _ = std::fs::create_dir_all(&dir);
        let filter = format!(
            "drawtext=text='{text}':fontcolor=0xdddddd:fontsize={}:x=(w-tw)/2:y=(h-th)/2",
            w / 34
        );
        let _ = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("color=c=0x1c1c20:s={w}x{h}"))
            .args(["-vf", &filter, "-frames:v", "1"])
            .arg(&path)
            .output()
            .await;
    }
    path
}

struct Feed {
    id: u64,
    camera: Camera,
    label: String,
    path: PathBuf,
    stop: Arc<AtomicBool>,
    watcher: Option<std::thread::JoinHandle<()>>,
    readers: u32,
    connected: bool,
    size: (u32, u32),
    orientation: u32,
    child: Option<Child>,
    camera_on: bool,
    failures: u32,
}

impl Feed {
    async fn show(&mut self, kind: Still) {
        self.stop_child().await;
        let image = still_image(kind, self.size).await;
        self.child = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-re", "-loop", "1", "-framerate"])
            .arg(STANDBY_FPS.to_string())
            .arg("-i")
            .arg(&image)
            .args(["-pix_fmt", "yuv420p", "-f", "v4l2"])
            .arg(&self.path)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| warn!("{}: could not start ffmpeg: {}", self.label, e))
            .ok();
    }

    async fn start_camera(&mut self, serial: &str) {
        self.stop_child().await;
        self.child = Command::new("scrcpy")
            .args(["-s", serial, "--video-source=camera"])
            .arg(format!("--camera-id={}", self.camera.id))
            .arg(format!("--camera-size={WIDTH}x{HEIGHT}"))
            .arg(format!("--camera-fps={FPS}"))
            .arg(format!("--capture-orientation={}", self.orientation))
            .arg(format!("--v4l2-sink={}", self.path.display()))
            .args(["--no-playback", "--no-window", "--no-audio", "--no-control"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| warn!("{}: could not start scrcpy: {}", self.label, e))
            .ok();
        self.camera_on = self.child.is_some();
        info!("{}: camera on ({}°)", self.label, self.orientation);
    }

    async fn stop_child(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill().await;
        }
        self.camera_on = false;
    }

    async fn readers_changed(&mut self, readers: u32, serial: Option<&str>) {
        if readers == self.readers {
            return;
        }
        self.readers = readers;
        match serial {
            Some(serial) if readers > 0 && self.connected => {
                self.failures = 0;
                self.start_camera(serial).await;
            }
            _ if readers == 0 && self.camera_on => {
                info!("{}: camera off", self.label);
                self.show(Still::Standby).await;
            }
            _ => {}
        }
    }

    /// Follow the rotation, compared with what is applied rather than with
    /// the last reading: a quarter turn put off while an app reads must still
    /// happen once it stops.
    async fn rotated(&mut self, rotation: u8, serial: &str) {
        let size = output_size(rotation);
        let orientation = capture_orientation(rotation);
        if self.readers == 0 {
            self.orientation = orientation;
            if size != self.size {
                self.size = size;
                self.show(Still::Standby).await;
            }
        } else if size == self.size && orientation != self.orientation {
            self.orientation = orientation;
            if self.connected {
                self.start_camera(serial).await;
            }
        }
    }

    /// A camera that stopped on its own while an app reads: try again.
    async fn check(&mut self, serial: Option<&str>) {
        if !self.connected {
            return;
        }
        let exited = self.camera_on && self.child.as_mut().is_some_and(|c| c.try_wait().ok().flatten().is_some());
        if !exited {
            return;
        }
        self.failures += 1;
        warn!("{}: scrcpy stopped ({} in a row)", self.label, self.failures);
        self.show(Still::Standby).await;
        if let (Some(serial), true) = (serial, self.failures < MAX_CAMERA_FAILURES) {
            self.start_camera(serial).await;
        }
    }

    async fn close(mut self) {
        self.stop_child().await;
        self.stop.store(true, Ordering::Relaxed);
        if let Some(w) = self.watcher.take() {
            let _ = tokio::task::spawn_blocking(move || w.join()).await;
        }
        for _ in 0..20 {
            if loopback_delete(&self.path).await {
                info!("{}: removed", self.label);
                return;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        warn!("{}: {} is still busy and stays", self.label, self.path.display());
    }
}

// --- The service -------------------------------------------------------------

struct Webcams {
    feeds: Vec<Feed>,
    /// Every camera the tablet listed, with its webcam's name: what to bring
    /// back when it returns after the idle webcams were removed.
    cameras: Vec<(Camera, String)>,
    next_id: u64,
    /// adb serial the tablet is reached through now, `None` once unplugged.
    serial: Option<String>,
    /// `ro.serialno`: the same tablet over USB and Wi-Fi.
    device: Option<String>,
    /// When the tablet went away, while its webcams wait for it.
    unplugged_at: Option<tokio::time::Instant>,
    rotation: u8,
    tx: mpsc::UnboundedSender<(u64, u32)>,
}

/// A tablet whose cameras are being listed, in a task of its own: scrcpy's
/// listing and `dumpsys media.camera` take seconds, during which the loop
/// keeps answering readers, rotation, unplug and shutdown.
struct Listing {
    serial: String,
    device: String,
    task: tokio::task::JoinHandle<Vec<(Camera, String)>>,
}

/// The listing's result once it is done; never, while there is none.
async fn listed(listing: &mut Option<Listing>) -> Vec<(Camera, String)> {
    match listing {
        Some(l) => (&mut l.task).await.unwrap_or_default(),
        None => std::future::pending().await,
    }
}

impl Webcams {
    /// The tablet `serial` names is there. The same tablet (back, or over
    /// another transport) gets its webcams back at once; another one needs
    /// its cameras listed first, which is returned for the caller to start.
    async fn plugged(&mut self, serial: String) -> Option<Listing> {
        let device = getprop(&serial, "ro.serialno").await;
        if !device.is_empty() && self.device.as_deref() == Some(device.as_str()) {
            // The same tablet over another transport, or back while an app
            // still held its webcams: keep them, restart what was running,
            // and bring back the idle ones if they were removed meanwhile.
            info!("Webcams: tablet reached through {}", serial);
            self.serial = Some(serial.clone());
            self.unplugged_at = None;
            for feed in &mut self.feeds {
                feed.connected = true;
                if feed.readers > 0 && output_size(self.rotation) == feed.size {
                    feed.orientation = capture_orientation(self.rotation);
                    feed.start_camera(&serial).await;
                } else {
                    feed.show(Still::Standby).await;
                }
            }
            self.create_missing().await;
            return None;
        }
        // Another tablet: the previous one's webcams go now.
        self.unplugged().await;
        self.remove_unused(true).await;
        let listed_serial = serial.clone();
        let task = tokio::spawn(async move { tablet_webcams(&listed_serial).await });
        Some(Listing { serial, device, task })
    }

    /// Create the webcams of a tablet whose cameras have just been listed.
    async fn add(&mut self, serial: String, device: String, webcams: Vec<(Camera, String)>) {
        if webcams.is_empty() {
            warn!("Webcams: no camera listed by the tablet (is scrcpy installed?)");
            return;
        }
        self.serial = Some(serial);
        self.device = Some(device);
        self.unplugged_at = None;
        self.cameras = webcams;
        self.create_missing().await;
    }

    /// The tablet's cameras without a webcam. One left from another tablet,
    /// because an app still holds it, is not connected and does not count.
    fn missing(&self) -> Vec<(Camera, String)> {
        let has_webcam = |c: &Camera| self.feeds.iter().any(|f| f.connected && f.camera.id == c.id);
        self.cameras.iter().filter(|(c, _)| !has_webcam(c)).cloned().collect()
    }

    async fn create_missing(&mut self) {
        for (camera, label) in self.missing() {
            let Some(path) = loopback_add(&label).await else {
                warn!("{}: could not create the webcam (is v4l2loopback loaded?)", label);
                continue;
            };
            let id = self.next_id;
            self.next_id += 1;
            let stop = Arc::new(AtomicBool::new(false));
            let watcher = match watch_readers(id, &path, self.tx.clone(), stop.clone()) {
                Ok(w) => Some(w),
                Err(e) => {
                    warn!("{}: readers cannot be watched: {}", label, e);
                    None
                }
            };
            let mut feed = Feed {
                id,
                camera,
                label,
                path,
                stop,
                watcher,
                readers: 0,
                connected: true,
                size: output_size(self.rotation),
                orientation: capture_orientation(self.rotation),
                child: None,
                camera_on: false,
                failures: 0,
            };
            feed.show(Still::Standby).await;
            info!("{}: {}", feed.label, feed.path.display());
            self.feeds.push(feed);
        }
        save_state(&self.feeds);
    }

    async fn unplugged(&mut self) {
        self.serial = None;
        self.unplugged_at.get_or_insert_with(tokio::time::Instant::now);
        for feed in &mut self.feeds {
            feed.connected = false;
            if feed.readers > 0 {
                feed.show(Still::Unplugged).await;
            } else if feed.camera_on {
                feed.show(Still::Standby).await;
            }
        }
    }

    /// Unplugged webcams go once no app holds them and the tablet has not
    /// come back within `UNPLUG_GRACE`, or at once when `now`.
    async fn remove_unused(&mut self, now: bool) {
        let expired = now || grace_over(self.unplugged_at, tokio::time::Instant::now());
        if !expired {
            return;
        }
        let (gone, kept): (Vec<Feed>, Vec<Feed>) =
            std::mem::take(&mut self.feeds).into_iter().partition(|f| !f.connected && f.readers == 0);
        self.feeds = kept;
        if gone.is_empty() {
            return;
        }
        for feed in gone {
            feed.close().await;
        }
        if self.feeds.is_empty() {
            self.device = None;
            self.unplugged_at = None;
        }
        save_state(&self.feeds);
    }
}

/// Whether webcams left waiting since `unplugged_at` should go by `now`.
fn grace_over(unplugged_at: Option<tokio::time::Instant>, now: tokio::time::Instant) -> bool {
    unplugged_at.is_some_and(|t| now.duration_since(t) >= UNPLUG_GRACE)
}

/// Runs for the life of the daemon, for whichever tablet `serial_rx` names.
pub async fn run(
    mut serial_rx: watch::Receiver<Option<String>>,
    mut orientation_rx: watch::Receiver<Option<Orientation>>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    remove_leftovers().await;
    let (tx, mut readers_rx) = mpsc::unbounded_channel();
    let mut cams = Webcams {
        feeds: Vec::new(),
        cameras: Vec::new(),
        next_id: 0,
        serial: None,
        device: None,
        unplugged_at: None,
        rotation: 1,
        tx,
    };
    let mut listing: Option<Listing> = None;
    let first = serial_rx.borrow_and_update().clone();
    if let Some(serial) = first {
        listing = cams.plugged(serial).await;
    }
    let mut tick = tokio::time::interval(TICK);
    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => break,
            changed = serial_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let now = serial_rx.borrow_and_update().clone();
                // A listing for a tablet that is no longer the one named.
                if listing.as_ref().is_some_and(|l| now.as_ref() != Some(&l.serial)) {
                    if let Some(l) = listing.take() {
                        l.task.abort();
                    }
                }
                match now {
                    Some(serial) if cams.serial.as_ref() != Some(&serial)
                        && listing.as_ref().map(|l| &l.serial) != Some(&serial) =>
                    {
                        listing = cams.plugged(serial).await;
                    }
                    Some(_) => {}
                    None => {
                        info!("Webcams: tablet gone, waiting {}s for it to come back", UNPLUG_GRACE.as_secs());
                        cams.unplugged().await;
                    }
                }
            }
            webcams = listed(&mut listing) => {
                if let Some(l) = listing.take() {
                    cams.add(l.serial, l.device, webcams).await;
                }
            }
            Some((id, readers)) = readers_rx.recv() => {
                let serial = cams.serial.clone();
                if let Some(feed) = cams.feeds.iter_mut().find(|f| f.id == id) {
                    feed.readers_changed(readers, serial.as_deref()).await;
                }
                cams.remove_unused(false).await;
            }
            changed = orientation_rx.changed() => {
                if changed.is_err() {
                    continue;
                }
                let latest = orientation_rx.borrow_and_update().clone();
                let Some(o) = latest else { continue };
                // Lying flat with auto-rotate on: keep the last position.
                let (Some(wanted), Some(serial)) = (o.reading.wanted, cams.serial.clone()) else { continue };
                if o.serial != serial {
                    continue;
                }
                cams.rotation = wanted;
                for feed in &mut cams.feeds {
                    feed.rotated(wanted, &serial).await;
                }
            }
            _ = tick.tick() => {
                let serial = cams.serial.clone();
                for feed in &mut cams.feeds {
                    feed.check(serial.as_deref()).await;
                }
                cams.remove_unused(false).await;
            }
        }
    }
    debug!("Webcams: stopping");
    if let Some(l) = listing.take() {
        l.task.abort();
    }
    for feed in std::mem::take(&mut cams.feeds) {
        feed.close().await;
    }
    let _ = std::fs::remove_file(state_path());
}

#[cfg(test)]
mod tests {
    use super::*;

    // Real outputs from a Galaxy Tab S8 (SM-X700, Android 16).
    const LIST: &str = "[server] INFO: List of cameras:
    --camera-id=0    (back, 4128x3096, fps=[10, 15, 30])
    --camera-id=1    (front, 2032x1524, fps=[10, 15, 30])
    --camera-id=2    (back, 2896x2176, fps=[10, 15, 30])
    --camera-id=3    (front, 4000x3000, fps=[10, 15, 30])";

    const DUMPSYS: &str = "== Camera HAL device device@3.5/legacy/0 (v3.5) static information: ==
      android.lens.info.availableFocalLengths (90002): float[1]
        [3.07999992 ]
      android.sensor.info.physicalSize (f0005): float[2]
        [4.12799978 3.09599996 ]
== Camera HAL device device@3.5/legacy/1 (v3.5) static information: ==
      android.lens.info.availableFocalLengths (90002): float[1]
        [1.73000002 ]
      android.sensor.info.physicalSize (f0005): float[2]
        [2.03200006 1.52400005 ]
== Camera HAL device device@3.5/legacy/2 (v3.5) static information: ==
      android.lens.info.availableFocalLengths (90002): float[1]
        [1.13000000 ]
      android.sensor.info.physicalSize (f0005): float[2]
        [2.89599991 2.17600012 ]
== Camera HAL device device@3.5/legacy/3 (v3.5) static information: ==
      android.lens.info.availableFocalLengths (90002): float[1]
        [1.73000002 ]
      android.sensor.info.physicalSize (f0005): float[2]
        [4.07999992 3.05999994 ]";

    fn labels(device: &str) -> Vec<(u32, String)> {
        choose(device, &parse_cameras(LIST), &parse_fields_of_view(DUMPSYS))
            .into_iter()
            .map(|(c, l)| (c.id, l))
            .collect()
    }

    #[test]
    fn reads_the_camera_list() {
        let cams = parse_cameras(LIST);
        assert_eq!(cams.len(), 4);
        assert_eq!(cams[0], Camera { id: 0, facing: Facing::Back, width: 4128, height: 3096 });
        assert_eq!(cams[3].facing, Facing::Front);
        assert!(parse_cameras("ERROR: device not found").is_empty());
    }

    #[test]
    fn works_out_each_lens_field_of_view() {
        let fov = parse_fields_of_view(DUMPSYS);
        assert!((fov[&0] - 67.7).abs() < 1.0); // main back
        assert!((fov[&2] - 104.0).abs() < 1.0); // ultra wide
        assert!((fov[&3] - 99.4).abs() < 1.0); // front
        assert!((fov[&1] - 60.9).abs() < 1.0); // front, a crop
    }

    #[test]
    fn three_webcams_named_after_maker_model_and_lens() {
        assert_eq!(
            labels("Samsung SM-X700"),
            [
                (3, "Samsung SM-X700 — Front".to_string()),
                (0, "Samsung SM-X700 — Back".to_string()),
                (2, "Samsung SM-X700 — Wide".to_string()),
            ]
        );
    }

    #[test]
    fn too_long_a_maker_is_dropped_for_every_webcam() {
        let l = labels("Motorola-Mobility-LLC XT2345-12");
        assert_eq!(l[0].1, "XT2345-12 — Front");
        assert_eq!(l[2].1, "XT2345-12 — Wide");
        assert!(l.iter().all(|(_, label)| label.len() <= MAX_LABEL_BYTES));
    }

    #[test]
    fn without_optics_only_the_main_cameras() {
        let cams = choose("T", &parse_cameras(LIST), &HashMap::new());
        assert_eq!(cams.iter().map(|(c, _)| c.id).collect::<Vec<_>>(), [3, 0]);
    }

    #[test]
    fn webcams_wait_a_moment_for_the_tablet_to_come_back() {
        let gone = tokio::time::Instant::now();
        // Cable pulled with adb over Wi-Fi: back two seconds later.
        assert!(!grace_over(Some(gone), gone + Duration::from_secs(2)));
        assert!(grace_over(Some(gone), gone + UNPLUG_GRACE));
        // Still plugged in: nothing to wait for.
        assert!(!grace_over(None, gone + Duration::from_secs(60)));
    }

    #[test]
    fn removed_webcams_are_missing_once_the_tablet_is_back() {
        let feed = |id: u32, connected: bool| Feed {
            id: 0,
            camera: Camera { id, facing: Facing::Back, width: 0, height: 0 },
            label: String::new(),
            path: PathBuf::new(),
            stop: Arc::default(),
            watcher: None,
            readers: 0,
            connected,
            size: output_size(1),
            orientation: 0,
            child: None,
            camera_on: false,
            failures: 0,
        };
        let mut cams = Webcams {
            feeds: vec![feed(3, true), feed(0, true), feed(2, true)],
            cameras: choose("T", &parse_cameras(LIST), &parse_fields_of_view(DUMPSYS)),
            next_id: 0,
            serial: None,
            device: None,
            unplugged_at: None,
            rotation: 1,
            tx: mpsc::unbounded_channel().0,
        };
        let missing = |cams: &Webcams| cams.missing().iter().map(|(c, _)| c.id).collect::<Vec<_>>();
        assert!(missing(&cams).is_empty());
        // Only the webcam an app held outlived the wait.
        cams.feeds.truncate(1);
        assert_eq!(missing(&cams), [0, 2]);
        // The held webcam is another tablet's.
        cams.feeds[0].connected = false;
        assert_eq!(missing(&cams), [3, 0, 2]);
    }

    #[test]
    fn image_turns_with_the_tablet() {
        assert_eq!(capture_orientation(1), 0); // landscape, camera on top
        assert_eq!(capture_orientation(2), 90); // portrait, camera on the left
        assert_eq!(capture_orientation(3), 180);
        assert_eq!(capture_orientation(0), 270);
        assert_eq!(output_size(1), (1920, 1080));
        assert_eq!(output_size(3), (1920, 1080));
        assert_eq!(output_size(2), (1080, 1920));
        assert_eq!(output_size(0), (1080, 1920));
    }
}
