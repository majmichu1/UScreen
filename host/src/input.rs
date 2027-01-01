use crate::capture::EncoderSettings;
use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::time::{Duration, Instant};
use tokio_tungstenite::{accept_async_with_config, tungstenite::protocol::WebSocketConfig};
use tokio_tungstenite::tungstenite::Message;
use tracing::{error, info, warn};

// Linux input event constants
const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;

const SYN_REPORT: u16 = 0x00;

const BTN_TOUCH: u16 = 0x14a;
const BTN_TOOL_FINGER: u16 = 0x145;
const BTN_TOOL_PEN: u16 = 0x140;
const BTN_TOOL_RUBBER: u16 = 0x141;

const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_PRESSURE: u16 = 0x18;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;
const ABS_MT_PRESSURE: u16 = 0x3a;
const ABS_TILT_X: u16 = 0x1a;
const ABS_TILT_Y: u16 = 0x1b;

const BTN_STYLUS: u16 = 0x14b;
const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;

const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL: u16 = 0x08;
const REL_WHEEL_HI_RES: u16 = 0x0b;
const REL_HWHEEL_HI_RES: u16 = 0x0c;

// uinput ioctl constants (modern UI_DEV_SETUP/UI_ABS_SETUP API — the legacy
// uinput_user_dev write() API cannot declare axis resolution, which makes
// libinput reject the device: "missing tablet capabilities ... resolution")
const UI_SET_EVBIT: libc::c_ulong = 0x40045564;
const UI_SET_KEYBIT: libc::c_ulong = 0x40045565;
const UI_SET_RELBIT: libc::c_ulong = 0x40045566;
const UI_SET_ABSBIT: libc::c_ulong = 0x40045567;
const UI_SET_PROPBIT: libc::c_ulong = 0x4004556e;
const UI_DEV_SETUP: libc::c_ulong = 0x405c5503;
const UI_ABS_SETUP: libc::c_ulong = 0x401c5504;
const UI_DEV_CREATE: libc::c_ulong = 0x5501;
const UI_DEV_DESTROY: libc::c_ulong = 0x5502;

const BUS_VIRTUAL: u16 = 0x06;
const INPUT_PROP_DIRECT: i32 = 0x01;

/// Coordinates are injected in a fixed 0..65535 space — the compositor maps
/// the device onto the output, so the virtual display resolution can change
/// at runtime without recreating uinput devices.
const COORD_MAX: i32 = 65535;

/// Identity of the virtual input devices. These must stay stable: KDE keys the
/// device→output association in kcminputrc on vendor/product/name, so changing
/// any of them silently orphans the mapping written by `map_devices_to_output`.
const UINPUT_VENDOR: u16 = 0x4553;
const PRODUCT_TOUCH: u16 = 0x0001;
const PRODUCT_PEN: u16 = 0x0002;
const PRODUCT_POINTER: u16 = 0x0003;
const PRODUCT_TOUCHPAD: u16 = 0x0004;
const TOUCH_DEVICE_NAME: &str = "UScreen Touch";
const PEN_DEVICE_NAME: &str = "UScreen Pen";
const POINTER_DEVICE_NAME: &str = "UScreen Pointer";
const TOUCHPAD_DEVICE_NAME: &str = "UScreen Touchpad";

/// Device names and product ids for the N-th tablet. The first keeps the
/// original names and ids so existing KWin input mappings stay valid; every
/// further one gets a numbered name and its own product range, since KWin
/// keys its per-device settings on vendor/product/name.
#[derive(Clone, Debug)]
pub struct DeviceIdentity {
    pub touch: String,
    pub pen: String,
    pub pointer: String,
    pub touchpad: String,
    pub product_touch: u16,
    pub product_pen: u16,
    pub product_pointer: u16,
    pub product_touchpad: u16,
    /// How many of the three devices exist: 2 when pointer_handoff is off.
    pub device_count: usize,
}

impl DeviceIdentity {
    pub fn for_instance(instance: u32) -> Self {
        let suffix = if instance == 0 { String::new() } else { format!(" {}", instance + 1) };
        let base = (instance as u16) * 16;
        Self {
            touch: format!("{}{}", TOUCH_DEVICE_NAME, suffix),
            pen: format!("{}{}", PEN_DEVICE_NAME, suffix),
            pointer: format!("{}{}", POINTER_DEVICE_NAME, suffix),
            touchpad: format!("{}{}", TOUCHPAD_DEVICE_NAME, suffix),
            product_touch: PRODUCT_TOUCH + base,
            product_pen: PRODUCT_PEN + base,
            product_pointer: PRODUCT_POINTER + base,
            product_touchpad: PRODUCT_TOUCHPAD + base,
            device_count: 3,
        }
    }
    fn owns(&self, name: &str) -> bool {
        name == self.touch || name == self.pen || name == self.pointer
    }
}
/// ~310mm wide active area → 65535/310 ≈ 211 units/mm.
/// libinput requires a resolution on touchscreen/tablet axes.
const RESOLUTION_UNITS_PER_MM: i32 = 211;
/// The virtual pen's pressure axis runs 0..=PEN_PRESSURE_MAX.
const PEN_PRESSURE_MAX: i32 = 4096;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct InputAbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

#[repr(C)]
struct UinputAbsSetup {
    code: u16,
    _pad: u16,
    absinfo: InputAbsInfo,
}

#[repr(C)]
struct UinputSetup {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[derive(Deserialize, Debug)]
#[serde(tag = "type")]
pub enum InputEvent {
    #[serde(rename = "touch")]
    Touch {
        x: f64,
        y: f64,
        pressure: f64,
        action: u8,
        slot: u8,
    },
    #[serde(rename = "pen")]
    Pen {
        x: f64,
        y: f64,
        pressure: f64,
        tilt_x: f64,
        tilt_y: f64,
        /// True when the pen's eraser end is in use (TOOL_TYPE_ERASER).
        /// Emitted as BTN_TOOL_RUBBER so GIMP's eraser works.
        #[serde(default)]
        eraser: bool,
        /// 0=down 1=up 2=move 3=hover 4=hover_exit
        /// 5=stylus button down 6=stylus button up
        action: u8,
    },
    #[serde(rename = "resolution")]
    Resolution {
        width: u32,
        height: u32,
        /// Physical panel size, when the tablet knows it. Feeds the EDID so
        /// the desktop derives the right DPI and default scale.
        #[serde(default)]
        width_mm: u32,
        #[serde(default)]
        height_mm: u32,
    },
    /// Settings pushed from the tablet app's settings UI
    #[serde(rename = "config")]
    Config {
        bitrate: Option<u32>,
        fps: Option<u32>,
        encoder: Option<String>,
    },
    /// The tablet asking to switch between being a second screen and being a
    /// graphics tablet. Applied live: the host remaps the input devices onto
    /// the other output and brings the virtual display up or down to match.
    #[serde(rename = "mode")]
    Mode { pen_only: bool },
    /// Touchpad mode: the finger moved the pointer by this many tablet
    /// pixels, relative to where it was. The tablet does the gesture
    /// recognition; the computer only gets plain mouse events.
    #[serde(rename = "rel")]
    Rel { dx: f64, dy: f64 },
    /// Touchpad mode: a mouse button went down or up. 0 = left, 1 = right,
    /// 2 = middle.
    #[serde(rename = "button")]
    Button { button: u8, down: bool },
    /// Touchpad mode: two-finger scroll, in tablet pixels. Positive `dy` is
    /// the wheel turning forward (the content moves down), positive `dx` the
    /// content moving right; the tablet picks the direction it wants.
    #[serde(rename = "scroll")]
    Scroll { dx: f64, dy: f64 },
    /// Must be the first message on the socket. Proves the client is the
    /// tablet this daemon launched, not some other process on the loopback.
    #[serde(rename = "auth")]
    Auth { token: String },
    #[serde(rename = "mark_pause")]
    MarkPause { id: u64 },
    /// The tablet has this frame on screen. Closes the latency measurement
    /// loop — the host timed the frame out, so the round trip needs no clock
    /// agreement between the two devices.
    #[serde(rename = "rendered")]
    Rendered {
        seq: u32,
        /// Microseconds between receiving the frame and delivery of its render callback.
        #[serde(default)]
        decode_us: i64,
    },
}

#[derive(Serialize)]
pub struct InputResponse {
    pub status: String,
    pub width: u32,
    pub height: u32,
    /// Which bitstream the tablet should expect: "h264" or "hevc". It has to
    /// build the decoder before the first frame arrives, and the frames
    /// themselves carry nothing that identifies the codec.
    pub codec: String,
    /// Tells the tablet not to expect a video stream: it is acting as a
    /// graphics tablet for the host's own screen, not as a display.
    pub pen_only: bool,
    /// The computer's current stream settings. The tablet shows these and
    /// sends settings back only when the user presses Apply; until it knew
    /// them it re-sent its own remembered copy on every connect, which
    /// overwrote whatever was set in `config.toml` or the GUI (#37). Absent
    /// from a daemon that does not know about them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitrate_kbps: Option<u32>,
}

#[derive(Clone)]
pub struct InputConfig {
    pub port: u16,
    /// Which tablet this server belongs to (0 = the first). Decides device
    /// names, product ids, and which virtual output the devices map to.
    pub instance: u32,
    /// Session token the client must present first; `None` disables it.
    pub token: Option<String>,
    /// Bitstream the encoder produces, so connecting clients can be told.
    pub codec: String,
    pub virtual_width: u32,
    pub virtual_height: u32,
    /// Whether to create the "UScreen Pointer" device at all; see
    /// `FileConfig::pointer_handoff`.
    pub pointer_handoff: bool,
}

impl Default for InputConfig {
    fn default() -> Self {
        Self {
            port: 8891,
            instance: 0,
            token: None,
            codec: "h264".into(),
            virtual_width: 2960,
            virtual_height: 1848,
            pointer_handoff: true,
        }
    }
}

// Linux input_event struct (for writing to uinput)
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct LinuxInputEvent {
    tv_sec: i64,
    tv_usec: i64,
    type_: u16,
    code: u16,
    value: i32,
}

/// A uinput virtual input device for injecting touch/pen events into Linux.
/// Touch and pen are SEPARATE devices: libinput classifies a touchscreen and
/// a tablet pen differently and rejects a device that mixes both.
struct UInputDevice {
    file: File,
}

impl UInputDevice {
    fn open_uinput() -> Result<File> {
        OpenOptions::new()
            .write(true)
            .open("/dev/uinput")
            .context("Failed to open /dev/uinput. Ensure the uinput module is loaded and you have permissions (try: sudo modprobe uinput)")
    }

    /// Touchscreen device: multitouch + single-touch axes, INPUT_PROP_DIRECT.
    fn new_touch(name: &str, product: u16) -> Result<Self> {
        let file = Self::open_uinput()?;
        let fd = file.as_raw_fd();
        let w = COORD_MAX + 1;
        let h = COORD_MAX + 1;

        unsafe {
            Self::ioctl_val(fd, UI_SET_EVBIT, EV_SYN as i32)?;
            Self::ioctl_val(fd, UI_SET_EVBIT, EV_KEY as i32)?;
            Self::ioctl_val(fd, UI_SET_EVBIT, EV_ABS as i32)?;
            Self::ioctl_val(fd, UI_SET_PROPBIT, INPUT_PROP_DIRECT)?;

            Self::ioctl_val(fd, UI_SET_KEYBIT, BTN_TOUCH as i32)?;
            Self::ioctl_val(fd, UI_SET_KEYBIT, BTN_TOOL_FINGER as i32)?;

            Self::abs_setup(fd, ABS_X, 0, w - 1, RESOLUTION_UNITS_PER_MM)?;
            Self::abs_setup(fd, ABS_Y, 0, h - 1, RESOLUTION_UNITS_PER_MM)?;
            Self::abs_setup(fd, ABS_PRESSURE, 0, 4096, 0)?;
            Self::abs_setup(fd, ABS_MT_SLOT, 0, 9, 0)?;
            Self::abs_setup(fd, ABS_MT_POSITION_X, 0, w - 1, RESOLUTION_UNITS_PER_MM)?;
            Self::abs_setup(fd, ABS_MT_POSITION_Y, 0, h - 1, RESOLUTION_UNITS_PER_MM)?;
            Self::abs_setup(fd, ABS_MT_TRACKING_ID, 0, 65535, 0)?;
            Self::abs_setup(fd, ABS_MT_PRESSURE, 0, 4096, 0)?;

            Self::dev_setup_and_create(fd, name, product)?;
        }

        info!("uinput touchscreen '{}' created", name);
        std::thread::sleep(std::time::Duration::from_millis(200));
        Ok(Self { file })
    }

    /// Pen tablet device: stylus tool + pressure + tilt.
    /// No INPUT_PROP_DIRECT — that flag means "touchscreen" and causes KDE to
    /// activate the on-screen keyboard on every pen tap. Without it, libinput
    /// classifies this as a tablet tool (Wacom-style): the cursor follows the
    /// pen position and clicks work as mouse clicks.
    fn new_pen(name: &str, product: u16) -> Result<Self> {
        let file = Self::open_uinput()?;
        let fd = file.as_raw_fd();
        let w = COORD_MAX + 1;
        let h = COORD_MAX + 1;

        unsafe {
            Self::ioctl_val(fd, UI_SET_EVBIT, EV_SYN as i32)?;
            Self::ioctl_val(fd, UI_SET_EVBIT, EV_KEY as i32)?;
            Self::ioctl_val(fd, UI_SET_EVBIT, EV_ABS as i32)?;

            Self::ioctl_val(fd, UI_SET_KEYBIT, BTN_TOUCH as i32)?;
            Self::ioctl_val(fd, UI_SET_KEYBIT, BTN_TOOL_PEN as i32)?;
            // Eraser end: reported as TOOL_TYPE_ERASER on Android, mapped to
            // BTN_TOOL_RUBBER here so GIMP's eraser tool follows the pen.
            Self::ioctl_val(fd, UI_SET_KEYBIT, BTN_TOOL_RUBBER as i32)?;
            // libinput requires the stylus button capability on pen devices
            Self::ioctl_val(fd, UI_SET_KEYBIT, BTN_STYLUS as i32)?;

            Self::abs_setup(fd, ABS_X, 0, w - 1, RESOLUTION_UNITS_PER_MM)?;
            Self::abs_setup(fd, ABS_Y, 0, h - 1, RESOLUTION_UNITS_PER_MM)?;
            Self::abs_setup(fd, ABS_PRESSURE, 0, PEN_PRESSURE_MAX, 0)?;
            // Tilt in whole degrees
            Self::abs_setup(fd, ABS_TILT_X, -90, 90, 0)?;
            Self::abs_setup(fd, ABS_TILT_Y, -90, 90, 0)?;

            Self::dev_setup_and_create(fd, name, product)?;
        }

        info!("uinput pen tablet '{}' created", name);
        std::thread::sleep(std::time::Duration::from_millis(200));
        Ok(Self { file })
    }

