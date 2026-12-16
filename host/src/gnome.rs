//! GNOME on Wayland: pin the tablet's pen and touch to the virtual output.
//!
//! GNOME has nothing like KWin's D-Bus property. What it has is per-device
//! settings — `org.gnome.desktop.peripherals.tablet` and `.touchscreen`,
//! relocatable schemas whose `output` key holds the monitor's EDID triple
//! (vendor, product, serial). That is what Settings → Wacom Tablet → Map to
//! Monitor writes, and mutter re-maps the device as soon as it changes.
//!
//! The triple is not worked out here: mutter is asked for the one it matches
//! on (`GetCurrentState`), so whatever it calls our monitor is what gets
//! written. GNOME already switches a new monitor on and places it itself, so
//! there is no enable step.
//!
//! Written from the schemas and mutter's documented D-Bus interface without a
//! GNOME session to run it in; every step is logged, and the setting is read
//! back like the KWin mapping is.

use tracing::{info, warn};

fn command_exists(name: &str) -> bool {
    std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .any(|d| std::path::Path::new(d).join(name).exists())
}

/// A GNOME Wayland session with the two tools this needs. On GNOME's X11
/// session `x11.rs` does the mapping instead.
pub fn active() -> bool {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_uppercase();
    let wayland = std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland");
    desktop.contains("GNOME") && wayland && command_exists("gsettings") && command_exists("busctl")
}

async fn output_of(program: &str, args: &[&str]) -> Option<String> {
    let out = tokio::process::Command::new(program).args(args).output().await.ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `(connector, vendor, product, serial)` of every monitor, from the JSON form
/// of `GetCurrentState`: `[serial, [[[connector, vendor, product, serial],
/// modes, props], ...], logical monitors, props]`.
fn parse_monitors(json: &str) -> Option<Vec<[String; 4]>> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let mut out = Vec::new();
    for m in v.get("data")?.get(1)?.as_array()? {
        let ids = m.get(0)?.as_array()?;
        let s = |i: usize| ids.get(i)?.as_str().map(str::to_string);
        out.push([s(0)?, s(1)?, s(2)?, s(3)?]);
    }
    Some(out)
}

async fn monitors() -> Option<Vec<[String; 4]>> {
    monitors_from("org.gnome.Mutter.DisplayConfig", "/org/gnome/Mutter/DisplayConfig").await
}

async fn monitors_from(service: &str, path: &str) -> Option<Vec<[String; 4]>> {
    let json = output_of(
        "busctl",
        &[
            "--user",
            "--json=short",
            "call",
            service,
            path,
            service,
            "GetCurrentState",
        ],
    )
    .await?;
    parse_monitors(&json)
}

#[derive(Clone, Copy)]
enum Kind {
    Tablet,
    Touchscreen,
}

/// The relocatable schema with its per-device path, which GNOME builds from
/// the device's USB ids as four lowercase hex digits each.
fn schema_with_path(kind: Kind, vendor: u16, product: u16) -> String {
    desktop_schema_with_path("gnome", kind, vendor, product)
}

fn desktop_schema_with_path(desktop: &str, kind: Kind, vendor: u16, product: u16) -> String {
    match kind {
        Kind::Tablet => format!(
            "org.{desktop}.desktop.peripherals.tablet:/org/{desktop}/desktop/peripherals/tablets/{:04x}:{:04x}/",
            vendor, product
        ),
        Kind::Touchscreen => format!(
            "org.{desktop}.desktop.peripherals.touchscreen:/org/{desktop}/desktop/peripherals/touchscreens/{:04x}:{:04x}/",
            vendor, product
        ),
    }
}

/// The GVariant text for the `output` key; `None` is the unmapped value.
fn triple_text(ids: Option<[&str; 3]>) -> String {
    let q = |s: &str| format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"));
    match ids {
        Some([a, b, c]) => format!("[{}, {}, {}]", q(a), q(b), q(c)),
        None => "['', '', '']".to_string(),
    }
}

/// Write `output` and read it back; a write that did not stick is not done.
async fn set_output(schema_path: &str, text: &str) -> bool {
    if output_of("gsettings", &["set", schema_path, "output", text]).await.is_none() {
        warn!("gsettings refused {} output {}", schema_path, text);
        return false;
    }
    let squash = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    match output_of("gsettings", &["get", schema_path, "output"]).await {
        Some(now) if squash(&now) == squash(text) => true,
        now => {
            warn!("{} output reads back as {:?}, wanted {}", schema_path, now, text);
            false
        }
    }
}

