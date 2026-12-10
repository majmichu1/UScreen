//! X11 sessions that are not Plasma — Cinnamon, XFCE, MATE, i3, GNOME on
//! Xorg: switch the virtual output on with `xrandr` and pin the tablet's
//! devices to it with `xinput map-to-output`.
//!
//! Plasma has its own path (KWin over D-Bus) and is left to it, also on X11.
//! Under Wayland `xrandr` only shows an emulation, so this is for real X
//! sessions only.
//!
//! The pointer device is mapped too, unlike on KWin: `map-to-output` works on
//! any absolute device, so the cursor parked where the pen was lifted needs
//! no desktop-wide conversion here.

use tracing::{info, warn};

struct Watchers {
    output: tokio::sync::watch::Receiver<()>,
    device: tokio::sync::watch::Receiver<()>,
}

/// One native X11 subscription for the daemon (RandR output changes + XInput2
/// slave-pointer hot-plug). Polling the connection is nonblocking and sends no
/// X requests; remapping runs only after an event.
fn watchers() -> Option<&'static Watchers> {
    use x11rb::connection::Connection;
    use x11rb::protocol::{
        randr::{ConnectionExt as _, NotifyMask},
        xinput::{ConnectionExt as _, DeviceType, EventMask, HierarchyMask, XIEventMask},
        Event,
    };
    static WATCHERS: std::sync::OnceLock<Option<Watchers>> = std::sync::OnceLock::new();
    if !active() { return None; }
    WATCHERS.get_or_init(|| {
        let (conn, screen) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots[screen].root;
        conn.randr_select_input(root, NotifyMask::SCREEN_CHANGE | NotifyMask::CRTC_CHANGE | NotifyMask::OUTPUT_CHANGE)
            .ok()?.check().ok()?;
        // Also watch XInput2 hierarchy events so xf86-input-libinput's lazy
        // tablet tool sub-devices ("UScreen Pen Pen (0)", "UScreen Pen Eraser (0)")
        // get mapped the moment a stylus first enters proximity.
        let xi_ok = conn.xinput_xi_query_version(2, 0).ok().and_then(|c| c.reply().ok()).is_some()
            && conn.xinput_xi_select_events(
                root,
                &[EventMask { deviceid: 0, mask: vec![XIEventMask::HIERARCHY] }],
            ).ok().and_then(|c| c.check().ok()).is_some();
        if !xi_ok {
            warn!("X11 XInput2 hierarchy subscription unavailable — lazy stylus sub-devices will not auto-remap");
        }
        let (out_tx, output) = tokio::sync::watch::channel(());
        let (dev_tx, device) = tokio::sync::watch::channel(());
        tokio::spawn(async move {
            loop {
                let mut output_changed = false;
                let mut device_added = false;
                loop {
                    match conn.poll_for_event() {
                        Ok(Some(Event::RandrNotify(_) | Event::RandrScreenChangeNotify(_))) => output_changed = true,
                        Ok(Some(Event::XinputHierarchy(ev))) => {
                            if ev.infos.iter().any(|i| {
                                u32::from(i.flags & (HierarchyMask::SLAVE_ADDED | HierarchyMask::SLAVE_ATTACHED | HierarchyMask::DEVICE_ENABLED)) != 0
                                    && u16::from(i.type_) == u16::from(DeviceType::SLAVE_POINTER)
                            }) {
                                device_added = true;
                            }
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => break,
                        Err(error) => { warn!("X11 event subscription ended: {}", error); return; }
                    }
                }
                if output_changed { let _ = out_tx.send(()); }
                if device_added { let _ = dev_tx.send(()); }
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        });
        Some(Watchers { output, device })
    }).as_ref()
}

pub fn output_changes() -> Option<tokio::sync::watch::Receiver<()>> {
    watchers().map(|w| w.output.clone())
}

/// Fires when Xorg adds a new slave pointer (such as xf86-input-libinput's
/// lazy `"UScreen Pen Pen (0)"` / `"UScreen Pen Eraser (0)"` sub-devices).
pub fn device_changes() -> Option<tokio::sync::watch::Receiver<()>> {
    watchers().map(|w| w.device.clone())
}

fn command_exists(name: &str) -> bool {
    std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .any(|d| std::path::Path::new(d).join(name).exists())
}

pub fn active() -> bool {
    let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_uppercase();
    session == "x11"
        && !desktop.contains("KDE")
        && std::env::var_os("DISPLAY").is_some()
        && command_exists("xrandr")
        && command_exists("xinput")
}

async fn run(program: &str, args: &[&str]) -> Option<(bool, String)> {
    let out = tokio::process::Command::new(program).args(args).output().await.ok()?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Some((out.status.success(), text))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Output {
    pub name: String,
    pub connected: bool,
    /// Width, height, x, y — present only while the output shows something.
    pub geometry: Option<(i64, i64, i64, i64)>,
    pub primary: bool,
    /// The output's EDID as `xrandr --prop` prints it; empty if it has none.
    pub edid: Vec<u8>,
}

/// One of our virtual outputs, as the kernel knows it.
struct Target {
    name: String,
    edid: Vec<u8>,
}

fn targets_for(names: &[String]) -> Vec<Target> {
    crate::vdisplay::evdi_connectors()
        .into_iter()
        .filter(|c| names.contains(&c.name))
        .map(|c| Target { name: c.name, edid: c.edid })
        .collect()
}

/// Whether the X output `o` is one of `targets`.
///
/// Xorg does not call an EVDI output by its kernel name: an output of a
/// secondary GPU gets a suffix, so `DVI-I-1` in sysfs shows up as `DVI-I-1-1`
/// in xrandr. Match that connector name and, when present, its EDID: two
/// identical tablets can have identical EDIDs. The EDID also keeps a real DVI
/// monitor called `DVI-I-1` from being taken for our suffixed output.
fn is_ours(o: &Output, targets: &[Target]) -> bool {
    targets.iter().any(|t| {
        if !o.edid.is_empty() && !t.edid.is_empty() && o.edid != t.edid {
            return false;
        }
        o.name == t.name
            || o.name
                .strip_prefix(t.name.as_str())
                .and_then(|r| r.strip_prefix('-'))
                .is_some_and(|d| !d.is_empty() && d.bytes().all(|c| c.is_ascii_digit()))
    })
}

/// `1920x1080+0+0` → (1920, 1080, 0, 0).
fn parse_geometry(token: &str) -> Option<(i64, i64, i64, i64)> {
    let (size, rest) = token.split_once('+')?;
    let (w, h) = size.split_once('x')?;
    let (x, y) = rest.split_once('+')?;
    Some((w.parse().ok()?, h.parse().ok()?, x.parse().ok()?, y.parse().ok()?))
}

fn hex_bytes(s: &str) -> Option<Vec<u8>> {
    if s.is_empty() || !s.len().is_multiple_of(2) || !s.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

fn parse_outputs(text: &str) -> Vec<Output> {
    let mut outs: Vec<Output> = Vec::new();
    let mut in_edid = false;
    for line in text.lines() {
        // Mode and property lines are indented; output lines start at column 0.
        if line.starts_with(char::is_whitespace) {
            let t = line.trim();
            if t == "EDID:" {
                in_edid = true;
            } else if in_edid {
                match (hex_bytes(t), outs.last_mut()) {
                    (Some(b), Some(o)) => o.edid.extend(b),
                    _ => in_edid = false,
                }
            }
            continue;
        }
        in_edid = false;
        if line.starts_with("Screen") {
            continue;
        }
        let mut t = line.split_whitespace();
        let (Some(name), Some(state)) = (t.next(), t.next()) else { continue };
        if state != "connected" && state != "disconnected" {
            continue;
        }
        let rest: Vec<&str> = t.collect();
        outs.push(Output {
            name: name.to_string(),
            connected: state == "connected",
            geometry: rest.iter().take(2).find_map(|x| parse_geometry(x)),
            primary: rest.first() == Some(&"primary"),
            edid: Vec::new(),
        });
    }
    outs
}

async fn outputs() -> Option<Vec<Output>> {
    let (ok, text) = run("xrandr", &["--prop"]).await?;
    ok.then(|| parse_outputs(&text))
}

/// Switch one of `names` on if it is connected but showing nothing, on the
/// requested side of the other screens.
pub async fn enable_output(names: &[String], position: crate::config::Position) {
    let targets = targets_for(names);
    for attempt in 0..15 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        let Some(all) = outputs().await else { continue };
        let Some(mine) = all.iter().find(|o| o.connected && is_ours(o, &targets)) else {
            continue;
        };
        if mine.geometry.is_some() {
            return;
        }
        let active: Vec<&Output> = all
            .iter()
            .filter(|o| o.geometry.is_some() && !is_ours(o, &targets))
            .collect();
        // Relative to the screen at the edge it is going next to.
        let edge = |key: fn(&(i64, i64, i64, i64)) -> i64, largest: bool| {
            let mut v: Vec<&&Output> = active.iter().collect();
            v.sort_by_key(|o| key(&o.geometry.unwrap()));
            if largest { v.last().copied() } else { v.first().copied() }.map(|o| o.name.clone())
        };
        use crate::config::Position::*;
        let (flag, reference) = match position {
            Right => ("--right-of", edge(|g| g.2 + g.0, true)),
            Left => ("--left-of", edge(|g| g.2, false)),
            Above => ("--above", edge(|g| g.3, false)),
            Below => ("--below", edge(|g| g.3 + g.1, true)),
        };
        let mut args = vec!["--output", mine.name.as_str(), "--auto"];
        if let Some(r) = reference.as_deref() {
            args.extend([flag, r]);
        }
        info!("X11 left {} off — xrandr {}", mine.name, args.join(" "));
        match run("xrandr", &args).await {
            Some((true, _)) => info!("xrandr enable {}: ok", mine.name),
            Some((false, text)) => warn!("xrandr failed: {}", text.trim()),
            None => warn!("xrandr could not be run"),
        }
        return;
    }
    warn!("The EVDI output did not appear in `xrandr --prop` within 3s");
}

pub async fn disable_output(names: &[String]) {
    let targets = targets_for(names);
    let Some(all) = outputs().await else { return };
    for o in all.iter().filter(|o| is_ours(o, &targets) && o.geometry.is_some()) {
        info!("Disabling X11 output {}", o.name);
        let _ = run("xrandr", &["--output", &o.name, "--off"]).await;
    }
}

/// The first of `names` that is showing something, waiting up to `timeout`.
pub async fn wait_active(names: &[String], timeout: std::time::Duration) -> Option<String> {
    let targets = targets_for(names);
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(o) = outputs()
            .await
            .and_then(|all| all.into_iter().find(|o| o.geometry.is_some() && is_ours(o, &targets)))
        {
            return Some(o.name);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

/// The screen the user is looking at, for graphics-tablet mode: the primary
/// one unless it is ours, else the first real one that is on.
pub async fn primary_output(ours: &[String]) -> Option<String> {
    let targets = targets_for(ours);
    let all = outputs().await?;
    let real: Vec<&Output> = all.iter().filter(|o| o.geometry.is_some() && !is_ours(o, &targets)).collect();
    real.iter().find(|o| o.primary).or_else(|| real.first()).map(|o| o.name.clone())
}

/// Whether the `xinput` device `listed` is `wanted` or one of its sub-devices
/// (`"UScreen Pen Pen (0)"`), and not the next tablet's `"UScreen Pen 2"`.
fn belongs_to(listed: &str, wanted: &str) -> bool {
    match listed.strip_prefix(wanted) {
        Some("") => true,
        Some(rest) => {
            rest.starts_with(' ') && !rest.split_whitespace().next()
                .is_some_and(|word| word.chars().all(|c| c.is_ascii_digit()))
        }
        None => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct XInputDevice {
    name: String,
    id: String,
    is_slave_pointer: bool,
    is_slave_keyboard: bool,
}

/// Parse `xinput list --short` lines into `XInputDevice` entries.
///
/// `xinput list --short` formats each row as:
///   `⎜   ↳ UScreen Touch                           <TAB>id=18<TAB>[slave  pointer  (2)]`
///   `    ↳ UScreen Pen                             <TAB>id=19<TAB>[slave  keyboard (3)]`
fn parse_xinput_list(text: &str) -> Vec<XInputDevice> {
    let mut devices = Vec::new();
    for line in text.lines() {
        let Some((lhs, rhs)) = line.split_once("\tid=") else {
            continue;
        };
        let name = lhs
            .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '⎡' | '⎜' | '⎣' | '↳' | '∼'))
            .trim();
        if name.is_empty() {
            continue;
        }
        let mut rest = rhs.split_whitespace();
        let Some(id) = rest.next() else {
            continue;
        };
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let kind: Vec<&str> = rhs
            .split_once('[')
            .and_then(|(_, s)| s.split_once(']'))
            .map(|(inside, _)| inside.split_whitespace().collect())
            .unwrap_or_default();
        let is_slave_pointer = kind.starts_with(&["slave", "pointer"]);
        let is_slave_keyboard = kind.starts_with(&["slave", "keyboard"]);
        devices.push(XInputDevice {
            name: name.to_string(),
            id: id.to_string(),
            is_slave_pointer,
            is_slave_keyboard,
        });
    }
    devices
}

/// Pin each of `wanted` to `output`. Returns how many of them `xinput` knew
/// and accepted.
///
/// Only `[slave pointer]` entries are mapped (by numeric id so duplicate
/// pointer/keyboard names never collide). Under `xf86-input-libinput`, a
/// tablet device (`"UScreen Pen"`) initially appears as a 0-class
/// `[slave keyboard]` parent whose `[slave pointer]` sub-devices
/// (`"UScreen Pen Pen (0)"`, `"UScreen Pen Eraser (0)"`) are created lazily on
/// first proximity; trying `map-to-output` on the parent fails with `BadMatch`.
/// When that parent is already listed, count it as known and let
/// `device_changes()` map the tool sub-devices as soon as they appear.
pub async fn map_devices(wanted: &[&str], output: &str) -> usize {
    let Some((true, listing)) = run("xinput", &["list", "--short"]).await else {
        return 0;
    };
    let devices = parse_xinput_list(&listing);
    let mut done = 0;
    for w in wanted {
        let mut saw_pointer = false;
        let mut all_ok = true;
        for dev in devices.iter().filter(|d| d.is_slave_pointer && belongs_to(&d.name, w)) {
            saw_pointer = true;
            match run("xinput", &["map-to-output", &dev.id, output]).await {
                Some((true, _)) => {
                    info!("Mapped '{}' (id={}) to output {}", dev.name, dev.id, output);
                }
                Some((false, text)) => {
                    warn!("xinput map-to-output '{}' (id={}): {}", dev.name, dev.id, text.trim());
                    all_ok = false;
                }
                None => {
                    warn!("xinput could not be run");
                    all_ok = false;
                }
            }
        }
        let ok = if saw_pointer {
            all_ok
        } else if devices.iter().any(|d| d.is_slave_keyboard && d.name == *w) {
            info!(
                "'{}' is a libinput tablet parent without pointer sub-devices yet — will map on first pen proximity",
                w
            );
            true
        } else {
            false
        };
        done += ok as usize;
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_block(edid: &[u8]) -> String {
        edid.chunks(16)
            .map(|c| format!("\t\t{}\n", c.iter().map(|b| format!("{:02x}", b)).collect::<String>()))
            .collect()
    }

    fn prop_output(edid_ours: &[u8], edid_real: &[u8]) -> String {
        format!(
            "Screen 0: minimum 320 x 200, current 1920 x 1080, maximum 16384 x 16384\n\
eDP-1 connected primary 1920x1080+0+0 (normal left inverted right x axis y axis) 344mm x 193mm\n\
\tEDID:\n{real}\tscaling mode: Full aspect\n\
   1920x1080     60.01*+  48.01\n\
HDMI-1 disconnected (normal left inverted right x axis y axis)\n\
DVI-I-1 connected 1280x1024+1920+0 (normal left inverted right x axis y axis) 376mm x 301mm\n\
\tEDID:\n{real}\
DVI-I-1-1 connected (normal left inverted right x axis y axis) 314mm x 195mm\n\
\tEDID:\n{ours}\tBorder: 0 0 0 0\n\
   2960x1848     90.00 +\n",
            real = hex_block(edid_real),
            ours = hex_block(edid_ours),
        )
    }

    #[test]
    fn reads_outputs_and_their_edid_from_xrandr_prop() {
        let ours = crate::edid::make_edid(2960, 1848, 90);
        let real = vec![0x11u8; 128];
        let o = parse_outputs(&prop_output(&ours, &real));
        assert_eq!(o.len(), 4);
        assert_eq!(o[0].geometry, Some((1920, 1080, 0, 0)));
        assert!(o[0].primary && o[0].edid == real);
        assert!(!o[1].connected);
        assert_eq!(o[3].name, "DVI-I-1-1");
        assert!(o[3].connected && o[3].geometry.is_none());
        assert_eq!(o[3].edid, ours);
    }

    #[test]
    fn finds_our_output_by_edid_not_by_name() {
        let ours = crate::edid::make_edid(2960, 1848, 90);
        let o = parse_outputs(&prop_output(&ours, &[0x11u8; 128]));
        // The kernel calls it DVI-I-1; so does a real monitor on the main GPU.
        let targets = vec![Target { name: "DVI-I-1".into(), edid: ours }];
        let found: Vec<&str> = o.iter().filter(|x| is_ours(x, &targets)).map(|x| x.name.as_str()).collect();
        assert_eq!(found, ["DVI-I-1-1"]);
    }

    #[test]
    fn falls_back_to_the_suffixed_name_without_an_edid() {
        let o = |name: &str| Output { name: name.into(), connected: true, geometry: None, primary: false, edid: Vec::new() };
        let t = vec![Target { name: "DVI-I-2".into(), edid: Vec::new() }];
        assert!(is_ours(&o("DVI-I-2"), &t));
        assert!(is_ours(&o("DVI-I-2-1"), &t));
        assert!(!is_ours(&o("DVI-I-2-x"), &t));
        assert!(!is_ours(&o("DVI-I-1-1"), &t));
    }

    #[test]
    fn identical_tablet_edids_still_select_the_requested_connector() {
        let edid = crate::edid::make_edid(2560, 1600, 60);
        let target = vec![Target { name: "DVI-I-2".into(), edid: edid.clone() }];
        for (name, expected) in [("DVI-I-1-1", false), ("DVI-I-2-2", true)] {
            let output = Output { name: name.into(), connected: true,
                geometry: Some((2560, 1600, 0, 0)), primary: false, edid: edid.clone() };
            assert_eq!(is_ours(&output, &target), expected, "{name}");
        }
    }

    #[test]
    fn matches_a_device_and_its_sub_devices_but_not_the_next_tablet() {
        assert!(belongs_to("UScreen Pen", "UScreen Pen"));
        assert!(belongs_to("UScreen Pen Pen (0)", "UScreen Pen"));
        assert!(!belongs_to("UScreen Pen 2", "UScreen Pen"));
        assert!(!belongs_to("UScreen Pen 2 stylus", "UScreen Pen"));
        assert!(!belongs_to("UScreen Pen 3 eraser", "UScreen Pen"));
        assert!(belongs_to("UScreen Pen 2 stylus", "UScreen Pen 2"));
        assert!(!belongs_to("UScreen Pointer", "UScreen Pen"));
        assert!(belongs_to("UScreen Pen 2", "UScreen Pen 2"));
    }

    #[test]
    fn parses_xinput_short_and_separates_slave_pointers_from_keyboards() {
        let listing = "\
⎡ Virtual core pointer                    \tid=2\t[master pointer  (3)]
⎜   ↳ Virtual core XTEST pointer              \tid=4\t[slave  pointer  (2)]
⎜   ↳ UScreen Touch                           \tid=18\t[slave  pointer  (2)]
⎜   ↳ UScreen Pointer                         \tid=20\t[slave  pointer  (2)]
⎜   ↳ UScreen Pen Pen (0)                     \tid=21\t[slave  pointer  (2)]
⎜   ↳ UScreen Pen Eraser (0)                  \tid=22\t[slave  pointer  (2)]
⎣ Virtual core keyboard                   \tid=3\t[master keyboard (2)]
    ↳ Virtual core XTEST keyboard             \tid=5\t[slave  keyboard (3)]
    ↳ UScreen Pen                             \tid=19\t[slave  keyboard (3)]
∼ Floating Test                           \tid=25\t[floating slave]
";
        let devs = parse_xinput_list(listing);
        assert_eq!(devs.len(), 10);

        let pen_pointers: Vec<(&str, &str)> = devs
            .iter()
            .filter(|d| d.is_slave_pointer && belongs_to(&d.name, "UScreen Pen"))
            .map(|d| (d.name.as_str(), d.id.as_str()))
            .collect();
        assert_eq!(
            pen_pointers,
            [("UScreen Pen Pen (0)", "21"), ("UScreen Pen Eraser (0)", "22")]
        );

        let pen_parent = devs.iter().find(|d| d.name == "UScreen Pen").unwrap();
        assert_eq!(pen_parent.id, "19");
        assert!(!pen_parent.is_slave_pointer);
        assert!(pen_parent.is_slave_keyboard);

        let master = devs.iter().find(|d| d.id == "2").unwrap();
        assert!(!master.is_slave_pointer && !master.is_slave_keyboard);
    }
}