    /// An absolute-positioning pointer, the same shape as a VM's virtual
    /// tablet. It exists for one reason: a tablet tool's cursor is hidden the
    /// moment the tool leaves proximity, which is correct for a Wacom on a desk
    /// but wrong here — lift the pen and you lose all sense of where you were
    /// pointing. Parking this pointer at the last pen position leaves an
    /// ordinary mouse cursor sitting there.
    ///
    /// No INPUT_PROP_DIRECT (that would make it a touchscreen and bring the
    /// on-screen keyboard with it) and no BTN_TOOL_PEN (that would make it a
    /// second tablet).
    fn new_pointer(name: &str, product: u16) -> Result<Self> {
        let file = Self::open_uinput()?;
        let fd = file.as_raw_fd();
        let w = COORD_MAX + 1;

        unsafe {
            Self::ioctl_val(fd, UI_SET_EVBIT, EV_SYN as i32)?;
            Self::ioctl_val(fd, UI_SET_EVBIT, EV_KEY as i32)?;
            Self::ioctl_val(fd, UI_SET_EVBIT, EV_ABS as i32)?;
            Self::ioctl_val(fd, UI_SET_KEYBIT, BTN_LEFT as i32)?;
            Self::abs_setup(fd, ABS_X, 0, w - 1, RESOLUTION_UNITS_PER_MM)?;
            Self::abs_setup(fd, ABS_Y, 0, w - 1, RESOLUTION_UNITS_PER_MM)?;
            Self::dev_setup_and_create(fd, name, product)?;
        }

        info!("uinput pointer '{}' created", name);
        std::thread::sleep(std::time::Duration::from_millis(200));
        Ok(Self { file })
    }

    /// A plain relative mouse. Created the first time touchpad mode sends
    /// something, so people who never use it never get the extra device.
    fn new_mouse(name: &str, product: u16) -> Result<Self> {
        let file = Self::open_uinput()?;
        let fd = file.as_raw_fd();

        unsafe {
            Self::ioctl_val(fd, UI_SET_EVBIT, EV_SYN as i32)?;
            Self::ioctl_val(fd, UI_SET_EVBIT, EV_KEY as i32)?;
            Self::ioctl_val(fd, UI_SET_EVBIT, EV_REL as i32)?;
            for b in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE] {
                Self::ioctl_val(fd, UI_SET_KEYBIT, b as i32)?;
            }
            for r in [REL_X, REL_Y, REL_WHEEL, REL_HWHEEL, REL_WHEEL_HI_RES, REL_HWHEEL_HI_RES] {
                Self::ioctl_val(fd, UI_SET_RELBIT, r as i32)?;
            }
            Self::dev_setup_and_create(fd, name, product)?;
        }

        info!("uinput mouse '{}' created", name);
        std::thread::sleep(std::time::Duration::from_millis(200));
        Ok(Self { file })
    }

    fn move_by(&mut self, dx: i32, dy: i32) -> Result<()> {
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        if dx != 0 { self.emit(EV_REL, REL_X, dx)?; }
        if dy != 0 { self.emit(EV_REL, REL_Y, dy)?; }
        self.syn()
    }

    fn press(&mut self, button: u8, down: bool) -> Result<()> {
        let code = match button {
            1 => BTN_RIGHT,
            2 => BTN_MIDDLE,
            _ => BTN_LEFT,
        };
        self.emit(EV_KEY, code, down as i32)?;
        self.syn()
    }

    /// Scroll by `dx`/`dy` in high-resolution units (120 per wheel notch, the
    /// kernel's convention). The legacy whole-notch axes are fed from the
    /// remainder so applications that ignore the hi-res ones still scroll.
    fn scroll_by(&mut self, dx: i32, dy: i32, rest: &mut (i32, i32)) -> Result<()> {
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        if dy != 0 {
            self.emit(EV_REL, REL_WHEEL_HI_RES, dy)?;
            rest.1 += dy;
            let notches = rest.1 / 120;
            if notches != 0 {
                self.emit(EV_REL, REL_WHEEL, notches)?;
                rest.1 -= notches * 120;
            }
        }
        if dx != 0 {
            self.emit(EV_REL, REL_HWHEEL_HI_RES, dx)?;
            rest.0 += dx;
            let notches = rest.0 / 120;
            if notches != 0 {
                self.emit(EV_REL, REL_HWHEEL, notches)?;
                rest.0 -= notches * 120;
            }
        }
        self.syn()
    }

    unsafe fn abs_setup(fd: i32, code: u16, min: i32, max: i32, resolution: i32) -> Result<()> {
        let setup = UinputAbsSetup {
            code,
            _pad: 0,
            absinfo: InputAbsInfo {
                value: 0,
                minimum: min,
                maximum: max,
                fuzz: 0,
                flat: 0,
                resolution,
            },
        };
        Self::ioctl_val(fd, UI_SET_ABSBIT, code as i32)?;
        if libc::ioctl(fd, UI_ABS_SETUP, &setup as *const UinputAbsSetup) < 0 {
            anyhow::bail!(
                "UI_ABS_SETUP({:#x}) failed: {}",
                code,
                std::io::Error::last_os_error()
            );
        }
        Ok(())
    }

    unsafe fn dev_setup_and_create(fd: i32, name: &str, product: u16) -> Result<()> {
        let mut setup = UinputSetup {
            bustype: BUS_VIRTUAL,
            vendor: UINPUT_VENDOR,
            product,
            version: 1,
            name: [0u8; 80],
            ff_effects_max: 0,
        };
        let name_bytes = name.as_bytes();
        let len = name_bytes.len().min(79);
        setup.name[..len].copy_from_slice(&name_bytes[..len]);

        if libc::ioctl(fd, UI_DEV_SETUP, &setup as *const UinputSetup) < 0 {
            anyhow::bail!("UI_DEV_SETUP failed: {}", std::io::Error::last_os_error());
        }
        if libc::ioctl(fd, UI_DEV_CREATE) < 0 {
            anyhow::bail!("UI_DEV_CREATE failed: {}", std::io::Error::last_os_error());
        }
        Ok(())
    }

    unsafe fn ioctl_val(fd: i32, request: libc::c_ulong, value: i32) -> Result<()> {
        if libc::ioctl(fd, request as libc::c_ulong, value) < 0 {
            anyhow::bail!(
                "ioctl({:#x}, {}) failed: {}",
                request,
                value,
                std::io::Error::last_os_error()
            );
        }
        Ok(())
    }

    fn emit(&mut self, type_: u16, code: u16, value: i32) -> Result<()> {
        let ev = LinuxInputEvent {
            tv_sec: 0,
            tv_usec: 0,
            type_,
            code,
            value,
        };
        let bytes: &[u8] = unsafe {
            std::slice::from_raw_parts(
                &ev as *const LinuxInputEvent as *const u8,
                std::mem::size_of::<LinuxInputEvent>(),
            )
        };
        self.file.write_all(bytes)?;
        Ok(())
    }

    fn syn(&mut self) -> Result<()> {
        self.emit(EV_SYN, SYN_REPORT, 0)?;
        self.file.flush()?;
        Ok(())
    }