fn unique_monitor<'a>(monitors: &'a [[String; 4]], connector: &str) -> Option<&'a [String; 4]> {
    let target = monitors.iter().find(|m| m[0] == connector)?;
    (monitors.iter().filter(|m| m[1..] == target[1..]).count() == 1).then_some(target)
}

/// Muffin can overwrite a direct XInput transform with its automatic guess.
/// Give Cinnamon the explicit per-device EDID triple as well. Pen-only mode
/// clears it before the X11 path maps onto the physical primary output.
pub async fn map_cinnamon_devices(vendor: u16, touch_product: u16, pen_product: u16, output: Option<&str>) -> bool {
    let text = if let Some(output) = output {
        let Some(monitors) = monitors_from("org.cinnamon.Muffin.DisplayConfig", "/org/cinnamon/Muffin/DisplayConfig").await else {
            warn!("Cinnamon did not report its monitor identities");
            return false;
        };
        let Some(m) = unique_monitor(&monitors, output) else {
            warn!("Cinnamon has no unique EDID identity for {}", output);
            return false;
        };
        triple_text(Some([&m[1], &m[2], &m[3]]))
    } else { triple_text(None) };
    let pen = desktop_schema_with_path("cinnamon", Kind::Tablet, vendor, pen_product);
    let touch = desktop_schema_with_path("cinnamon", Kind::Touchscreen, vendor, touch_product);
    let pen_ok = set_output(&pen, &text).await;
    let touch_ok = set_output(&touch, &text).await;
    pen_ok && touch_ok
}

/// Map the pen and touch devices to the first of `connectors` mutter lists,
/// or — in graphics-tablet mode, where the pen drives the existing screens —
/// clear the mapping so a stale one cannot point at an output that is gone.
/// Returns the connector it mapped to.
pub async fn map_devices(
    vendor: u16,
    touch_product: u16,
    pen_product: u16,
    connectors: &[String],
    pen_only: bool,
) -> Option<String> {
    let mut target: Option<[String; 4]> = None;
    if !pen_only {
        for attempt in 0..40 {
            if attempt > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            let Some(list) = monitors().await else { continue };
            target = list.into_iter().find(|m| connectors.contains(&m[0]));
            if target.is_some() {
                break;
            }
        }
        if target.is_none() {
            warn!("mutter does not list the EVDI output — touch and pen stay unmapped");
            return None;
        }
    }
    let text = match &target {
        Some(m) => triple_text(Some([m[1].as_str(), m[2].as_str(), m[3].as_str()])),
        None => triple_text(None),
    };
    let tablet = set_output(&schema_with_path(Kind::Tablet, vendor, pen_product), &text).await;
    let touch = set_output(&schema_with_path(Kind::Touchscreen, vendor, touch_product), &text).await;
    match (&target, tablet && touch) {
        (Some(m), true) => info!("Mapped pen and touch to {} ({})", m[0], text),
        (None, true) => info!("Cleared the pen and touch mapping"),
        _ => warn!("GNOME did not take the pen/touch mapping — assign it in Settings → Wacom Tablet"),
    }
    target.map(|m| m[0].clone())
}

/// A logical monitor as `GetCurrentState` lists it, each of its monitors
/// with the id of the mode it runs at.
#[derive(Debug, Clone, PartialEq)]
struct Logical {
    x: i64,
    y: i64,
    scale: f64,
    transform: u32,
    primary: bool,
    monitors: Vec<(String, String)>,
}

/// The EDID serial `edid.rs` writes (`instance + 1`), as mutter prints it:
/// `0x00000001`, or plain decimal.
fn edid_serial(text: &str) -> Option<u32> {
    match text.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

/// The config serial, every logical monitor, and the connector of tablet
/// `instance`'s output if mutter lists it.
fn parse_layout(json: &str, instance: u32) -> Option<(u64, Vec<Logical>, Option<String>)> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let data = v.get("data")?;
    let serial = data.get(0)?.as_u64()?;
    let mut modes = std::collections::HashMap::new();
    let mut ours = None;
    for m in data.get(1)?.as_array()? {
        let ids = m.get(0)?.as_array()?;
        let id = |i: usize| ids.get(i).and_then(|s| s.as_str()).unwrap_or("");
        let connector = id(0).to_string();
        if id(1) == "USC" && id(2) == "UScreen" && edid_serial(id(3)) == Some(instance + 1) {
            ours = Some(connector.clone());
        }
        let current = m.get(1)?.as_array()?.iter().find(|mode| {
            mode.get(6)
                .and_then(|p| p.get("is-current"))
                .and_then(|c| c.get("data"))
                .and_then(|d| d.as_bool())
                == Some(true)
        });
        if let Some(mode_id) = current.and_then(|mode| mode.get(0)).and_then(|i| i.as_str()) {
            modes.insert(connector, mode_id.to_string());
        }
    }
    let mut logical = Vec::new();
    for lm in data.get(2)?.as_array()? {
        let mut monitors = Vec::new();
        for m in lm.get(5)?.as_array()? {
            let connector = m.get(0)?.as_str()?.to_string();
            let mode = modes.get(&connector)?.clone();
            monitors.push((connector, mode));
        }
        logical.push(Logical {
            x: lm.get(0)?.as_i64()?,
            y: lm.get(1)?.as_i64()?,
            scale: lm.get(2)?.as_f64()?,
            transform: u32::try_from(lm.get(3)?.as_u64()?).ok()?,
            primary: lm.get(4)?.as_bool()?,
            monitors,
        });
    }
    Some((serial, logical, ours))
}

/// `busctl` arguments for `ApplyMonitorsConfig` that give mutter the current
/// layout back with only `connector`'s logical monitor turned. Method 1 is
/// "temporary": nothing is written to monitors.xml, so the user's saved
/// layout is untouched and GNOME falls back to it when the output goes.
fn apply_args(serial: u64, logical: &[Logical], connector: &str, transform: u32) -> Vec<String> {
    let mut args: Vec<String> = [
        "--user", "call",
        "org.gnome.Mutter.DisplayConfig", "/org/gnome/Mutter/DisplayConfig",
        "org.gnome.Mutter.DisplayConfig", "ApplyMonitorsConfig",
        "uua(iiduba(ssa{sv}))a{sv}",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    args.push(serial.to_string());
    args.push("1".into());
    args.push(logical.len().to_string());
    for lm in logical {
        let turned = lm.monitors.iter().any(|(c, _)| c == connector);
        args.push(lm.x.to_string());
        args.push(lm.y.to_string());
        args.push(lm.scale.to_string());
        args.push(if turned { transform } else { lm.transform }.to_string());
        args.push(lm.primary.to_string());
        args.push(lm.monitors.len().to_string());
        for (c, mode) in &lm.monitors {
            args.push(c.clone());
            args.push(mode.clone());
            args.push("0".into());
        }
    }
    args.push("0".into());
    args
}

/// Turn tablet `instance`'s output to `transform` (0 normal, 1 90°, 2 180°,
/// 3 270°, counter-clockwise as mutter counts), leaving every other monitor
/// where it is. `Some` once the output is at that transform.
pub async fn turn_output(instance: u32, transform: u32) -> Option<()> {
    let json = output_of(
        "busctl",
        &[
            "--user", "--json=short", "call",
            "org.gnome.Mutter.DisplayConfig", "/org/gnome/Mutter/DisplayConfig",
            "org.gnome.Mutter.DisplayConfig", "GetCurrentState",
        ],
    )
    .await?;
    let (serial, logical, ours) = parse_layout(&json, instance)?;
    let connector = ours?;
    let current = logical
        .iter()
        .find(|lm| lm.monitors.iter().any(|(c, _)| *c == connector))?
        .transform;
    if current == transform {
        return Some(());
    }
    let args = apply_args(serial, &logical, &connector, transform);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = tokio::process::Command::new("busctl").args(&args).output().await.ok()?;
    if out.status.success() {
        info!("Turned the tablet's screen ({}) to {}°", connector, transform * 90);
        Some(())
    } else {
        warn!(
            "GNOME did not turn the tablet's screen: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trimmed from a real GNOME 50 session: a primary monitor and the
    /// tablet's output, the laptop panel off.
    const LAYOUT: &str = r#"{"type":"ua((ssss)a(siiddada{sv})a{sv})a(iiduba(ssss)a{sv})a{sv}",
        "data":[4,
          [[["DP-5","DEL","DELL S3422DW","XXXXXXX"],
            [["3440x1440@99.982",3440,1440,99.98160552978516,1.0,[1.0,1.25],{"is-current":{"type":"b","data":true},"is-preferred":{"type":"b","data":true}}],
             ["2560x1440@59.951",2560,1440,59.95,1.0,[1.0],{}]],{}],
           [["eDP-1","BOE","0x09d5","0x00000000"],
            [["3072x1920@60.001",3072,1920,60.0,2.0,[1.0,2.0],{"is-preferred":{"type":"b","data":true}}]],{}],
           [["DVI-I-1","USC","UScreen","0x00000001"],
            [["2560x1600@89.999",2560,1600,89.99945831298828,1.6666666269302368,[1.0,1.6666666269302368],{"is-current":{"type":"b","data":true}}]],{}]],
          [[3440,0,1.6666666269302368,1,false,[["DVI-I-1","USC","UScreen","0x00000001"]],{}],
           [0,0,1.0,0,true,[["DP-5","DEL","DELL S3422DW","XXXXXXX"]],{}]],
          {"layout-mode":{"type":"u","data":1}}]}"#;

    #[test]
    fn reads_the_layout_and_finds_the_tablets_output() {
        let (serial, logical, ours) = parse_layout(LAYOUT, 0).unwrap();
        assert_eq!(serial, 4);
        assert_eq!(ours.as_deref(), Some("DVI-I-1"));
        assert_eq!(logical.len(), 2);
        assert_eq!(logical[0].transform, 1);
        assert_eq!(logical[0].monitors, [("DVI-I-1".to_string(), "2560x1600@89.999".to_string())]);
        assert!(logical[1].primary);
        assert_eq!(logical[1].monitors[0].1, "3440x1440@99.982");
    }

    #[test]
    fn another_instance_is_not_this_tablet() {
        assert_eq!(parse_layout(LAYOUT, 1).unwrap().2, None);
        assert_eq!(edid_serial("0x00000002"), Some(2));
        assert_eq!(edid_serial("2"), Some(2));
    }

    #[test]
    fn only_the_tablets_output_is_turned() {
        let (serial, logical, _) = parse_layout(LAYOUT, 0).unwrap();
        let args = apply_args(serial, &logical, "DVI-I-1", 0);
        assert_eq!(
            &args[6..],
            [
                "uua(iiduba(ssa{sv}))a{sv}", "4", "1", "2",
                "3440", "0", "1.6666666269302368", "0", "false", "1", "DVI-I-1", "2560x1600@89.999", "0",
                "0", "0", "1", "0", "true", "1", "DP-5", "3440x1440@99.982", "0",
                "0",
            ]
        );
    }

    #[test]
    fn reads_the_edid_triple_from_getcurrentstate_json() {
        let json = r#"{"type":"u(a((ssss)a(siiddada{sv})a{sv})a(iiduba(ssss)a{sv})a{sv})",
            "data":[7,
              [[["DVI-I-1","USC","UScreen","1"],
                [["2960x1848@90.000",2960,1848,90.0,90.0,[1.0],{"is-current":{"type":"b","data":true}}]],{}],
               [["eDP-1","BOE","0x0a1b","0x00000000"],[],{}]],
              [],{}]}"#;
        let m = parse_monitors(json).unwrap();
        assert_eq!(m.len(), 2);
        assert_eq!(m[0], ["DVI-I-1", "USC", "UScreen", "1"]);
        assert_eq!(m[1][0], "eDP-1");
        assert!(parse_monitors("{}").is_none());
    }

    #[test]
    fn builds_the_per_device_schema_path_and_value() {
        assert_eq!(
            schema_with_path(Kind::Tablet, 0x4553, 0x0002),
            "org.gnome.desktop.peripherals.tablet:/org/gnome/desktop/peripherals/tablets/4553:0002/"
        );
        assert!(schema_with_path(Kind::Touchscreen, 0x4553, 0x0001).ends_with("/touchscreens/4553:0001/"));
        assert_eq!(triple_text(Some(["USC", "UScreen", "1"])), "['USC', 'UScreen', '1']");
        assert_eq!(triple_text(Some(["A'B", "x", "y"])), "['A\\'B', 'x', 'y']");
        assert_eq!(triple_text(None), "['', '', '']");
        assert_eq!(desktop_schema_with_path("cinnamon", Kind::Touchscreen, 0x4553, 0x11),
            "org.cinnamon.desktop.peripherals.touchscreen:/org/cinnamon/desktop/peripherals/touchscreens/4553:0011/");
    }

    #[test]
    fn explicit_mapping_requires_a_unique_monitor_identity() {
        let mut monitors = vec![
            ["DVI-I-1".into(), "USC".into(), "UScreen".into(), "1".into()],
            ["DVI-I-2".into(), "USC".into(), "UScreen".into(), "1".into()],
        ];
        assert!(unique_monitor(&monitors, "DVI-I-2").is_none());
        monitors[1][3] = "2".into();
        assert_eq!(unique_monitor(&monitors, "DVI-I-2"), Some(&monitors[1]));
    }
}