    fn inject_touch(&mut self, x: i32, y: i32, pressure: i32, action: u8, slot: u8) -> Result<()> {
        match action {
            0 => {
                // DOWN
                self.emit(EV_ABS, ABS_MT_SLOT, slot as i32)?;
                self.emit(EV_ABS, ABS_MT_TRACKING_ID, slot as i32)?;
                self.emit(EV_ABS, ABS_MT_POSITION_X, x)?;
                self.emit(EV_ABS, ABS_MT_POSITION_Y, y)?;
                self.emit(EV_ABS, ABS_MT_PRESSURE, pressure)?;
                self.emit(EV_KEY, BTN_TOUCH, 1)?;
                self.emit(EV_KEY, BTN_TOOL_FINGER, 1)?;
                self.emit(EV_ABS, ABS_X, x)?;
                self.emit(EV_ABS, ABS_Y, y)?;
                self.emit(EV_ABS, ABS_PRESSURE, pressure)?;
                self.syn()?;
            }
            1 => {
                // UP
                self.emit(EV_ABS, ABS_MT_SLOT, slot as i32)?;
                self.emit(EV_ABS, ABS_MT_TRACKING_ID, -1)?;
                self.emit(EV_KEY, BTN_TOUCH, 0)?;
                self.emit(EV_KEY, BTN_TOOL_FINGER, 0)?;
                self.emit(EV_ABS, ABS_PRESSURE, 0)?;
                self.syn()?;
            }
            2 => {
                // MOVE - combine with previous if possible
                self.emit(EV_ABS, ABS_MT_SLOT, slot as i32)?;
                self.emit(EV_ABS, ABS_MT_POSITION_X, x)?;
                self.emit(EV_ABS, ABS_MT_POSITION_Y, y)?;
                self.emit(EV_ABS, ABS_MT_PRESSURE, pressure)?;
                self.emit(EV_ABS, ABS_X, x)?;
                self.emit(EV_ABS, ABS_Y, y)?;
                self.emit(EV_ABS, ABS_PRESSURE, pressure)?;
                self.syn()?;
            }
            _ => {}
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn inject_pen(
        &mut self,
        x: i32,
        y: i32,
        pressure: i32,
        tilt_x: i32,
        tilt_y: i32,
        action: u8,
        eraser: bool,
    ) -> Result<()> {
        // The active tablet-tool key depends on which end of the pen is in
        // use. An S Pen flipped to its eraser end reports TOOL_TYPE_ERASER.
        let tool = if eraser { BTN_TOOL_RUBBER } else { BTN_TOOL_PEN };
        // A pen that is touching reports some pressure. A very light tap can
        // arrive from the tablet as exactly 0 (a Xiaomi Focus Pen Pro does),
        // which says "touching" with BTN_TOUCH and "not touching" with the
        // pressure, and libinput, which decides tip-down from pressure when
        // the device has a pressure axis, then drops the tap. Hover and the
        // lift keep sending 0.
        let contact_pressure = pressure.clamp(1, PEN_PRESSURE_MAX);
        match action {
            0 => {
                // DOWN, in two frames.
                //
                // A tablet tool has to enter proximity before it can touch:
                // libinput wants to see the tool appear at a position, and only
                // then the tip come down. Announcing both in a single event
                // frame makes the first tap after picking up the pen land at
                // the previous cursor position, or get dropped entirely.
                self.emit(EV_KEY, tool, 1)?;
                self.emit(EV_ABS, ABS_X, x)?;
                self.emit(EV_ABS, ABS_Y, y)?;
                self.emit(EV_ABS, ABS_TILT_X, tilt_x)?;
                self.emit(EV_ABS, ABS_TILT_Y, tilt_y)?;
                self.syn()?;

                self.emit(EV_KEY, BTN_TOUCH, 1)?;
                self.emit(EV_ABS, ABS_PRESSURE, contact_pressure)?;
                self.syn()?;
            }
            1 => {
                // UP — tip comes off the glass while the tool stays in proximity.
                //
                // The lift position is the pen's last sample, so it goes out
                // with tip-up while BTN_TOOL_PEN/RUBBER remains 1. Leaving
                // proximity is reported separately by hover-exit (action 4),
                // disconnect cleanup, or a mode switch; dropping the tool key
                // on every lift made taps report proximity-out prematurely.
                self.emit(EV_ABS, ABS_X, x)?;
                self.emit(EV_ABS, ABS_Y, y)?;
                self.emit(EV_ABS, ABS_TILT_X, tilt_x)?;
                self.emit(EV_ABS, ABS_TILT_Y, tilt_y)?;
                self.emit(EV_KEY, BTN_TOUCH, 0)?;
                self.emit(EV_ABS, ABS_PRESSURE, 0)?;
                self.syn()?;
            }
            2 => {
                // MOVE (pressing)
                self.emit(EV_ABS, ABS_X, x)?;
                self.emit(EV_ABS, ABS_Y, y)?;
                self.emit(EV_ABS, ABS_PRESSURE, contact_pressure)?;
                self.emit(EV_ABS, ABS_TILT_X, tilt_x)?;
                self.emit(EV_ABS, ABS_TILT_Y, tilt_y)?;
                self.syn()?;
            }
            3 => {
                // HOVER — pen near screen, cursor follows without clicking.
                // Requires no INPUT_PROP_DIRECT on the device (we removed it)
                // so libinput classifies this as a tablet tool in proximity.
                // Also assert BTN_TOUCH=0 so a hover sample after a dropped or
                // cancelled tip-up can never leave the pen tip stuck down.
                self.emit(EV_KEY, tool, 1)?;
                self.emit(EV_KEY, BTN_TOUCH, 0)?;
                self.emit(EV_ABS, ABS_X, x)?;
                self.emit(EV_ABS, ABS_Y, y)?;
                self.emit(EV_ABS, ABS_PRESSURE, 0)?;
                self.emit(EV_ABS, ABS_TILT_X, tilt_x)?;
                self.emit(EV_ABS, ABS_TILT_Y, tilt_y)?;
                self.syn()?;
            }
            4 => {
                // HOVER_EXIT — pen left proximity
                self.emit(EV_KEY, BTN_TOUCH, 0)?;
                self.emit(EV_KEY, BTN_TOOL_PEN, 0)?;
                self.emit(EV_KEY, BTN_TOOL_RUBBER, 0)?;
                self.emit(EV_ABS, ABS_PRESSURE, 0)?;
                self.syn()?;
            }
            5 => {
                // STYLUS BUTTON DOWN (S Pen side button → right-click in GIMP)
                self.emit(EV_KEY, BTN_STYLUS, 1)?;
                self.syn()?;
            }
            6 => {
                // STYLUS BUTTON UP
                self.emit(EV_KEY, BTN_STYLUS, 0)?;
                self.syn()?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Lift the pen tip in its own frame without leaving proximity.
    fn inject_pen_tip_up(&mut self) -> Result<()> {
        self.emit(EV_KEY, BTN_TOUCH, 0)?;
        self.emit(EV_ABS, ABS_PRESSURE, 0)?;
        self.syn()
    }
}

fn norm_to_abs(v: f64) -> i32 {
    if !v.is_finite() {
        return 0;
    }
    (v.clamp(0.0, 1.0) * COORD_MAX as f64).round() as i32
}

/// Map a 0..=COORD_MAX pen coordinate into an output's fractional slice of the
/// desktop bounding box without truncating onto a neighboring monitor at the
/// top or left edge.
fn project_pointer_coord(origin: f64, span: f64, raw: i32) -> i32 {
    let u = raw.clamp(0, COORD_MAX) as f64 / COORD_MAX as f64;
    let lo = (origin * COORD_MAX as f64).ceil().clamp(0.0, COORD_MAX as f64) as i32;
    let hi = ((origin + span) * COORD_MAX as f64).floor().clamp(0.0, COORD_MAX as f64) as i32;
    let pos = ((origin + u * span) * COORD_MAX as f64).round() as i32;
    if lo <= hi {
        pos.clamp(lo, hi)
    } else {
        pos.clamp(0, COORD_MAX)
    }
}

impl Drop for UInputDevice {
    fn drop(&mut self) {
        unsafe {
            let fd = self.file.as_raw_fd();
            libc::ioctl(fd, UI_DEV_DESTROY as libc::c_ulong);
        }
        info!("uinput device destroyed");
    }
}

// Android can send HOVER_EXIT immediately before DOWN. Give that transition
// time to finish, but also recover if a real exit never arrives.
const PEN_EXIT_GRACE: Duration = Duration::from_millis(40);
const PEN_HOVER_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, PartialEq, Eq)]
enum PenState {
    Out,
    Contact,
    Hover(Instant),
    Exiting(Instant),
}

impl PenState {
    fn deadline(self, finger_down: bool) -> Option<Instant> {
        match self {
            Self::Hover(at) if !finger_down => Some(at + PEN_HOVER_TIMEOUT),
            Self::Hover(at) | Self::Exiting(at) => Some(at + PEN_EXIT_GRACE),
            // A stationary long press may send no motion events.
            Self::Contact | Self::Out => None,
        }
    }
}

/// How the plain absolute pointer (`UScreen Pointer`) should map the pen's
/// last position onto the desktop when the pen leaves proximity.
#[derive(Clone, Copy, Debug, PartialEq)]
enum PointerArea {
    /// Compositor maps the pointer directly to the target output (X11/GNOME),
    /// so raw 0..65535 coordinates are already correct.
    Direct,
    /// Compositor spreads absolute pointers across the full desktop bounding
    /// box (KWin/Hyprland): project into `(ox, oy, ow, oh)` fractions.
    Region(f64, f64, f64, f64),
    /// Output mapping is in flight or unavailable on a bounding-box desktop:
    /// suppress pointer handoff rather than warping the cursor to the wrong
    /// monitor (e.g. stale pen-only coordinates on the laptop screen).
    Suppressed,
}

/// Some styluses (notably USI 2.0 pens with a rear eraser) report 8-bit
/// (`0..=255`) or zero contact pressure on a 12-bit (`0..=4095`) pressure
/// axis. Android normalizes by the device-wide 4095 maximum, leaving the
/// eraser capped at ~6.2% (`255/4096`) or 0% (clamped to `1/4096`), which
/// makes pressure-sensitive erasers draw a hairline stroke.
///
/// Detect those capped erasers from repeated contact samples and rescale them
/// onto `1..=PEN_PRESSURE_MAX`, while leaving full-range pressure erasers
/// untouched.
const ERASER_8BIT_MIN: i32 = 254;
const ERASER_8BIT_MAX: i32 = 256;
const ERASER_CALIBRATION_SAMPLES: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EraserPressureMode {
    Unknown {
        eight_bit_streak: u8,
        eight_bit_peak: i32,
        zero_streak: u8,
    },
    FullRange,
    EightBit { ceiling: i32 },
    NoPressure,
}

impl EraserPressureMode {
    const fn new() -> Self {
        Self::Unknown {
            eight_bit_streak: 0,
            eight_bit_peak: 0,
            zero_streak: 0,
        }
    }

    fn normalize(&mut self, raw: i32) -> i32 {
        let p = raw.clamp(0, PEN_PRESSURE_MAX);
        // Any sample above the 8-bit ceiling proves a real full-range eraser.
        if p > ERASER_8BIT_MAX {
            if matches!(*self, Self::EightBit { .. } | Self::NoPressure) {
                info!(
                    "Eraser reported {}/{} — switching back to full-range pressure",
                    p, PEN_PRESSURE_MAX
                );
            }
            *self = Self::FullRange;
            return p;
        }

        match *self {
            Self::FullRange => p,
            Self::EightBit { ceiling } => {
                let c = ceiling.max(p).max(1);
                if c != ceiling {
                    *self = Self::EightBit { ceiling: c };
                }
                if p == 0 {
                    0
                } else {
                    ((p as i64 * PEN_PRESSURE_MAX as i64 + (c as i64 / 2)) / c as i64)
                        .clamp(1, PEN_PRESSURE_MAX as i64) as i32
                }
            }
            Self::NoPressure => {
                if p == 0 {
                    PEN_PRESSURE_MAX
                } else {
                    *self = Self::new();
                    self.normalize(p)
                }
            }
            Self::Unknown {
                mut eight_bit_streak,
                mut eight_bit_peak,
                mut zero_streak,
            } => {
                if (ERASER_8BIT_MIN..=ERASER_8BIT_MAX).contains(&p) {
                    eight_bit_streak = eight_bit_streak.saturating_add(1);
                    eight_bit_peak = eight_bit_peak.max(p);
                    zero_streak = 0;
                    if eight_bit_streak >= ERASER_CALIBRATION_SAMPLES {
                        let ceiling = eight_bit_peak;
                        info!(
                            "Eraser pressure capped at {}/{} — rescaling eraser to full range",
                            ceiling, PEN_PRESSURE_MAX
                        );
                        *self = Self::EightBit { ceiling };
                        return self.normalize(p);
                    }
                } else if p == 0 {
                    zero_streak = zero_streak.saturating_add(1);
                    eight_bit_streak = 0;
                    if zero_streak >= ERASER_CALIBRATION_SAMPLES {
                        info!("Eraser reports zero contact pressure — using full pressure for eraser strokes");
                        *self = Self::NoPressure;
                        return PEN_PRESSURE_MAX;
                    }
                } else {
                    eight_bit_streak = 0;
                    zero_streak = 0;
                }
                *self = Self::Unknown {
                    eight_bit_streak,
                    eight_bit_peak,
                    zero_streak,
                };
                p
            }
        }
    }
}

/// The pair of virtual input devices backing one tablet connection.
struct InjectDevices {
    touch: Option<UInputDevice>,
    pen: Option<UInputDevice>,
    /// Takes over the cursor when the pen leaves proximity, so it stays where
    /// the user last pointed instead of vanishing.
    pointer: Option<UInputDevice>,
    /// Relative mouse for touchpad mode, made on first use.
    mouse: Option<UInputDevice>,
    mouse_name: String,
    mouse_product: u16,
    /// Mouse buttons held down (bit 0 left, 1 right, 2 middle), so a dropped
    /// connection releases them.
    mouse_buttons: u8,
    /// Scroll left over after whole notches were sent, per axis.
    scroll_rest: (i32, i32),
    /// Sub-pixel remainder of pointer movement.
    rel_rest: (f64, f64),
    last_pen_pos: Option<(i32, i32)>,
    /// Where the output the pen addresses sits on the desktop, as fractions
    /// of the whole desktop: (x, y, width, height).
    ///
    /// The pen is a tablet tool and KWin puts it inside the output named in
    /// `outputName`. The plain absolute pointer is not a tablet tool, and
    /// KWin spreads it across the entire desktop whatever that property
    /// says — so parking it at the pen's own coordinates dropped the cursor
    /// somewhere else entirely, further left and lower the larger the rest
    /// of the desktop was (#18). Converting here puts it where the pen was.
    pointer_area: PointerArea,
    /// Bitmask of MT slots that currently have an active tracking ID
    /// (DOWN received, no matching UP yet). Bit N → slot N, up to slot 15.
    active_slots: u16,
    pen_state: PenState,
    /// Active tablet tool key (`BTN_TOOL_PEN` or `BTN_TOOL_RUBBER`) while in
    /// proximity, so switching ends leaves proximity cleanly first.
    active_pen_tool: Option<u16>,
    /// Rescales 8-bit/zero-pressure rear erasers onto `0..=PEN_PRESSURE_MAX`.
    eraser_pressure: EraserPressureMode,
    /// S Pen side button currently held (BTN_STYLUS). Tracked so a held
    /// button is released cleanly if the connection drops.
    pen_button: bool,
}

impl InjectDevices {
    /// Release a stuck pen tip without leaving proximity.
    fn release_pen_tip(&mut self) {
        if self.pen_state == PenState::Contact {
            if let Some(ref mut dev) = self.pen {
                if let Err(e) = dev.inject_pen_tip_up() {
                    warn!("Failed to release pen tip: {}", e);
                }
            }
            self.pen_state = PenState::Hover(Instant::now());
        }
    }

    fn release_pen(&mut self) {
        if self.pen_state != PenState::Out || self.active_pen_tool.is_some() {
            // If the tip is still down (dropped UP, disconnect, or mode switch
            // mid-stroke), emit tip-up in its own frame first so libinput sees
            // a clean zero-pressure tip release before proximity-out.
            if self.pen_state == PenState::Contact {
                if let Some(ref mut dev) = self.pen {
                    if let Err(e) = dev.inject_pen_tip_up() {
                        warn!("Failed to release pen tip: {}", e);
                    }
                }
            }
            if let Some(ref mut dev) = self.pen {
                if let Err(e) = dev.inject_pen(0, 0, 0, 0, 0, 4, false) {
                    warn!("Failed to release pen: {}", e);
                }
            }
            self.pen_state = PenState::Out;
        }
        self.active_pen_tool = None;
        if self.pen_button {
            if let Some(ref mut dev) = self.pen {
                let _ = dev.emit(EV_KEY, BTN_STYLUS, 0);
                let _ = dev.syn();
            }
        }
        self.pen_button = false;
    }

    fn expire_pen(&mut self, now: Instant, finger_down: bool) {
        if self.pen_state.deadline(finger_down).is_some_and(|at| now >= at) {
            self.release_pen();
            self.handoff_pointer();
        }
    }

    /// Release all active contacts cleanly before the connection closes.
    /// Without this, a stuck MT slot or a pen left in proximity causes
    /// the next connection to inherit phantom input events.
    fn release_all(&mut self) {
        if let Some(ref mut dev) = self.touch {
            for slot in 0u8..16 {
                if self.active_slots & (1u16 << slot) != 0 {
                    let _ = dev.emit(EV_ABS, ABS_MT_SLOT, slot as i32);
                    let _ = dev.emit(EV_ABS, ABS_MT_TRACKING_ID, -1);
                }
            }
            if self.active_slots != 0 {
                let _ = dev.emit(EV_KEY, BTN_TOUCH, 0);
                let _ = dev.emit(EV_KEY, BTN_TOOL_FINGER, 0);
                let _ = dev.syn();
            }
        }
        self.active_slots = 0;

        self.release_pen();
        self.last_pen_pos = None;

        if self.mouse_buttons != 0 {
            if let Some(ref mut dev) = self.mouse {
                for (bit, code) in [(1u8, BTN_LEFT), (2, BTN_RIGHT), (4, BTN_MIDDLE)] {
                    if self.mouse_buttons & bit != 0 {
                        let _ = dev.emit(EV_KEY, code, 0);
                    }
                }
                let _ = dev.syn();
            }
        }
        self.mouse_buttons = 0;
        self.rel_rest = (0.0, 0.0);
        self.scroll_rest = (0, 0);
    }

    /// Clear contacts, proximity, and pen/cursor handoff state on a mode
    /// switch so pen-only coordinates cannot leak into display mode (or vice
    /// versa) while the target output is coming up and settling.
    fn reset_for_mode_switch(&mut self, suppress_pointer: bool) {
        self.release_all();
        if let Some(ref mut dev) = self.pen {
            let _ = dev.emit(EV_KEY, BTN_TOUCH, 0);
            let _ = dev.emit(EV_KEY, BTN_TOOL_PEN, 0);
            let _ = dev.emit(EV_KEY, BTN_TOOL_RUBBER, 0);
            let _ = dev.emit(EV_ABS, ABS_PRESSURE, 0);
            let _ = dev.syn();
        }
        if suppress_pointer {
            self.pointer_area = PointerArea::Suppressed;
        }
    }

    /// Park the plain pointer at the pen's last position when the pen leaves
    /// proximity, mapped into the target output's desktop region.
    fn handoff_pointer(&mut self) {
        let Some((px, py)) = self.last_pen_pos.take() else {
            return;
        };
        let target = match self.pointer_area {
            PointerArea::Region(ox, oy, ow, oh) => Some((
                project_pointer_coord(ox, ow, px),
                project_pointer_coord(oy, oh, py),
            )),
            PointerArea::Direct => Some((px, py)),
            PointerArea::Suppressed => None,
        };
        if let Some((px, py)) = target {
            if let Some(ref mut dev) = self.pointer {
                let _ = dev.emit(EV_ABS, ABS_X, px.clamp(0, COORD_MAX));
                let _ = dev.emit(EV_ABS, ABS_Y, py.clamp(0, COORD_MAX));
                let _ = dev.syn();
            }
        }
    }

    /// The touchpad-mode mouse, created on first use. `None` when uinput is
    /// not available, in which case the events are dropped (and logged once,
    /// by the failed creation).
    fn mouse(&mut self) -> Option<&mut UInputDevice> {
        if self.mouse.is_none() {
            match UInputDevice::new_mouse(&self.mouse_name, self.mouse_product) {
                Ok(dev) => self.mouse = Some(dev),
                Err(e) => {
                    warn!("No touchpad device: {}. Touchpad mode will do nothing.", e);
                    return None;
                }
            }
        }
        self.mouse.as_mut()
    }
}

/// High-resolution wheel units per tablet pixel of two-finger travel: one
/// notch (120 units) per 40 px, about what a laptop touchpad feels like.
const SCROLL_UNITS_PER_PX: f64 = 3.0;

const KWIN_INPUT_IFACE: &str = "org.kde.KWin.InputDevice";

/// The screen the user is actually looking at: the first enabled output that is
/// not one of ours. In pen-only mode the tablet drives this one, so the pen has
/// to be mapped onto it rather than onto the virtual display.
async fn primary_non_evdi_output() -> Option<String> {
    let evdi: Vec<String> = crate::vdisplay::evdi_connectors()
        .into_iter()
        .map(|c| c.name)
        .collect();
    let out = tokio::process::Command::new("kscreen-doctor")
        .arg("-j")
        .output()
        .await
        .ok()?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let outputs = v.get("outputs")?.as_array()?;
    let mut fallback = None;
    // Plasma 6 dropped the boolean `primary` for a `priority` where 1 is the
    // primary screen; looking only for `primary` found none and took the first
    // enabled output in the list, which on a multi-monitor desktop is not
    // necessarily the one in front of the user.
    let mut best: Option<(u64, String)> = None;
    for o in outputs {
        let name = o.get("name").and_then(|v| v.as_str())?.to_string();
        if evdi.contains(&name) || !o.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false) {
            continue;
        }
        if o.get("primary").and_then(|v| v.as_bool()).unwrap_or(false) {
            return Some(name);
        }
        if let Some(p) = o.get("priority").and_then(|v| v.as_u64()) {
            if best.as_ref().is_none_or(|(bp, _)| p < *bp) {
                best = Some((p, name.clone()));
            }
        }
        fallback.get_or_insert(name);
    }
    best.map(|(_, n)| n).or(fallback)
}

async fn kwin_device_property(sysname: &str, property: &str) -> Option<String> {
    crate::kwin::get_property(
        &format!("/org/kde/KWin/InputDevice/{}", sysname),
        KWIN_INPUT_IFACE,
        property,
    )
    .await
}

/// Pin the virtual input devices to the virtual display.
///
/// An absolute-positioning device is meaningless without knowing which screen
/// it addresses. Left unmapped, libinput spreads it across the whole desktop:
/// touching the middle of the tablet lands the cursor somewhere on the laptop
/// panel, and drawing with the pen goes to the wrong monitor entirely.
///
/// This is done over KWin's D-Bus interface rather than by writing kcminputrc.
/// Writing the config file looks like the obvious route and does produce the
/// documented `[Libinput][vendor][product][name] OutputName=` entry, but KWin
/// does not apply it to these devices — verified by reading the property back
/// and finding it empty, both when written before and after device creation.
/// Setting the property directly takes effect immediately, and KWin persists it
/// itself.
async fn map_devices_to_output(pen_only: bool, ident: &DeviceIdentity, card: Option<u32>) -> Option<String> {
    if crate::gnome::active() {
        return map_devices_on_gnome(pen_only, ident, card).await;
    }
    if crate::x11::active() {
        return map_devices_on_x11(pen_only, ident, card).await;
    }
    let Some(output) = target_output(pen_only, card, std::time::Duration::from_secs(10)).await
    else {
        if pen_only {
            warn!("No physical output found — pen will address the whole desktop");
        } else {
            warn!("No EVDI output found — touch and pen will address the whole desktop");
        }
        return None;
    };

    // KWin registers a device slightly after uinput creates it, so retry
    // rather than racing it. The same loop also covers a mapping that KWin
    // accepted but did not keep, which is what the read-back below catches.
    for attempt in 0..20 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }

        let Some(devices) = crate::kwin::list_strings(
            "/org/kde/KWin/InputDevice",
            "org.kde.KWin.InputDeviceManager",
            "devicesSysNames",
        )
        .await
        else {
            warn!("KWin did not answer — input devices stay unmapped");
            return None;
        };

        let mut mapped = 0;
        for sysname in devices {
            let Some(name) = kwin_device_property(&sysname, "name").await else {
                continue;
            };
            if !ident.owns(&name)
            {
                continue;
            }
            let ok = crate::kwin::set_property(
                &format!("/org/kde/KWin/InputDevice/{}", sysname),
                KWIN_INPUT_IFACE,
                "outputName",
                "s",
                &output,
            )
            .await;
            match ok {
                true => {
                    // A successful Set is not proof: KWin answers ok and then
                    // keeps the old value when the output is not usable yet.
                    // Only what reads back counts, so a lost mapping is
                    // retried on the next pass instead of logged as done.
                    match kwin_device_property(&sysname, "outputName").await {
                        Some(now) if now == output => {
                            info!("Mapped '{}' ({}) to output {}", name, sysname, output);
                            mapped += 1;
                        }
                        now => warn!(
                            "Mapping '{}' to {} did not take (KWin reports {:?}) — retrying",
                            name,
                            output,
                            now.unwrap_or_default()
                        ),
                    }
                }
                false => warn!("Could not map '{}': KWin refused the outputName property", name),
            }
        }

        if mapped >= ident.device_count {
            return Some(output);
        }
    }

    warn!("Input devices did not appear in KWin within 5s — mapping skipped");
    Some(output)
}

/// The Hyprland counterpart of the KWin mapping above. Only touch and pen are
/// pinned: the pointer device is handled by `pointer_area` either way.
///
/// Waits until the target output exists and the surrounding monitor layout
/// settles (e.g. after `hypr_helper` applies its mode and any monitor-profile
/// daemon finishes moving the output) before binding by output name.
async fn map_devices_on_hyprland(
    pen_only: bool,
    ident: &DeviceIdentity,
    card: Option<u32>,
) -> Option<(String, Option<(f64, f64, f64, f64)>)> {
    let settled = if pen_only {
        let all = crate::vdisplay::output_names(None);
        crate::hyprland::primary_output(&all).await
    } else {
        let mine = crate::vdisplay::output_names(card);
        crate::hyprland::wait_on_settled(&mine, std::time::Duration::from_secs(10)).await
    };
    let Some((output, monitors)) = settled else {
        warn!("Hyprland has no output to map onto — touch and pen will address the whole desktop");
        return None;
    };
    let names = [ident.touch.as_str(), ident.pen.as_str()];
    if crate::hyprland::map_devices_with_retry(&names, &output).await < names.len() {
        warn!("Hyprland did not list both input devices within 5s — mapping incomplete");
    }
    let area = crate::hyprland::output_area_from_monitors(&monitors, &output);
    Some((output, area))
}

/// GNOME on Wayland: per-device settings keyed on the EDID triple; see
/// `gnome.rs`. The plain pointer has no such setting, so it keeps whatever
/// GNOME does with an absolute pointer.
async fn map_devices_on_gnome(
    pen_only: bool,
    ident: &DeviceIdentity,
    card: Option<u32>,
) -> Option<String> {
    let mine: Vec<String> = crate::vdisplay::evdi_connectors()
        .into_iter()
        .filter(|c| card.is_none_or(|want| c.card == want))
        .map(|c| c.name)
        .collect();
    crate::gnome::map_devices(
        UINPUT_VENDOR,
        ident.product_touch,
        ident.product_pen,
        &mine,
        pen_only,
    )
    .await
}

/// Real X11 sessions other than Plasma: `xinput map-to-output`; see `x11.rs`.
async fn map_devices_on_x11(
    pen_only: bool,
    ident: &DeviceIdentity,
    card: Option<u32>,
) -> Option<String> {
    let connectors = crate::vdisplay::evdi_connectors();
    let output = if pen_only {
        let all: Vec<String> = connectors.into_iter().map(|c| c.name).collect();
        crate::x11::primary_output(&all).await
    } else {
        let mine: Vec<String> = connectors
            .into_iter()
            .filter(|c| card.is_none_or(|want| c.card == want))
            .map(|c| c.name)
            .collect();
        crate::x11::wait_active(&mine, std::time::Duration::from_secs(10)).await
    };
    let Some(output) = output else {
        warn!("X11 has no output to map onto — touch and pen will address the whole desktop");
        return None;
    };
    if std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_uppercase().contains("CINNAMON")
        && !crate::gnome::map_cinnamon_devices(UINPUT_VENDOR, ident.product_touch, ident.product_pen,
            (!pen_only).then_some(output.as_str())).await {
        warn!("Cinnamon did not accept its native input mapping; using XInput mapping");
    }
    let mut names = vec![ident.touch.as_str(), ident.pen.as_str()];
    if ident.device_count > 2 {
        names.push(ident.pointer.as_str());
    }
    for attempt in 0..20 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        if crate::x11::map_devices(&names, &output).await >= names.len() {
            return Some(output);
        }
    }
    warn!("xinput did not list and accept every input device within 5s — mapping incomplete");
    Some(output)
}

/// Map, then tell the pointer device where that output sits on the desktop.
async fn map_and_note_area(
    pen_only: bool,
    ident: &DeviceIdentity,
    card: Option<u32>,
    devices: &Arc<std::sync::Mutex<InjectDevices>>,
) -> Option<String> {
    let hypr = crate::hyprland::active();
    let (output, area) = if hypr {
        match map_devices_on_hyprland(pen_only, ident, card).await {
            Some((o, a)) => (Some(o), a),
            None => (None, None),
        }
    } else {
        let output = map_devices_to_output(pen_only, ident, card).await;
        let area = match output.as_deref() {
            // Mapped to the output itself (xinput) or left to the desktop
            // (GNOME): the pen's own coordinates are already the right ones.
            Some(_) if crate::gnome::active() || crate::x11::active() => None,
            Some(o) => output_area_on_desktop(o).await,
            None => None,
        };
        (output, area)
    };
    if let Ok(mut guard) = devices.lock() {
        guard.pointer_area = match area {
            Some((x, y, w, h)) => PointerArea::Region(x, y, w, h),
            None if hypr => PointerArea::Suppressed,
            None => PointerArea::Direct,
        };
    }
    if let Some((x, y, w, h)) = area {
        info!(
            "Pointer area on the desktop: {:.0}%,{:.0}% + {:.0}%x{:.0}%",
            x * 100.0, y * 100.0, w * 100.0, h * 100.0
        );
    }
    output
}

/// Where `output` sits on the desktop, as fractions of the whole desktop:
/// (x, y, width, height). `None` when the layout cannot be read.
///
/// Used only for the plain pointer device — see `InjectDevices::pointer_area`.
async fn output_area_on_desktop(output: &str) -> Option<(f64, f64, f64, f64)> {
    let outputs = kscreen_outputs().await?;
    let logical = |o: &serde_json::Value| -> Option<(f64, f64, f64, f64)> {
        let scale = o.get("scale").and_then(|v| v.as_f64()).unwrap_or(1.0).max(0.01);
        let id = o.get("currentModeId")?.as_str()?;
        let mode = o.get("modes")?.as_array()?.iter().find(|m| m.get("id").and_then(|v| v.as_str()) == Some(id))?;
        let w = mode.pointer("/size/width")?.as_f64()? / scale;
        let h = mode.pointer("/size/height")?.as_f64()? / scale;
        let x = o.pointer("/pos/x")?.as_f64()?;
        let y = o.pointer("/pos/y")?.as_f64()?;
        Some((x, y, w, h))
    };
    let mut mine = None;
    let (mut max_x, mut max_y) = (0.0f64, 0.0f64);
    for o in &outputs {
        if !o.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false) {
            continue;
        }
        let Some((x, y, w, h)) = logical(o) else { continue };
        max_x = max_x.max(x + w);
        max_y = max_y.max(y + h);
        if o.get("name").and_then(|v| v.as_str()) == Some(output) {
            mine = Some((x, y, w, h));
        }
    }
    let (x, y, w, h) = mine?;
    (max_x > 0.0 && max_y > 0.0).then(|| (x / max_x, y / max_y, w / max_x, h / max_y))
}

/// The outputs KWin currently knows, as reported by `kscreen-doctor -j`.
/// `None` when the tool is not there at all (not a KDE session).
async fn kscreen_outputs() -> Option<Vec<serde_json::Value>> {
    let out = tokio::process::Command::new("kscreen-doctor")
        .arg("-j")
        .output()
        .await
        .ok()?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    Some(v.get("outputs")?.as_array()?.clone())
}

/// The output the devices should address in this mode, returned only once
/// KWin lists it as enabled.
///
/// Mapping is not something that can be done ahead of time: set `outputName`
/// while the virtual display is still being brought back and KWin keeps the
/// previous mapping, so after leaving graphics-tablet mode the pen and touch
/// would go on driving the laptop screen (issue #6). Leaving display mode has
/// the opposite problem — the physical screen is always there, but the EVDI
/// output is going away at that moment. So this polls the output list up to
/// `timeout` and only then falls back to the best name it knows, so a mapping
/// is at least attempted on a desktop where kscreen-doctor cannot answer.
async fn target_output(
    pen_only: bool,
    card: Option<u32>,
    timeout: std::time::Duration,
) -> Option<String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if pen_only {
            if let Some(name) = primary_non_evdi_output().await {
                return Some(name);
            }
            // No kscreen-doctor means no KDE session: nothing to wait for.
            kscreen_outputs().await?;
        } else {
            let connectors = crate::vdisplay::evdi_connectors();
            // This tablet's own card first; "any connected EVDI output" only
            // as a fallback while the card is not known yet.
            let fallback = connectors
                .iter()
                .find(|c| card.is_some_and(|want| c.card == want))
                .or_else(|| connectors.iter().find(|c| c.connected))
                .or_else(|| connectors.first())
                .map(|c| c.name.clone());
            let Some(outputs) = kscreen_outputs().await else {
                return fallback;
            };
            let mine: Vec<&str> = connectors
                .iter()
                .filter(|c| card.is_none_or(|want| c.card == want))
                .map(|c| c.name.as_str())
                .collect();
            let enabled = outputs.iter().find(|o| {
                let name = o.get("name").and_then(|v| v.as_str()).unwrap_or("");
                mine.contains(&name)
                    && o.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false)
            });
            if let Some(o) = enabled {
                return o.get("name").and_then(|v| v.as_str()).map(str::to_string);
            }
            if tokio::time::Instant::now() >= deadline {
                if fallback.is_some() {
                    warn!(
                        "EVDI output not enabled within {:?} — mapping onto {:?} anyway",
                        timeout, fallback
                    );
                }
                return fallback;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

pub struct InputServer {
    config: InputConfig,
    running: Arc<AtomicBool>,
    settings_tx: Option<watch::Sender<EncoderSettings>>,
    /// Which mode the daemon is in, and how the tablet changes it. Owned as a
    /// channel rather than a field because the mode is switchable at runtime
    /// and several parts of the daemon have to follow it.
    mode_tx: watch::Sender<bool>,
    latency: crate::latency::LatencyTracker,
    /// Woken when a client fails to authenticate, so the daemon can push the
    /// token to the app again over adb (a manually launched app never got
    /// one).
    relaunch: Arc<tokio::sync::Notify>,
    /// The EVDI card this tablet's helper opened, once known. The devices are
    /// mapped onto that card's connector, not onto "the first EVDI output" -
    /// with two tablets that would put both pens on one screen.
    card_rx: watch::Receiver<Option<u32>>,
}

impl InputServer {
    pub fn new(
        config: InputConfig,
        settings_tx: Option<watch::Sender<EncoderSettings>>,
        mode_tx: watch::Sender<bool>,
        latency: crate::latency::LatencyTracker,
        relaunch: Arc<tokio::sync::Notify>,
        card_rx: watch::Receiver<Option<u32>>,
    ) -> Self {
        Self {
            config,
            running: Arc::new(AtomicBool::new(false)),
            settings_tx,
            mode_tx,
            latency,
            relaunch,
            card_rx,
        }
    }

    pub async fn run(&self) -> Result<()> {
        self.running.store(true, Ordering::SeqCst);
        // Loopback only — see the note in stream.rs. This socket injects real
        // mouse/pen/touch events into the desktop through uinput, so exposing
        // it on the network hands over control of the machine.
        let addr = format!("127.0.0.1:{}", self.config.port);

        let listener = TcpListener::bind(&addr)
            .await
            .context(format!("Failed to bind input server to {}", addr))?;

        info!("Input server on ws://{}", addr);

        // Created once for the lifetime of the daemon, not per connection.
        // Recreating them on every reconnect gave the devices a fresh identity
        // each time, so KDE reran input configuration and the output mapping
        // below had nothing stable to attach to.
        //
        // Device creation sleeps to let udev settle, so it runs off the async
        // runtime rather than blocking a worker thread.
        let mut ident = DeviceIdentity::for_instance(self.config.instance);
        if !self.config.pointer_handoff {
            ident.device_count = 2;
        }
        let ident_bg = ident.clone();
        let pointer_handoff = self.config.pointer_handoff;
        let devices = tokio::task::spawn_blocking(move || {
            let touch = match UInputDevice::new_touch(&ident_bg.touch, ident_bg.product_touch) {
                Ok(dev) => Some(dev),
                Err(e) => {
                    warn!("No touch device: {}. Touch will be logged only.", e);
                    None
                }
            };
            let pen = match UInputDevice::new_pen(&ident_bg.pen, ident_bg.product_pen) {
                Ok(dev) => Some(dev),
                Err(e) => {
                    warn!("No pen device: {}. Pen will be logged only.", e);
                    None
                }
            };
            let pointer = if !pointer_handoff {
                info!("pointer_handoff is off — the pen will not move the desktop cursor");
                None
            } else {
                match UInputDevice::new_pointer(&ident_bg.pointer, ident_bg.product_pointer) {
                    Ok(dev) => Some(dev),
                    Err(e) => {
                        warn!("No pointer device: {}. The cursor will vanish when the pen lifts.", e);
                        None
                    }
                }
            };
            InjectDevices {
                touch,
                pen,
                pointer,
                mouse: None,
                mouse_name: ident_bg.touchpad.clone(),
                mouse_product: ident_bg.product_touchpad,
                mouse_buttons: 0,
                scroll_rest: (0, 0),
                rel_rest: (0.0, 0.0),
                last_pen_pos: None,
                active_slots: 0,
                pen_state: PenState::Out,
                active_pen_tool: None,
                eraser_pressure: EraserPressureMode::new(),
                pen_button: false,
                pointer_area: if crate::hyprland::active() {
                    PointerArea::Suppressed
                } else {
                    PointerArea::Direct
                },
            }
        })
        .await
        .unwrap_or(InjectDevices {
            touch: None,
            pen: None,
            pointer: None,
            mouse: None,
            mouse_name: TOUCHPAD_DEVICE_NAME.into(),
            mouse_product: PRODUCT_TOUCHPAD,
            mouse_buttons: 0,
            scroll_rest: (0, 0),
            rel_rest: (0.0, 0.0),
            last_pen_pos: None,
            active_slots: 0,
            pen_state: PenState::Out,
            active_pen_tool: None,
            eraser_pressure: EraserPressureMode::new(),
            pen_button: false,
            pointer_area: if crate::hyprland::active() {
                PointerArea::Suppressed
            } else {
                PointerArea::Direct
            },
        });
        let uinput = Arc::new(std::sync::Mutex::new(devices));

        // Follow the mode for as long as the daemon runs. A switch has to move
        // the pen and touch devices onto the other output, and drop anything
        // held at the moment of the switch — a finger or pen tip that was down
        // would otherwise stay down on a screen that is no longer listening.
        {
            let mut mode_rx = self.mode_tx.subscribe();
            let mut card_rx = self.card_rx.clone();
            let devices = uinput.clone();
            let ident_map = ident.clone();
            let initial = *mode_rx.borrow_and_update();
            let card0 = *card_rx.borrow_and_update();
            let hypr_active = crate::hyprland::active();
            let mut hypr_changes = crate::hyprland::output_changes();
            let mut output_changes = crate::x11::output_changes();
            let mut device_changes = crate::x11::device_changes();
            // Every mapping runs as a cancellable background job so a mode
            // switch, helper reconnect, or Hyprland monitor/reload event
            // cancels any stale wait and re-applies cleanly.
            tokio::spawn(async move {
                let mut last_output: Option<String> = None;
                let spawn_map = |pen_only: bool, card: Option<u32>| {
                    if !pen_only && card.is_none() {
                        return None;
                    }
                    let ident = ident_map.clone();
                    let devices = devices.clone();
                    Some(tokio::spawn(async move {
                        map_and_note_area(pen_only, &ident, card, &devices).await
                    }))
                };

                let mut active_job = spawn_map(initial, card0);

                loop {
                    let (reset_cursor, release_only) = tokio::select! {
                        res = async {
                            match active_job.as_mut() {
                                Some(h) => h.await,
                                None => std::future::pending().await,
                            }
                        } => {
                            active_job = None;
                            if let Ok(output) = res { last_output = output; }
                            continue;
                        }
                        r = mode_rx.changed() => {
                            if r.is_err() { break; }
                            (true, false)
                        }
                        r = card_rx.changed() => {
                            if r.is_err() { break; }
                            (!*mode_rx.borrow(), false)
                        }
                        r = async {
                            match hypr_changes.as_mut() {
                                Some(rx) => rx.changed().await,
                                None => std::future::pending().await,
                            }
                        } => {
                            if r.is_err() { hypr_changes = None; continue; }
                            (false, false)
                        }
                        r = async {
                            match output_changes.as_mut() {
                                Some(rx) => rx.changed().await,
                                None => std::future::pending().await,
                            }
                        } => {
                            if r.is_err() { output_changes = None; continue; }
                            (false, true)
                        }
                        r = async {
                            match device_changes.as_mut() {
                                Some(rx) => rx.changed().await,
                                None => std::future::pending().await,
                            }
                        } => {
                            if r.is_err() { device_changes = None; continue; }
                            if let Some(ref output) = last_output {
                                let mut names = vec![ident_map.touch.as_str(), ident_map.pen.as_str()];
                                if ident_map.device_count > 2 {
                                    names.push(ident_map.pointer.as_str());
                                }
                                for attempt in 0..4 {
                                    if attempt > 0 {
                                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                                    }
                                    if crate::x11::map_devices(&names, output).await >= names.len() {
                                        break;
                                    }
                                }
                            }
                            continue;
                        }
                    };

                    let pen_only = *mode_rx.borrow();
                    let card = *card_rx.borrow();
                    if let Some(h) = active_job.take() {
                        h.abort();
                    }
                    if let Ok(mut guard) = devices.lock() {
                        if reset_cursor {
                            guard.reset_for_mode_switch(hypr_active);
                        } else if release_only {
                            guard.release_all();
                        }
                    }
                    if !pen_only && card.is_none() {
                        last_output = None;
                        continue;
                    }
                    info!(
                        "Mode is now {} — remapping input devices{}",
                        if pen_only { "pen-only" } else { "second screen" },
                        card.map(|c| format!(" (card{})", c)).unwrap_or_default()
                    );
                    active_job = spawn_map(pen_only, card);
                }
                if let Some(h) = active_job {
                    h.abort();
                }
            });
        }

        let config = self.config.clone();
        let running = self.running.clone();

        loop {
            let accept = tokio::select! {
                res = listener.accept() => res,
                _ = async {
                    while running.load(Ordering::SeqCst) {
                        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
                    }
                } => break,
            };

            let (socket, peer) = match accept {
                Ok(s) => s,
                Err(e) => {
                    error!("Input accept failed: {}", e);
                    continue;
                }
            };

            info!("Input client: {}", peer);
            let cfg = config.clone();
            let settings = self.settings_tx.clone();
            let mode_tx = self.mode_tx.clone();
            let latency = self.latency.clone();
            let devices = uinput.clone();
            let relaunch = self.relaunch.clone();
            tokio::spawn(async move {
                if let Err(e) =
                    handle_connection(socket, cfg, settings, mode_tx, latency, devices, relaunch)
                        .await
                {
                    warn!("Input handler {}: {}", peer, e);
                }
            });
        }

        Ok(())
    }

    /// Counterpart to `run`; shutdown currently goes through task
    /// cancellation instead, but leaving this makes the lifecycle explicit.
    #[allow(dead_code)]
    pub fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
    }
}

async fn handle_connection(
    raw_stream: tokio::net::TcpStream,
    config: InputConfig,
    settings_tx: Option<watch::Sender<EncoderSettings>>,
    mode_tx: watch::Sender<bool>,
    latency: crate::latency::LatencyTracker,
    uinput: Arc<std::sync::Mutex<InjectDevices>>,
    relaunch: Arc<tokio::sync::Notify>,
) -> Result<()> {
    // Input events are a few hundred bytes. The library default of 64 MiB
    // per message is a memory bill nobody on this socket should be able to
    // run up.
    let ws_cfg = WebSocketConfig {
        max_message_size: Some(64 * 1024),
        max_frame_size: Some(64 * 1024),
        ..Default::default()
    };
    let ws_stream = accept_async_with_config(raw_stream, Some(ws_cfg))
        .await
        .context("WebSocket handshake failed")?;

    let (mut ws_sender, mut ws_receiver) = ws_stream.split();
    let mut mode_rx = mode_tx.subscribe();
    // The stream settings as they are now, and a way to hear when they change.
    let mut settings_rx = settings_tx.as_ref().map(|t| t.subscribe());
    let current_settings = |tx: &Option<watch::Sender<EncoderSettings>>| {
        tx.as_ref().map(|t| {
            let s = t.borrow();
            (s.fps, s.bitrate)
        })
    };
    let mut last_sent = current_settings(&settings_tx);

    // Authenticate before anything else happens: no greeting, no events.
    if let Some(expected) = config.token.as_deref() {
        let first = tokio::time::timeout(std::time::Duration::from_secs(3), ws_receiver.next()).await;
        let ok = match first {
            Ok(Some(Ok(Message::Text(text)))) => matches!(
                serde_json::from_str::<InputEvent>(&text),
                Ok(InputEvent::Auth { token }) if crate::runtime::token_matches(expected, &token)
            ),
            _ => false,
        };
        if !ok {
            // The app reconnects every two seconds; after a handful of these
            // the log has made its point.
            static DROPS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = DROPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n < 5 {
                warn!("Input client did not authenticate — dropped. Re-sending the token to the app.");
            } else if n == 5 {
                warn!("Further unauthenticated clients will be dropped quietly.");
            }
            // Most likely the app was started by hand and never received a
            // token. Launching it again over adb delivers one.
            relaunch.notify_one();
            let _ = ws_sender.send(Message::Close(None)).await;
            return Ok(());
        }
    }

    let resp = InputResponse {
        status: "connected".to_string(),
        width: config.virtual_width,
        height: config.virtual_height,
        codec: config.codec.clone(),
        pen_only: *mode_rx.borrow_and_update(),
        fps: last_sent.map(|(f, _)| f),
        bitrate_kbps: last_sent.map(|(_, b)| b),
    };

    ws_sender
        .send(Message::Text(serde_json::to_string(&resp)?))
        .await?;

    loop {
        let deadline = uinput.lock().ok().and_then(|d| d.pen_state.deadline(false));
        let msg = tokio::select! {
            _ = async {
                match deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {
                if let Ok(mut guard) = uinput.lock() {
                    guard.expire_pen(Instant::now(), false);
                }
                continue;
            }
            incoming = ws_receiver.next() => match incoming {
                Some(m) => m,
                None => break,
            },
            // The mode changed — here, from the GUI, or from the command line.
            // Whoever changed it, the tablet has to hear about it: it decides
            // from this whether to expect a video stream at all.
            changed = mode_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                if let Ok(mut guard) = uinput.lock() {
                    guard.release_all();
                }
                let pen_only = *mode_rx.borrow();
                let now = current_settings(&settings_tx);
                let resp = InputResponse {
                    status: "mode".to_string(),
                    width: config.virtual_width,
                    height: config.virtual_height,
                    codec: config.codec.clone(),
                    pen_only,
                    fps: now.map(|(f, _)| f),
                    bitrate_kbps: now.map(|(_, b)| b),
                };
                last_sent = now;
                if ws_sender
                    .send(Message::Text(serde_json::to_string(&resp)?))
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
            // The stream settings changed — from the GUI, the config file or
            // this very tablet. Tell it the numbers only when fps or bitrate
            // really differ from what it was last told: the settings also
            // change for reasons the tablet does not care about.
            changed = async {
                match settings_rx.as_mut() {
                    Some(rx) => rx.changed().await.is_ok(),
                    None => std::future::pending::<bool>().await,
                }
            } => {
                if !changed {
                    settings_rx = None;
                    continue;
                }
                let now = current_settings(&settings_tx);
                if now == last_sent {
                    continue;
                }
                last_sent = now;
                let resp = InputResponse {
                    status: "settings".to_string(),
                    width: config.virtual_width,
                    height: config.virtual_height,
                    codec: config.codec.clone(),
                    pen_only: *mode_rx.borrow(),
                    fps: now.map(|(f, _)| f),
                    bitrate_kbps: now.map(|(_, b)| b),
                };
                if ws_sender
                    .send(Message::Text(serde_json::to_string(&resp)?))
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
        };

        match msg {
            Ok(Message::Text(text)) => match serde_json::from_str::<InputEvent>(&text) {
                Ok(event) => {
                    handle_event(event, &uinput, &settings_tx, &mode_tx, &latency);
                }
                Err(e) => {
                    warn!("Invalid input: {} - {}", e, text);
                }
            },
            Ok(Message::Close(_)) | Err(_) => break,
            Ok(Message::Ping(data)) => {
                let _ = ws_sender.send(Message::Pong(data)).await;
            }
            _ => {}
        }
    }

    // Release any stuck MT slots or pen proximity. The devices themselves now
    // outlive the connection, so without this the next client inherits a
    // phantom finger or a pen stuck in proximity — which shows up as
    // unstoppable scrolling.
    if let Ok(mut guard) = uinput.lock() {
        guard.release_all();
        guard.eraser_pressure = EraserPressureMode::new();
    }

    Ok(())
}

/// Counts of pen actions received, logged periodically. Hover in particular is
/// easy to lose somewhere between the tablet's view hierarchy and here, and
/// without a count there is no way to tell "not sent" from "sent but ignored".
static PEN_ACTIONS: std::sync::Mutex<[u32; 8]> = std::sync::Mutex::new([0; 8]);
static PEN_LOG_AT: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

fn note_pen_action(action: u8) {
    if let Ok(mut c) = PEN_ACTIONS.lock() {
        c[(action as usize).min(7)] += 1;
    }
    let Ok(mut last) = PEN_LOG_AT.lock() else { return };
    let now = std::time::Instant::now();
    match *last {
        Some(t) if t.elapsed().as_secs() < 3 => return,
        _ => *last = Some(now),
    }
    if let Ok(mut c) = PEN_ACTIONS.lock() {
        if c.iter().any(|&n| n > 0) {
            info!(
                "Pen events: down={} up={} move={} hover={} hover_exit={} btn_down={} btn_up={}",
                c[0], c[1], c[2], c[3], c[4], c[5], c[6]
            );
            *c = [0; 8];
        }
    }
}

fn handle_event(
    event: InputEvent,
    uinput: &Arc<std::sync::Mutex<InjectDevices>>,
    settings_tx: &Option<watch::Sender<EncoderSettings>>,
    mode_tx: &watch::Sender<bool>,
    latency: &crate::latency::LatencyTracker,
) {
    match event {
        InputEvent::Touch {
            x,
            y,
            pressure,
            action,
            slot,
        } => {
            let abs_x = norm_to_abs(x);
            let abs_y = norm_to_abs(y);
            let abs_pressure = (pressure * 4096.0) as i32;

            if let Ok(mut guard) = uinput.lock() {
                let bit = 1u16 << (slot.min(15) as u16);
                if action == 0 {
                    guard.expire_pen(Instant::now(), true);
                } else if action == 1
                    && (guard.active_slots & bit) == 0
                    && guard.pen_state == PenState::Contact
                {
                    // Older tablet apps emit a touch UP for an inactive slot on
                    // stylus ACTION_CANCEL instead of a pen UP. Lift the stuck
                    // pen tip so the compositor does not keep a tablet grab.
                    guard.release_pen_tip();
                }
                let ok = if let Some(ref mut dev) = guard.touch {
                    match dev.inject_touch(abs_x, abs_y, abs_pressure, action, slot) {
                        Ok(_) => true,
                        Err(e) => { warn!("Failed to inject touch: {}", e); false }
                    }
                } else {
                    match action {
                        0 => info!("Touch DOWN at ({}, {})", abs_x, abs_y),
                        1 => info!("Touch UP   at ({}, {})", abs_x, abs_y),
                        _ => {}
                    }
                    false
                };
                if ok {
                    match action {
                        0 => guard.active_slots |= bit,
                        1 => guard.active_slots &= !bit,
                        _ => {}
                    }
                }
            }
        }
        InputEvent::Pen {
            x,
            y,
            pressure,
            tilt_x,
            tilt_y,
            eraser,
            action,
        } => {
            let abs_x = norm_to_abs(x);
            let abs_y = norm_to_abs(y);
            note_pen_action(action);
            let abs_pressure = if pressure.is_finite() {
                (pressure.clamp(0.0, 1.0) * PEN_PRESSURE_MAX as f64).round() as i32
            } else {
                0
            };
            // Already degrees, as the tablet computes them. This used to
            // multiply by 180/π on the assumption they were radians, which
            // squashed a pen laid flat at 90° down to 57°.
            let tilt_x_deg = (tilt_x.round() as i32).clamp(-90, 90);
            let tilt_y_deg = (tilt_y.round() as i32).clamp(-90, 90);

            if let Ok(mut guard) = uinput.lock() {
                if action == 4 {
                    if guard.pen_state == PenState::Contact {
                        // Hover-exit while in contact means the tip-up was
                        // missed (e.g. Android ACTION_CANCEL). Lift BTN_TOUCH
                        // immediately instead of holding it through the exit
                        // grace window.
                        guard.release_pen_tip();
                    }
                    if matches!(guard.pen_state, PenState::Hover(_)) {
                        guard.pen_state = PenState::Exiting(Instant::now());
                    }
                    return;
                }
                let tool = if eraser { BTN_TOOL_RUBBER } else { BTN_TOOL_PEN };
                if action == 1 {
                    // An orphan UP when already out of proximity must not
                    // fabricate Hover or an active tool that was never
                    // asserted in the kernel.
                    if guard.pen_state == PenState::Out && guard.active_pen_tool.is_none() {
                        return;
                    }
                    let tool_changed = guard.active_pen_tool.is_some_and(|prev| prev != tool);
                    let ok = if let Some(ref mut dev) = guard.pen {
                        match dev.inject_pen(abs_x, abs_y, 0, tilt_x_deg, tilt_y_deg, 1, eraser) {
                            Ok(_) => true,
                            Err(e) => { warn!("Failed to inject pen: {}", e); false }
                        }
                    } else {
                        info!("Pen UP   at ({}, {})", abs_x, abs_y);
                        false
                    };
                    if ok {
                        guard.last_pen_pos = Some((abs_x, abs_y));
                        guard.pen_state = PenState::Hover(Instant::now());
                        if tool_changed {
                            // Tool flipped during lift: leave proximity with
                            // the previous tool in its own frame so the kernel
                            // never stays latched on the old tool.
                            guard.release_pen();
                        }
                    }
                    return;
                }
                if matches!(action, 0 | 2 | 3)
                    && guard.active_pen_tool.is_some_and(|prev| prev != tool)
                {
                    // Leave proximity with the old tool (lifting BTN_TOUCH
                    // first if in contact) in its own SYN frame so libinput
                    // never sees BTN_TOOL_PEN and BTN_TOOL_RUBBER active at
                    // the same time.
                    guard.release_pen();
                } else if action == 0 && guard.pen_state == PenState::Contact {
                    // A fresh DOWN while still in Contact means the previous
                    // UP was dropped; lift BTN_TOUCH in its own frame first.
                    guard.release_pen_tip();
                }
                let effective_pressure = if eraser && matches!(action, 0 | 2) {
                    guard.eraser_pressure.normalize(abs_pressure)
                } else {
                    abs_pressure
                };
                let inject_action = if action == 2
                    && (guard.active_pen_tool != Some(tool) || guard.pen_state != PenState::Contact)
                {
                    0
                } else {
                    action
                };
                let ok = if let Some(ref mut dev) = guard.pen {
                    match dev.inject_pen(
                        abs_x,
                        abs_y,
                        effective_pressure,
                        tilt_x_deg,
                        tilt_y_deg,
                        inject_action,
                        eraser,
                    ) {
                        Ok(_) => true,
                        Err(e) => { warn!("Failed to inject pen: {}", e); false }
                    }
                } else {
                    match action {
                        0 => info!("Pen DOWN at ({}, {}), eraser={}, tilt=({:.1},{:.1})", abs_x, abs_y, eraser, tilt_x, tilt_y),
                        1 => info!("Pen UP   at ({}, {})", abs_x, abs_y),
                        _ => {}
                    }
                    false
                };
                if ok {
                    // Lift included: its position is the last the pen was seen at.
                    if matches!(action, 0 | 2 | 3) {
                        guard.last_pen_pos = Some((abs_x, abs_y));
                        guard.active_pen_tool = Some(tool);
                    }
                    match action {
                        0 | 2 => guard.pen_state = PenState::Contact,
                        3 => guard.pen_state = PenState::Hover(Instant::now()),
                        5 | 6 => {
                            guard.pen_button = action == 5;
                            if matches!(guard.pen_state, PenState::Hover(_)) {
                                guard.pen_state = PenState::Hover(Instant::now());
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        InputEvent::Resolution {
            width,
            height,
            width_mm,
            height_mm,
        } => {
            info!(
                "Tablet reports native resolution: {}x{} ({}x{} mm)",
                width, height, width_mm, height_mm
            );
            let Some(tx) = settings_tx else { return };
            if !crate::config::FileConfig::load().auto_resolution {
                info!("auto_resolution is off — keeping configured resolution");
                return;
            }
            if !(640..=8192).contains(&width) || !(480..=8192).contains(&height) {
                warn!("Ignoring implausible resolution {}x{}", width, height);
                return;
            }
            let mut new = tx.borrow().clone();
            // Reject nonsense physical sizes rather than baking them into an
            // EDID: a bad DPI makes the desktop come up at a absurd scale.
            let (mm_w, mm_h) = if (50..=1000).contains(&width_mm) && (50..=1000).contains(&height_mm)
            {
                (width_mm, height_mm)
            } else {
                (crate::edid::DEFAULT_WIDTH_MM, crate::edid::DEFAULT_HEIGHT_MM)
            };
            if new.width != width
                || new.height != height
                || new.width_mm != mm_w
                || new.height_mm != mm_h
            {
                new.width = width;
                new.height = height;
                new.width_mm = mm_w;
                new.height_mm = mm_h;
                info!(
                    "Auto-resolution: switching virtual display to {}x{} ({}x{} mm)",
                    width, height, mm_w, mm_h
                );
                let _ = tx.send(new);
            }
        }
        InputEvent::MarkPause { id } => latency.mark_pause(id),
        InputEvent::Rendered { seq, decode_us } => {
            latency.on_rendered(seq, decode_us);
        }
        InputEvent::Config {
            bitrate,
            fps,
            encoder,
        } => {
            let Some(tx) = settings_tx else {
                warn!("Received config from tablet but live settings are disabled");
                return;
            };
            let mut new = tx.borrow().clone();
            if let Some(b) = bitrate {
                // Clamped to the same ceiling the config file uses: an
                // unclamped value here would be persisted and poison every
                // later run, which is exactly how installs ended up pinned at
                // 200 Mbps with seconds of queueing delay.
                new.bitrate = b.clamp(
                    crate::config::MIN_BITRATE_KBPS,
                    crate::config::MAX_BITRATE_KBPS,
                );
                if new.bitrate != b {
                    warn!("Tablet asked for {} kbps — clamped to {}", b, new.bitrate);
                }
            }
            if let Some(f) = fps {
                new.fps = f.clamp(crate::config::MIN_FPS, crate::config::MAX_FPS);
            }
            if let Some(e) = encoder {
                new.encoder = e;
            }
            if *tx.borrow() != new {
                info!(
                    "Tablet pushed settings: encoder={} {}kbps @{}fps",
                    new.encoder, new.bitrate, new.fps
                );
                let _ = tx.send(new);
            }
        }

        // Already consumed by handle_connection; a second one is harmless.
        InputEvent::Auth { .. } => {}

        InputEvent::Rel { dx, dy } => {
            if let Ok(mut guard) = uinput.lock() {
                // Keep the fraction: slow movements are often well under one
                // pixel per sample and would otherwise never move at all.
                let fx = guard.rel_rest.0 + dx;
                let fy = guard.rel_rest.1 + dy;
                let (ix, iy) = (fx.trunc(), fy.trunc());
                guard.rel_rest = (fx - ix, fy - iy);
                if let Some(dev) = guard.mouse() {
                    if let Err(e) = dev.move_by(ix as i32, iy as i32) {
                        warn!("Failed to move the touchpad pointer: {}", e);
                    }
                }
            }
        }
        InputEvent::Button { button, down } => {
            if let Ok(mut guard) = uinput.lock() {
                let bit = match button { 1 => 2u8, 2 => 4, _ => 1 };
                if let Some(dev) = guard.mouse() {
                    if dev.press(button, down).is_ok() {
                        if down { guard.mouse_buttons |= bit } else { guard.mouse_buttons &= !bit }
                    }
                }
            }
        }
        InputEvent::Scroll { dx, dy } => {
            if let Ok(mut guard) = uinput.lock() {
                let ux = (dx * SCROLL_UNITS_PER_PX) as i32;
                let uy = (dy * SCROLL_UNITS_PER_PX) as i32;
                let mut rest = guard.scroll_rest;
                if let Some(dev) = guard.mouse() {
                    if let Err(e) = dev.scroll_by(ux, uy, &mut rest) {
                        warn!("Failed to scroll: {}", e);
                    }
                }
                guard.scroll_rest = rest;
            }
        }

        InputEvent::Mode { pen_only } => {
            // Only publish a real change. A watch send always wakes every
            // follower, so re-sending the current mode would tear the virtual
            // display down and back up for nothing.
            if *mode_tx.borrow() == pen_only {
                return;
            }
            if let Ok(mut guard) = uinput.lock() {
                guard.release_all();
            }
            info!(
                "Tablet switched to {}",
                if pen_only { "pen-only mode" } else { "second-screen mode" }
            );
            let _ = mode_tx.send(pen_only);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The event frames (split at SYN_REPORT) a device wrote into `path`.
    fn frames(path: &std::path::Path) -> Vec<Vec<(u16, u16, i32)>> {
        let bytes = std::fs::read(path).unwrap();
        let (mut all, mut frame) = (Vec::new(), Vec::new());
        for ev in bytes.chunks_exact(std::mem::size_of::<LinuxInputEvent>()) {
            let kind = u16::from_ne_bytes(ev[16..18].try_into().unwrap());
            let code = u16::from_ne_bytes(ev[18..20].try_into().unwrap());
            let value = i32::from_ne_bytes(ev[20..24].try_into().unwrap());
            if kind == EV_SYN {
                all.push(std::mem::take(&mut frame));
            } else {
                frame.push((kind, code, value));
            }
        }
        all
    }

    fn device_over_file(name: &str) -> (UInputDevice, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("uscreen-{}-{}", name, std::process::id()));
        let file = OpenOptions::new().create(true).truncate(true).write(true).open(&path).unwrap();
        (UInputDevice { file }, path)
    }

    fn devices_with_pen(pen: UInputDevice) -> Arc<std::sync::Mutex<InjectDevices>> {
        Arc::new(std::sync::Mutex::new(InjectDevices {
            touch: None,
            pen: Some(pen),
            pointer: None,
            mouse: None,
            mouse_name: TOUCHPAD_DEVICE_NAME.into(),
            mouse_product: PRODUCT_TOUCHPAD,
            mouse_buttons: 0,
            scroll_rest: (0, 0),
            rel_rest: (0.0, 0.0),
            last_pen_pos: None,
            pointer_area: PointerArea::Direct,
            active_slots: 0,
            pen_state: PenState::Out,
            active_pen_tool: None,
            eraser_pressure: EraserPressureMode::new(),
            pen_button: false,
        }))
    }

    #[test]
    fn pen_lift_sends_tip_up_and_keeps_proximity() {
        let (mut dev, path) = device_over_file("penlift");
        dev.inject_pen(100, 200, 900, 5, -5, 0, false).unwrap(); // down: 2 frames
        dev.inject_pen(150, 250, 900, 5, -5, 2, false).unwrap(); // move: 1 frame
        dev.inject_pen(111, 222, 0, 7, -7, 1, false).unwrap(); // up: 1 frame
        let f = frames(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(f.len(), 4, "down is two frames, move one, up one");
        let tip_up = &f[3];
        assert!(tip_up.contains(&(EV_ABS, ABS_X, 111)) && tip_up.contains(&(EV_ABS, ABS_Y, 222)));
        assert!(tip_up.contains(&(EV_ABS, ABS_TILT_X, 7)) && tip_up.contains(&(EV_ABS, ABS_TILT_Y, -7)));
        assert!(tip_up.contains(&(EV_KEY, BTN_TOUCH, 0)));
        assert!(tip_up.contains(&(EV_ABS, ABS_PRESSURE, 0)));
        assert!(
            !tip_up.contains(&(EV_KEY, BTN_TOOL_PEN, 0))
                && !tip_up.contains(&(EV_KEY, BTN_TOOL_RUBBER, 0)),
            "pen lift must keep the tool in proximity"
        );
    }

    #[test]
    fn the_greeting_carries_the_computers_stream_settings_when_it_has_them() {
        let with = InputResponse {
            status: "connected".into(),
            width: 2800,
            height: 1752,
            codec: "h264".into(),
            pen_only: false,
            fps: Some(90),
            bitrate_kbps: Some(30000),
        };
        let v: serde_json::Value = serde_json::from_str(&serde_json::to_string(&with).unwrap()).unwrap();
        assert_eq!(v["fps"], 90);
        assert_eq!(v["bitrate_kbps"], 30000);
        // An older tablet app, or a session without settings, sees no new keys.
        let without = InputResponse { fps: None, bitrate_kbps: None, ..with };
        let v: serde_json::Value = serde_json::from_str(&serde_json::to_string(&without).unwrap()).unwrap();
        assert!(v.get("fps").is_none() && v.get("bitrate_kbps").is_none());
    }

    #[test]
    fn a_touching_pen_never_reports_zero_pressure() {
        let (mut dev, path) = device_over_file("lightpress");
        dev.inject_pen(100, 200, 0, 0, 0, 0, false).unwrap(); // light tap down, pressure 0
        dev.inject_pen(101, 201, 0, 0, 0, 2, false).unwrap(); // contact move, pressure 0
        dev.inject_pen(102, 202, 9000, 0, 0, 2, false).unwrap(); // above the axis maximum
        dev.inject_pen(103, 203, 0, 0, 0, 3, false).unwrap(); // hover
        dev.inject_pen(103, 203, 0, 0, 0, 1, false).unwrap(); // lift
        let f = frames(&path);
        let _ = std::fs::remove_file(&path);
        let pressure = |frame: &Vec<(u16, u16, i32)>| {
            frame.iter().find(|e| e.0 == EV_ABS && e.1 == ABS_PRESSURE).map(|e| e.2)
        };
        assert_eq!(pressure(&f[1]), Some(1), "tip-down frame");
        assert_eq!(pressure(&f[2]), Some(1), "contact move");
        assert_eq!(pressure(&f[3]), Some(PEN_PRESSURE_MAX), "clamped to the axis range");
        assert_eq!(pressure(&f[4]), Some(0), "hover stays at zero");
        assert_eq!(pressure(&f[5]), Some(0), "the lift stays at zero");
    }

    #[test]
    fn touchpad_motion_and_clicks_become_mouse_events() {
        let (mut dev, path) = device_over_file("mouse");
        dev.move_by(5, -3).unwrap();
        dev.move_by(0, 0).unwrap(); // nothing to say, no frame
        dev.press(0, true).unwrap();
        dev.press(0, false).unwrap();
        dev.press(1, true).unwrap();
        let f = frames(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(f.len(), 4);
        assert_eq!(f[0], vec![(EV_REL, REL_X, 5), (EV_REL, REL_Y, -3)]);
        assert_eq!(f[1], vec![(EV_KEY, BTN_LEFT, 1)]);
        assert_eq!(f[2], vec![(EV_KEY, BTN_LEFT, 0)]);
        assert_eq!(f[3], vec![(EV_KEY, BTN_RIGHT, 1)]);
    }

    #[test]
    fn scroll_sends_hi_res_units_and_whole_notches_from_the_remainder() {
        let (mut dev, path) = device_over_file("scroll");
        let mut rest = (0, 0);
        dev.scroll_by(0, 90, &mut rest).unwrap(); // not a notch yet
        dev.scroll_by(0, 90, &mut rest).unwrap(); // 180 total: one notch, 60 left
        dev.scroll_by(-240, 0, &mut rest).unwrap(); // two notches left
        let f = frames(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(f[0], vec![(EV_REL, REL_WHEEL_HI_RES, 90)]);
        assert_eq!(f[1], vec![(EV_REL, REL_WHEEL_HI_RES, 90), (EV_REL, REL_WHEEL, 1)]);
        assert_eq!(f[2], vec![(EV_REL, REL_HWHEEL_HI_RES, -240), (EV_REL, REL_HWHEEL, -2)]);
        assert_eq!(rest, (0, 60));
    }

    #[test]
    fn pause_marker_and_legacy_render_acknowledgements_parse() {
        let parse = serde_json::from_str::<InputEvent>;
        assert!(matches!(parse(r#"{"type":"mark_pause","id":123}"#),
            Ok(InputEvent::MarkPause { id: 123 })));
        assert!(matches!(parse(r#"{"type":"rendered","seq":42,"decode_us":20000}"#),
            Ok(InputEvent::Rendered { seq: 42, decode_us: 20000 })));
        assert!(matches!(parse(r#"{"type":"rendered","seq":42}"#),
            Ok(InputEvent::Rendered { seq: 42, decode_us: 0 })));
    }

    #[test]
    fn touchpad_messages_parse() {
        let rel: InputEvent = serde_json::from_str(r#"{"type":"rel","dx":1.5,"dy":-2}"#).unwrap();
        assert!(matches!(rel, InputEvent::Rel { dx, dy } if dx == 1.5 && dy == -2.0));
        let b: InputEvent = serde_json::from_str(r#"{"type":"button","button":1,"down":true}"#).unwrap();
        assert!(matches!(b, InputEvent::Button { button: 1, down: true }));
        let sc: InputEvent = serde_json::from_str(r#"{"type":"scroll","dx":0,"dy":12}"#).unwrap();
        assert!(matches!(sc, InputEvent::Scroll { dy, .. } if dy == 12.0));
    }

    #[test]
    fn eraser_lift_keeps_proximity_until_hover_exit() {
        let (mut dev, path) = device_over_file("eraserlift");
        dev.inject_pen(10, 20, 500, 0, 0, 0, true).unwrap(); // down: 2 frames
        dev.inject_pen(10, 20, 0, 0, 0, 1, true).unwrap(); // up: 1 frame
        dev.inject_pen(0, 0, 0, 0, 0, 4, false).unwrap(); // hover exit: 1 frame
        let f = frames(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(f.len(), 4, "down is two frames, up one, hover exit one");
        assert!(f[0].contains(&(EV_KEY, BTN_TOOL_RUBBER, 1)));
        assert!(f[2].contains(&(EV_KEY, BTN_TOUCH, 0)));
        assert!(f[2].contains(&(EV_ABS, ABS_PRESSURE, 0)));
        assert!(
            !f[2].contains(&(EV_KEY, BTN_TOOL_RUBBER, 0))
                && !f[2].contains(&(EV_KEY, BTN_TOOL_PEN, 0)),
            "eraser lift must keep BTN_TOOL_RUBBER in proximity"
        );
        assert!(f[3].contains(&(EV_KEY, BTN_TOOL_RUBBER, 0)));
        assert!(f[3].contains(&(EV_KEY, BTN_TOOL_PEN, 0)));
    }

    fn send_pen(devices: &Arc<std::sync::Mutex<InjectDevices>>, action: u8) {
        let (mode_tx, _) = watch::channel(false);
        handle_event(
            InputEvent::Pen {
                x: 0.5, y: 0.5, pressure: 0.5, tilt_x: 0.0, tilt_y: 0.0, eraser: false, action,
            },
            devices, &None, &mode_tx, &crate::latency::LatencyTracker::new(),
        );
    }

    #[test]
    fn hover_exit_before_down_does_not_interrupt_a_tap() {
        let (dev, path) = device_over_file("penhoverdown");
        let devices = devices_with_pen(dev);
        send_pen(&devices, 3);
        send_pen(&devices, 4);
        let deadline = devices.lock().unwrap().pen_state.deadline(false).unwrap();
        send_pen(&devices, 0);
        // Neither the cancelled exit nor inactivity may end a long press.
        devices.lock().unwrap().expire_pen(deadline + PEN_HOVER_TIMEOUT, true);
        send_pen(&devices, 1);
        let f = frames(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(f.len(), 4);
        assert!(f[2].contains(&(EV_KEY, BTN_TOUCH, 1)));
        assert!(f[3].contains(&(EV_KEY, BTN_TOUCH, 0)));
        assert!(!f.iter().flatten().any(|e| *e == (EV_KEY, BTN_TOOL_PEN, 0)));
    }

    #[test]
    fn stale_hover_expires_even_without_exit() {
        let (dev, path) = device_over_file("penstale");
        let devices = devices_with_pen(dev);
        send_pen(&devices, 3);
        let mut d = devices.lock().unwrap();
        let PenState::Hover(at) = d.pen_state else { panic!("expected hover") };
        d.expire_pen(at + PEN_EXIT_GRACE, false);
        assert_eq!(frames(&path).len(), 1);
        d.expire_pen(at + PEN_HOVER_TIMEOUT, false);
        assert!(frames(&path)[1].contains(&(EV_KEY, BTN_TOOL_PEN, 0)));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn finger_down_releases_idle_hover_after_grace() {
        let (dev, path) = device_over_file("penfinger");
        let devices = devices_with_pen(dev);
        send_pen(&devices, 3);
        let (mode_tx, _) = watch::channel(false);
        devices.lock().unwrap().pen_state = PenState::Hover(Instant::now() - PEN_EXIT_GRACE);
        handle_event(
            InputEvent::Touch { x: 0.2, y: 0.3, pressure: 0.5, action: 0, slot: 0 },
            &devices, &None, &mode_tx, &crate::latency::LatencyTracker::new(),
        );
        assert!(frames(&path)[1].contains(&(EV_KEY, BTN_TOOL_PEN, 0)));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn pen_hover_exit_leaves_proximity() {
        let (dev, path) = device_over_file("penhoverexit");
        let uinput = devices_with_pen(dev);
        send_pen(&uinput, 0);
        send_pen(&uinput, 1);
        send_pen(&uinput, 4);
        let mut d = uinput.lock().unwrap();
        let PenState::Exiting(at) = d.pen_state else { panic!("expected pending exit") };
        d.expire_pen(at + PEN_EXIT_GRACE - Duration::from_millis(1), false);
        assert_eq!(frames(&path).len(), 3);
        d.expire_pen(at + PEN_EXIT_GRACE, false);
        assert!(d.pen_state == PenState::Out);

        let f = frames(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(f.len(), 4, "down is two frames, lift one, hover exit one");
        assert!(f[3].contains(&(EV_KEY, BTN_TOUCH, 0)));
        assert!(f[3].contains(&(EV_KEY, BTN_TOOL_PEN, 0)));
        assert!(f[3].contains(&(EV_KEY, BTN_TOOL_RUBBER, 0)));
        assert!(f[3].contains(&(EV_ABS, ABS_PRESSURE, 0)));
    }

    async fn pen_connection(
        uinput: &Arc<std::sync::Mutex<InjectDevices>>,
    ) -> (
        tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
        tokio::task::JoinHandle<()>,
    ) {
        let (mode_tx, _) = watch::channel(false);
        let latency = crate::latency::LatencyTracker::new();
        let relaunch = Arc::new(tokio::sync::Notify::new());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let uinput_srv = uinput.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_connection(
                stream,
                InputConfig::default(),
                None,
                mode_tx,
                latency,
                uinput_srv,
                relaunch,
            )
            .await
            .unwrap();
        });

        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{}", addr))
            .await
            .unwrap();
        let _ = ws.next().await; // greeting
        for action in [0, 1, 4] {
            let msg = serde_json::json!({
                "type": "pen", "x": 0.5, "y": 0.5, "pressure": 0.5,
                "tilt_x": 0, "tilt_y": 0, "action": action,
            });
            ws.send(Message::Text(msg.to_string())).await.unwrap();
        }
        (ws, server)
    }

    #[tokio::test]
    async fn pending_exit_fires_on_an_idle_connection() {
        let (dev, path) = device_over_file("penidle");
        let uinput = devices_with_pen(dev);
        let (mut ws, server) = pen_connection(&uinput).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while frames(&path).len() < 4 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await.unwrap();
        assert!(frames(&path)[3].contains(&(EV_KEY, BTN_TOOL_PEN, 0)));
        ws.close(None).await.unwrap();
        server.await.unwrap();
        assert_eq!(frames(&path).len(), 4);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn pen_leaves_proximity_on_disconnect() {
        let (dev, path) = device_over_file("pendisconnect");
        let uinput = devices_with_pen(dev);
        let (mut ws, server) = pen_connection(&uinput).await;
        ws.close(None).await.unwrap();
        server.await.unwrap();

        assert!(uinput.lock().unwrap().pen_state == PenState::Out, "disconnect clears proximity");
        let f = frames(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(f.len(), 4, "down is two frames, lift one, disconnect release one");
        assert!(
            !f[2].contains(&(EV_KEY, BTN_TOOL_PEN, 0))
                && !f[2].contains(&(EV_KEY, BTN_TOOL_RUBBER, 0)),
            "lift must not emit tool-out"
        );
        assert!(f[3].contains(&(EV_KEY, BTN_TOUCH, 0)));
        assert!(f[3].contains(&(EV_KEY, BTN_TOOL_PEN, 0)));
        assert!(f[3].contains(&(EV_KEY, BTN_TOOL_RUBBER, 0)));
        assert!(f[3].contains(&(EV_ABS, ABS_PRESSURE, 0)));
    }

    #[test]
    fn pen_leaves_proximity_on_mode_switch() {
        let (dev, path) = device_over_file("penmodeswitch");
        let uinput = devices_with_pen(dev);
        let (mode_tx, _mode_rx) = watch::channel(false);
        let latency = crate::latency::LatencyTracker::new();

        send_pen(&uinput, 0);
        send_pen(&uinput, 1);
        assert!(uinput.lock().unwrap().pen_state != PenState::Out);

        // Re-sending the current mode is a no-op and keeps proximity.
        handle_event(InputEvent::Mode { pen_only: false }, &uinput, &None, &mode_tx, &latency);
        assert!(uinput.lock().unwrap().pen_state != PenState::Out);

        // Switching to a different mode emits tool-out and clears proximity.
        send_pen(&uinput, 4);
        handle_event(InputEvent::Mode { pen_only: true }, &uinput, &None, &mode_tx, &latency);
        assert!(uinput.lock().unwrap().pen_state == PenState::Out);
        assert!(*mode_tx.borrow());

        let f = frames(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(f.len(), 4, "down is two frames, lift one, mode switch release one");
        assert!(
            !f[2].contains(&(EV_KEY, BTN_TOOL_PEN, 0))
                && !f[2].contains(&(EV_KEY, BTN_TOOL_RUBBER, 0)),
            "lift must not emit tool-out"
        );
        assert!(f[3].contains(&(EV_KEY, BTN_TOUCH, 0)));
        assert!(f[3].contains(&(EV_KEY, BTN_TOOL_PEN, 0)));
        assert!(f[3].contains(&(EV_KEY, BTN_TOOL_RUBBER, 0)));
        assert!(f[3].contains(&(EV_ABS, ABS_PRESSURE, 0)));
    }

    #[test]
    fn mode_switch_resets_pen_only_cursor_state_and_suppresses_stale_handoff() {
        let (pen_dev, pen_path) = device_over_file("modeswitch-pen");
        let (ptr_dev, ptr_path) = device_over_file("modeswitch-ptr");
        let mut devs = InjectDevices {
            touch: None,
            pen: Some(pen_dev),
            pointer: Some(ptr_dev),
            mouse: None,
            mouse_name: TOUCHPAD_DEVICE_NAME.into(),
            mouse_product: PRODUCT_TOUCHPAD,
            mouse_buttons: 0,
            scroll_rest: (0, 0),
            rel_rest: (0.0, 0.0),
            last_pen_pos: Some((30_000, 40_000)),
            pointer_area: PointerArea::Region(0.0, 0.0, 1.0, 1.0), // eDP-1 in pen-only mode
            active_slots: 0,
            pen_state: PenState::Contact,
            active_pen_tool: Some(BTN_TOOL_PEN),
            eraser_pressure: EraserPressureMode::new(),
            pen_button: true,
        };

        // Switching from pen-only to display mode on Hyprland clears proximity,
        // button state, last_pen_pos, and suppresses pointer handoff until the
        // new output settles.
        devs.reset_for_mode_switch(true);
        assert!(devs.pen_state == PenState::Out);
        assert!(!devs.pen_button);
        assert_eq!(devs.last_pen_pos, None);
        assert_eq!(devs.pointer_area, PointerArea::Suppressed);

        // A hover-exit during the transition must not warp the pointer onto eDP-1.
        devs.handoff_pointer();
        devs.last_pen_pos = Some((10_000, 20_000));
        devs.handoff_pointer();
        assert!(frames(&ptr_path).is_empty(), "suppressed pointer handoff must emit no events");

        // Once USCREEN-1 settles at a region (e.g. below eDP-1), handoff projects
        // into that region and consumes last_pen_pos.
        devs.pointer_area = PointerArea::Region(0.0, 0.5, 0.5, 0.5);
        devs.last_pen_pos = Some((COORD_MAX / 2, COORD_MAX / 2));
        devs.handoff_pointer();
        assert_eq!(devs.last_pen_pos, None);
        // A second stray hover-exit without a fresh pen sample emits nothing.
        devs.handoff_pointer();

        let pen_frames = frames(&pen_path);
        let ptr_frames = frames(&ptr_path);
        let _ = std::fs::remove_file(&pen_path);
        let _ = std::fs::remove_file(&ptr_path);

        assert!(
            pen_frames.iter().any(|f| f.contains(&(EV_KEY, BTN_TOOL_PEN, 0))
                && f.contains(&(EV_KEY, BTN_TOUCH, 0))),
            "mode switch must leave pen proximity cleanly"
        );
        assert!(
            pen_frames.iter().any(|f| f.contains(&(EV_KEY, BTN_STYLUS, 0))),
            "mode switch must release held stylus button"
        );
        assert_eq!(ptr_frames.len(), 1);
        let expected_x = ((0.0 + 0.5 * 0.5) * COORD_MAX as f64) as i32;
        let expected_y = ((0.5 + 0.5 * 0.5) * COORD_MAX as f64) as i32;
        assert!((ptr_frames[0][0].2 - expected_x).abs() <= 1);
        assert!((ptr_frames[0][1].2 - expected_y).abs() <= 1);
    }

    #[test]
    fn edge_coordinates_cover_full_output_and_handoff_stays_inside_top_bar() {
        assert_eq!(norm_to_abs(0.0), 0);
        assert_eq!(norm_to_abs(1.0), COORD_MAX);
        assert_eq!(norm_to_abs(-0.2), 0);
        assert_eq!(norm_to_abs(1.2), COORD_MAX);
        assert_eq!(norm_to_abs(f64::NAN), 0);

        // Tablet output positioned below an upper monitor: (-380, 1080) 1400x920
        // inside a 5280x2000 desktop spanning [-2560..2720] x [0..2000].
        let (ox, oy, ow, oh) = (2180.0 / 5280.0, 1080.0 / 2000.0, 1400.0 / 5280.0, 920.0 / 2000.0);
        let (ptr_dev, ptr_path) = device_over_file("edge-handoff");
        let mut devs = InjectDevices {
            touch: None,
            pen: None,
            pointer: Some(ptr_dev),
            mouse: None,
            mouse_name: TOUCHPAD_DEVICE_NAME.into(),
            mouse_product: PRODUCT_TOUCHPAD,
            mouse_buttons: 0,
            scroll_rest: (0, 0),
            rel_rest: (0.0, 0.0),
            last_pen_pos: Some((0, 0)),
            pointer_area: PointerArea::Region(ox, oy, ow, oh),
            active_slots: 0,
            pen_state: PenState::Out,
            active_pen_tool: None,
            eraser_pressure: EraserPressureMode::new(),
            pen_button: false,
        };
        devs.handoff_pointer();
        devs.last_pen_pos = Some((COORD_MAX, COORD_MAX));
        devs.handoff_pointer();

        let f = frames(&ptr_path);
        let _ = std::fs::remove_file(&ptr_path);
        assert_eq!(f.len(), 2);
        // Top-left handoff must not truncate onto the monitor to the left or above.
        let top_x = -2560.0 + (f[0][0].2 as f64 / COORD_MAX as f64) * 5280.0;
        let top_y = (f[0][1].2 as f64 / COORD_MAX as f64) * 2000.0;
        assert!((-380.0..-379.0).contains(&top_x), "got top_x={top_x}");
        assert!((1080.0..1081.0).contains(&top_y), "got top_y={top_y}");
        // Bottom-right stays within the output's bottom-right edge.
        let bot_x = -2560.0 + (f[1][0].2 as f64 / COORD_MAX as f64) * 5280.0;
        let bot_y = (f[1][1].2 as f64 / COORD_MAX as f64) * 2000.0;
        assert!(bot_x <= 1020.0 && bot_x > 1019.0, "got bot_x={bot_x}");
        assert!(bot_y <= 2000.0 && bot_y > 1999.0, "got bot_y={bot_y}");
    }

    #[test]
    fn dropped_pen_up_releases_tip_on_hover_exit_cancel_and_disconnect() {
        // 1. Hover after a missed UP explicitly releases BTN_TOUCH and pressure.
        let (dev1, p1) = device_over_file("pen-hover-after-down");
        let u1 = devices_with_pen(dev1);
        send_pen(&u1, 0);
        send_pen(&u1, 3);
        assert!(matches!(u1.lock().unwrap().pen_state, PenState::Hover(_)));
        let f1 = frames(&p1);
        let _ = std::fs::remove_file(&p1);
        assert_eq!(f1.len(), 3);
        assert!(f1[2].contains(&(EV_KEY, BTN_TOUCH, 0)));
        assert!(f1[2].contains(&(EV_ABS, ABS_PRESSURE, 0)));

        // 2. Hover-exit directly from Contact lifts BTN_TOUCH immediately
        //    (before the exit grace period) and leaves proximity on expiry.
        let (dev2, p2) = device_over_file("pen-exit-from-contact");
        let u2 = devices_with_pen(dev2);
        send_pen(&u2, 0);
        send_pen(&u2, 4);
        assert_eq!(frames(&p2).len(), 3, "tip-up must be emitted immediately on hover-exit from contact");
        assert!(frames(&p2)[2].contains(&(EV_KEY, BTN_TOUCH, 0)));
        assert!(frames(&p2)[2].contains(&(EV_ABS, ABS_PRESSURE, 0)));
        assert!(!frames(&p2)[2].contains(&(EV_KEY, BTN_TOOL_PEN, 0)));
        {
            let mut d = u2.lock().unwrap();
            let PenState::Exiting(at) = d.pen_state else { panic!("expected exiting") };
            d.expire_pen(at + PEN_EXIT_GRACE, false);
            assert!(d.pen_state == PenState::Out);
        }
        let f2 = frames(&p2);
        let _ = std::fs::remove_file(&p2);
        assert_eq!(f2.len(), 4);
        assert!(f2[3].contains(&(EV_KEY, BTN_TOOL_PEN, 0)));

        // 3. Spurious Touch UP for an inactive slot (older APK ACTION_CANCEL)
        //    releases a stuck pen tip and lets hover proximity expire.
        let (dev3, p3) = device_over_file("pen-cancel-touch-up");
        let u3 = devices_with_pen(dev3);
        let (mode_tx, _) = watch::channel(false);
        send_pen(&u3, 0);
        handle_event(
            InputEvent::Touch { x: 0.5, y: 0.01, pressure: 0.0, action: 1, slot: 0 },
            &u3, &None, &mode_tx, &crate::latency::LatencyTracker::new(),
        );
        {
            let mut d = u3.lock().unwrap();
            let PenState::Hover(at) = d.pen_state else { panic!("expected hover after cancel") };
            d.expire_pen(at + PEN_HOVER_TIMEOUT, false);
            assert!(d.pen_state == PenState::Out);
        }
        let f3 = frames(&p3);
        let _ = std::fs::remove_file(&p3);
        assert_eq!(f3.len(), 4);
        assert!(f3[2].contains(&(EV_KEY, BTN_TOUCH, 0)) && f3[2].contains(&(EV_ABS, ABS_PRESSURE, 0)));
        assert!(f3[3].contains(&(EV_KEY, BTN_TOOL_PEN, 0)));

        // 4. Forced release_pen() from Contact splits tip-up from proximity-out.
        let (dev4, p4) = device_over_file("pen-release-from-contact");
        let u4 = devices_with_pen(dev4);
        send_pen(&u4, 0);
        u4.lock().unwrap().release_pen();
        let f4 = frames(&p4);
        let _ = std::fs::remove_file(&p4);
        assert_eq!(f4.len(), 4, "down (2) + tip-up (1) + proximity-out (1)");
        assert!(f4[2].contains(&(EV_KEY, BTN_TOUCH, 0)) && f4[2].contains(&(EV_ABS, ABS_PRESSURE, 0)));
        assert!(!f4[2].contains(&(EV_KEY, BTN_TOOL_PEN, 0)));
        assert!(f4[3].contains(&(EV_KEY, BTN_TOOL_PEN, 0)));
    }

    #[test]
    fn capped_eraser_pressure_rescales_without_affecting_full_range_or_pen_tip() {
        let send = |devices: &Arc<std::sync::Mutex<InjectDevices>>, pressure: f64, eraser: bool, action: u8| {
            let (mode_tx, _) = watch::channel(false);
            handle_event(
                InputEvent::Pen {
                    x: 0.5, y: 0.5, pressure, tilt_x: 0.0, tilt_y: 0.0, eraser, action,
                },
                devices, &None, &mode_tx, &crate::latency::LatencyTracker::new(),
            );
        };
        let pressure_of = |frame: &Vec<(u16, u16, i32)>| {
            frame.iter().find(|e| e.0 == EV_ABS && e.1 == ABS_PRESSURE).map(|e| e.2)
        };

        // 1. 8-bit (0..255) eraser on a 12-bit (0..4095) axis: calibrates after
        //    3 ceiling samples, preserves proportional lift-off decay, and starts
        //    subsequent strokes at full pressure immediately.
        let (dev1, p1) = device_over_file("eraser-8bit");
        let u1 = devices_with_pen(dev1);
        send(&u1, 255.0 / 4095.0, true, 0); // down (2 frames)
        send(&u1, 255.0 / 4095.0, true, 2); // move 2
        send(&u1, 255.0 / 4095.0, true, 2); // move 3 -> calibrated to EightBit(255)
        send(&u1, 223.0 / 4095.0, true, 2); // lift-off decay (~87.5%)
        send(&u1, 195.0 / 4095.0, true, 2); // lift-off decay (~76.5%)
        send(&u1, 0.0, true, 1);            // up
        send(&u1, 255.0 / 4095.0, true, 0); // second stroke down (2 frames)
        let f1 = frames(&p1);
        let _ = std::fs::remove_file(&p1);
        assert_eq!(pressure_of(&f1[3]), Some(PEN_PRESSURE_MAX), "calibrated 0xff reaches full pressure");
        assert_eq!(pressure_of(&f1[4]), Some(3582), "0xdf scales proportionally");
        assert_eq!(pressure_of(&f1[5]), Some(3132), "0xc3 scales proportionally");
        assert_eq!(pressure_of(&f1[6]), Some(0), "lift stays zero");
        assert_eq!(pressure_of(&f1[8]), Some(PEN_PRESSURE_MAX), "next stroke starts at full pressure");

        // 2. Zero-pressure binary eraser escalates to full pressure while
        //    keeping lift/hover at 0.
        let (dev2, p2) = device_over_file("eraser-zero");
        let u2 = devices_with_pen(dev2);
        send(&u2, 0.0, true, 0);
        send(&u2, 0.0, true, 2);
        send(&u2, 0.0, true, 2); // 3rd zero sample -> NoPressure
        send(&u2, 0.0, true, 1); // up stays 0
        send(&u2, 0.0, true, 3); // hover stays 0
        send(&u2, 0.0, true, 0); // next stroke starts at full pressure
        let f2 = frames(&p2);
        let _ = std::fs::remove_file(&p2);
        assert_eq!(pressure_of(&f2[3]), Some(PEN_PRESSURE_MAX));
        assert_eq!(pressure_of(&f2[4]), Some(0));
        assert_eq!(pressure_of(&f2[5]), Some(0));
        assert_eq!(pressure_of(&f2[7]), Some(PEN_PRESSURE_MAX));

        // 3. Real full-range pressure eraser passes through untouched, even
        //    if it later touches lightly around 255/4095.
        let (dev3, p3) = device_over_file("eraser-fullrange");
        let u3 = devices_with_pen(dev3);
        send(&u3, 0.5, true, 0);
        for _ in 0..4 {
            send(&u3, 255.0 / 4095.0, true, 2);
        }
        let f3 = frames(&p3);
        let _ = std::fs::remove_file(&p3);
        assert_eq!(pressure_of(&f3[1]), Some(2048));
        assert_eq!(pressure_of(&f3[5]), Some(255), "full-range eraser must never rescale");

        // 4. Pen tip (eraser=false) is never rescaled.
        let (dev4, p4) = device_over_file("pen-tip-no-rescale");
        let u4 = devices_with_pen(dev4);
        send(&u4, 255.0 / 4095.0, false, 0);
        for _ in 0..4 {
            send(&u4, 255.0 / 4095.0, false, 2);
        }
        let f4 = frames(&p4);
        let _ = std::fs::remove_file(&p4);
        assert_eq!(pressure_of(&f4[5]), Some(255), "pen tip must never rescale");
    }

    #[test]
    fn switching_between_pen_and_eraser_emits_proximity_out_first() {
        let (dev, path) = device_over_file("pen-eraser-switch");
        let u = devices_with_pen(dev);
        let (mode_tx, _) = watch::channel(false);
        let latency = crate::latency::LatencyTracker::new();

        // Pen tip enters proximity and lifts (stays hovering with BTN_TOOL_PEN=1).
        handle_event(
            InputEvent::Pen { x: 0.5, y: 0.5, pressure: 0.5, tilt_x: 0.0, tilt_y: 0.0, eraser: false, action: 0 },
            &u, &None, &mode_tx, &latency,
        );
        handle_event(
            InputEvent::Pen { x: 0.5, y: 0.5, pressure: 0.0, tilt_x: 0.0, tilt_y: 0.0, eraser: false, action: 1 },
            &u, &None, &mode_tx, &latency,
        );
        // Immediately switch to eraser hover before proximity times out.
        handle_event(
            InputEvent::Pen { x: 0.5, y: 0.5, pressure: 0.0, tilt_x: 0.0, tilt_y: 0.0, eraser: true, action: 3 },
            &u, &None, &mode_tx, &latency,
        );

        let f = frames(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(f.len(), 5, "pen down (2) + pen up (1) + proximity-out (1) + eraser hover (1)");
        assert!(f[3].contains(&(EV_KEY, BTN_TOOL_PEN, 0)) && f[3].contains(&(EV_KEY, BTN_TOOL_RUBBER, 0)));
        assert!(f[4].contains(&(EV_KEY, BTN_TOOL_RUBBER, 1)));
    }

    #[test]
    fn tool_transition_state_machine_never_latches_tool_or_touch() {
        let send = |u: &Arc<std::sync::Mutex<InjectDevices>>, pressure: f64, eraser: bool, action: u8| {
            let (mode_tx, _) = watch::channel(false);
            handle_event(
                InputEvent::Pen {
                    x: 0.5, y: 0.5, pressure, tilt_x: 0.0, tilt_y: 0.0, eraser, action,
                },
                u, &None, &mode_tx, &crate::latency::LatencyTracker::new(),
            );
        };

        // 1. Mid-contact flip (missed UP on eraser before pen tip DOWN):
        //    emits tip-up frame, then proximity-out frame, then pen-in + pen-down.
        let (dev1, p1) = device_over_file("flip-from-contact");
        let u1 = devices_with_pen(dev1);
        send(&u1, 0.5, true, 0);  // eraser down (2 frames)
        send(&u1, 0.5, false, 0); // pen down with no eraser UP
        let f1 = frames(&p1);
        let _ = std::fs::remove_file(&p1);
        assert_eq!(f1.len(), 6, "eraser down(2) + tip-up(1) + prox-out(1) + pen down(2)");
        assert!(f1[2].contains(&(EV_KEY, BTN_TOUCH, 0)) && !f1[2].contains(&(EV_KEY, BTN_TOOL_RUBBER, 0)));
        assert!(f1[3].contains(&(EV_KEY, BTN_TOOL_RUBBER, 0)) && f1[3].contains(&(EV_KEY, BTN_TOOL_PEN, 0)));
        assert!(f1[4].contains(&(EV_KEY, BTN_TOOL_PEN, 1)) && !f1[4].contains(&(EV_KEY, BTN_TOOL_RUBBER, 1)));
        assert!(f1[5].contains(&(EV_KEY, BTN_TOUCH, 1)));

        // 2. UP arriving with mismatched eraser flag must not desync active_pen_tool
        //    or leave BTN_TOOL_RUBBER latched when the pen tip enters next.
        let (dev2, p2) = device_over_file("flip-mismatched-up");
        let u2 = devices_with_pen(dev2);
        send(&u2, 0.5, true, 0);  // eraser down (2 frames)
        send(&u2, 0.0, false, 1); // UP reports pen instead of eraser -> tip-up + prox-out
        assert!(u2.lock().unwrap().active_pen_tool.is_none());
        assert!(u2.lock().unwrap().pen_state == PenState::Out);
        send(&u2, 0.0, false, 3); // pen hover enters cleanly
        let f2 = frames(&p2);
        let _ = std::fs::remove_file(&p2);
        assert_eq!(f2.len(), 5, "eraser down(2) + tip-up(1) + prox-out(1) + pen hover(1)");
        assert!(f2[2].contains(&(EV_KEY, BTN_TOUCH, 0)));
        assert!(f2[3].contains(&(EV_KEY, BTN_TOOL_RUBBER, 0)) && f2[3].contains(&(EV_KEY, BTN_TOOL_PEN, 0)));
        assert!(f2[4].contains(&(EV_KEY, BTN_TOOL_PEN, 1)));

        // 3. Orphan UP while Out emits nothing and keeps state Out.
        let (dev3, p3) = device_over_file("orphan-up");
        let u3 = devices_with_pen(dev3);
        send(&u3, 0.0, true, 1);
        assert!(u3.lock().unwrap().pen_state == PenState::Out);
        assert!(u3.lock().unwrap().active_pen_tool.is_none());
        assert!(frames(&p3).is_empty());
        let _ = std::fs::remove_file(&p3);

        // 4. Missed UP followed by same-tool DOWN lifts BTN_TOUCH in its own
        //    frame first; MOVE after Hover re-asserts BTN_TOUCH=1.
        let (dev4, p4) = device_over_file("missed-up-same-tool");
        let u4 = devices_with_pen(dev4);
        send(&u4, 0.5, false, 0); // down (2)
        send(&u4, 0.5, false, 0); // missed UP -> tip-up (1) + down (2)
        send(&u4, 0.0, false, 3); // hover (1) -> BTN_TOUCH=0
        send(&u4, 0.5, false, 2); // move without DOWN -> promoted to down (2)
        let f4 = frames(&p4);
        let _ = std::fs::remove_file(&p4);
        assert_eq!(f4.len(), 8);
        assert!(f4[2].contains(&(EV_KEY, BTN_TOUCH, 0)));
        assert!(f4[4].contains(&(EV_KEY, BTN_TOUCH, 1)));
        assert!(f4[5].contains(&(EV_KEY, BTN_TOUCH, 0)));
        assert!(f4[7].contains(&(EV_KEY, BTN_TOUCH, 1)));
    }
}
