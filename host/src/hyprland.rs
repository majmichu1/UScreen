//! Hyprland: the two jobs KWin's tools do for us on Plasma — switching the
//! virtual output on and pinning the touch and pen devices to it — done
//! through `hyprctl`.
//!
//! Without this Hyprland lists the EVDI output with its modes and leaves it at
//! 0x0, so nothing is ever rendered to it and the tablet stays black (#19).
//!
//! Everything here is a runtime `hyprctl keyword`, never an edit to the
//! user's config: a monitor rule of their own for the output always wins,
//! because the output is only touched when Hyprland left it switched off.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tracing::{info, warn};

/// Per-call deadline for `hyprctl` invocations so a stalled compositor IPC
/// socket never wedges input mapping or display management.
const HYPRCTL_TIMEOUT: Duration = Duration::from_secs(2);

/// Default parameters for waiting until a Hyprland output appears and its
/// surrounding monitor geometry stops moving (e.g. while `hypr_helper` applies
/// its mode or an external profile daemon repositions the output).
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(200);
const DEFAULT_STABLE_POLLS: usize = 4;
const DEFAULT_SETTLE_TIMEOUT: Duration = Duration::from_secs(4);
const DEFAULT_DEVICE_RETRY_INTERVAL: Duration = Duration::from_millis(250);
const DEFAULT_DEVICE_RETRY_ATTEMPTS: usize = 20;

/// The instance signature `hyprctl` needs, for a Hyprland that is running.
pub fn instance() -> Option<String> {
    crate::vdisplay::hyprland_instance()
}

/// Whether this is a Hyprland session we can talk to.
pub fn active() -> bool {
    crate::vdisplay::hyprland_active()
}

/// Parameters controlling how long we wait for an output to appear and settle.
#[derive(Clone, Copy, Debug)]
pub struct SettleConfig {
    pub wait_timeout: Duration,
    pub settle_timeout: Duration,
    pub poll_interval: Duration,
    pub stable_polls: usize,
}

impl SettleConfig {
    pub fn for_wait(wait_timeout: Duration) -> Self {
        Self {
            wait_timeout,
            settle_timeout: DEFAULT_SETTLE_TIMEOUT,
            poll_interval: DEFAULT_POLL_INTERVAL,
            stable_polls: DEFAULT_STABLE_POLLS,
        }
    }
}

/// A comparable snapshot of every enabled monitor's geometry (rounded logical
/// position, pixel size, milli-scale, and transform). Used to detect when the
/// layout has stopped changing after an output appears or is moved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayoutSnapshot(Vec<(String, i64, i64, i64, i64, i64, u8)>);

pub fn layout_snapshot(all: &[Monitor]) -> LayoutSnapshot {
    let mut entries: Vec<_> = all
        .iter()
        .filter(|m| m.is_on())
        .map(|m| {
            (
                m.name.clone(),
                m.x.round() as i64,
                m.y.round() as i64,
                m.width.round() as i64,
                m.height.round() as i64,
                (m.scale * 1000.0).round() as i64,
                m.transform,
            )
        })
        .collect();
    entries.sort();
    LayoutSnapshot(entries)
}

/// Result of waiting for a target output to come up and settle.
#[derive(Clone, Debug)]
pub struct SettledOutput {
    pub name: String,
    pub monitors: Vec<Monitor>,
    pub layout: LayoutSnapshot,
}

#[derive(Clone, Debug)]
struct HyprClient {
    program: PathBuf,
    signature: String,
    timeout: Duration,
}

impl HyprClient {
    fn live() -> Option<Self> {
        Some(Self {
            program: PathBuf::from("hyprctl"),
            signature: instance()?,
            timeout: HYPRCTL_TIMEOUT,
        })
    }

    #[cfg(test)]
    fn new(program: impl Into<PathBuf>, signature: impl Into<String>, timeout: Duration) -> Self {
        Self {
            program: program.into(),
            signature: signature.into(),
            timeout,
        }
    }

    /// Run `hyprctl` with a hard deadline and `kill_on_drop(true)`.
    /// Returns `(exit_success, trimmed_stdout)` or `None` on spawn error / timeout.
    async fn run_raw(&self, args: &[&str]) -> Option<(bool, String)> {
        let mut cmd = tokio::process::Command::new(&self.program);
        cmd.env("HYPRLAND_INSTANCE_SIGNATURE", &self.signature)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        match tokio::time::timeout(self.timeout, cmd.output()).await {
            Ok(Ok(out)) => {
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let reply = if stdout.is_empty() && !out.status.success() {
                    String::from_utf8_lossy(&out.stderr).trim().to_string()
                } else {
                    stdout
                };
                Some((out.status.success(), reply))
            }
            Ok(Err(e)) => {
                warn!("hyprctl {:?} could not be run: {}", args, e);
                None
            }
            Err(_) => {
                warn!("hyprctl {:?} timed out after {:?}", args, self.timeout);
                None
            }
        }
    }

    async fn query(&self, args: &[&str]) -> Option<String> {
        let (ok, out) = self.run_raw(args).await?;
        ok.then_some(out)
    }

    /// `hyprctl keyword`, falling back to `hyprctl eval` on Hyprland 0.55+
    /// Lua configs where `keyword` is refused.
    async fn keyword(&self, key: &str, value: &str) -> bool {
        match self.run_raw(&["keyword", key, value]).await {
            Some((true, reply)) if is_ok_reply(&reply) => {
                info!("hyprctl keyword {} {}: ok", key, value);
                true
            }
            Some((_, reply)) => {
                if let Some(lua) = lua_rule(key, value) {
                    return match self.run_raw(&["eval", &lua]).await {
                        Some((true, r)) if is_ok_reply(&r) => {
                            info!("hyprctl eval {}: ok", lua);
                            true
                        }
                        other => {
                            warn!(
                                "hyprctl keyword {} {}: {}; eval {}: {:?}",
                                key, value, reply, lua, other
                            );
                            false
                        }
                    };
                }
                warn!("hyprctl keyword {} {}: {}", key, value, reply);
                false
            }
            None => false,
        }
    }

    async fn monitors(&self) -> Option<Vec<Monitor>> {
        parse_monitors(&self.query(&["-j", "monitors", "all"]).await?)
    }

    /// Wait until one of `names` is switched on AND the enabled monitor layout
    /// stays unchanged across `cfg.stable_polls` consecutive polls (or until
    /// `cfg.settle_timeout` elapses after the output first comes on).
    async fn wait_on_settled(&self, names: &[String], cfg: SettleConfig) -> Option<SettledOutput> {
        let wait_deadline = tokio::time::Instant::now() + cfg.wait_timeout;
        let stable_needed = cfg.stable_polls.max(1);
        let mut settle_deadline: Option<tokio::time::Instant> = None;
        let mut last_snapshot: Option<LayoutSnapshot> = None;
        let mut stable_count: usize = 0;
        let mut last_seen: Option<SettledOutput> = None;

        loop {
            let now = tokio::time::Instant::now();
            if let Some(all) = self.monitors().await {
                if let Some(found) = all.iter().find(|m| names.contains(&m.name) && m.is_on()) {
                    let snap = layout_snapshot(&all);
                    let settled = SettledOutput {
                        name: found.name.clone(),
                        monitors: all,
                        layout: snap.clone(),
                    };
                    if settle_deadline.is_none() {
                        settle_deadline = Some((now + cfg.settle_timeout).min(wait_deadline));
                    }
                    if last_snapshot.as_ref() == Some(&snap) {
                        stable_count += 1;
                    } else {
                        last_snapshot = Some(snap);
                        stable_count = 1;
                    }
                    last_seen = Some(settled);
                    if stable_count >= stable_needed {
                        return last_seen;
                    }
                    if settle_deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                        info!(
                            "Hyprland output {} still changing after {:?} — binding with latest layout",
                            last_seen.as_ref().unwrap().name,
                            cfg.settle_timeout
                        );
                        return last_seen;
                    }
                } else {
                    // Output went away while waiting to settle; start over.
                    settle_deadline = None;
                    last_snapshot = None;
                    stable_count = 0;
                    last_seen = None;
                }
            }

            let now = tokio::time::Instant::now();
            if now >= wait_deadline {
                return last_seen;
            }
            let next_limit = settle_deadline.map_or(wait_deadline, |d| d.min(wait_deadline));
            let remaining = next_limit.saturating_duration_since(now);
            if remaining.is_zero() {
                if last_seen.is_some() {
                    return last_seen;
                }
                return None;
            }
            tokio::time::sleep(cfg.poll_interval.min(remaining)).await;
        }
    }

    /// Pin each named device to `output` by output name (independent of output
    /// position). Returns how many Hyprland listed and accepted.
    async fn map_devices(&self, device_names: &[&str], output: &str) -> usize {
        // Only devices Hyprland has registered: a keyword for a name it does not
        // know yet is accepted and then applies to nothing.
        let Some(listed) = self.query(&["-j", "devices"]).await else {
            return 0;
        };
        let mut mapped = 0;
        for name in device_names {
            let key = device_key(name);
            if !devices_contain(&listed, &key) {
                continue;
            }
            // `device[name]:option` is the current spelling; `device:name:option`
            // is what Hyprland took before per-device blocks got a `name` field.
            if self.keyword(&format!("device[{}]:output", key), output).await
                || self.keyword(&format!("device:{}:output", key), output).await
            {
                info!("Mapped '{}' to output {}", name, output);
                mapped += 1;
            }
        }
        mapped
    }

    /// Retry `map_devices` until every requested device is listed and accepted,
    /// or `attempts` are exhausted.
    async fn map_devices_with_retry(
        &self,
        device_names: &[&str],
        output: &str,
        attempts: usize,
        retry_interval: Duration,
    ) -> usize {
        let mut mapped = 0;
        for attempt in 0..attempts.max(1) {
            if attempt > 0 {
                tokio::time::sleep(retry_interval).await;
            }
            mapped = self.map_devices(device_names, output).await;
            if mapped >= device_names.len() {
                return mapped;
            }
        }
        mapped
    }
}

fn is_ok_reply(reply: &str) -> bool {
    let trimmed = reply.trim();
    !trimmed.is_empty() && trimmed.lines().all(|line| line.trim() == "ok")
}

/// Whether `hyprctl -j devices` JSON lists an input device named `key`.
fn devices_contain(json: &str, key: &str) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else {
        return false;
    };
    fn has_name(val: &serde_json::Value, key: &str) -> bool {
        match val {
            serde_json::Value::Object(map) => {
                if map.get("name").and_then(|n| n.as_str()) == Some(key) {
                    return true;
                }
                map.values().any(|child| has_name(child, key))
            }
            serde_json::Value::Array(arr) => arr.iter().any(|child| has_name(child, key)),
            _ => false,
        }
    }
    has_name(&v, key)
}

async fn keyword(key: &str, value: &str) -> bool {
    let Some(client) = HyprClient::live() else {
        return false;
    };
    client.keyword(key, value).await
}

/// Whether a line from Hyprland's `.socket2.sock` IPC event stream indicates a
/// monitor topology change or config reload that may require re-binding input
/// devices or recomputing the pointer layout area.
fn is_relevant_event(line: &str) -> bool {
    matches!(
        line.split_once(">>").map(|(ev, _)| ev),
        Some(
            "monitoradded"
                | "monitoraddedv2"
                | "monitorremoved"
                | "monitorremovedv2"
                | "configreloaded"
        )
    )
}

fn event_socket_path(sig: &str) -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var("XDG_RUNTIME_DIR").ok()?);
    Some(dir.join("hypr").join(sig).join(".socket2.sock"))
}

/// Read Hyprland IPC events from `socket_path` and notify `tx` whenever a
/// monitor add/remove or config reload arrives.
async fn pump_event_socket(socket_path: &Path, tx: &tokio::sync::watch::Sender<()>) -> std::io::Result<()> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let stream = tokio::net::UnixStream::connect(socket_path).await?;
    let mut lines = BufReader::new(stream).lines();
    while let Some(line) = lines.next_line().await? {
        if is_relevant_event(&line) {
            let _ = tx.send(());
        }
    }
    Ok(())
}

/// Subscribe to Hyprland monitor-topology and config-reload events on
/// `.socket2.sock`. Returns `None` outside Hyprland.
pub fn output_changes() -> Option<tokio::sync::watch::Receiver<()>> {
    static WATCHER: std::sync::OnceLock<Option<tokio::sync::watch::Receiver<()>>> =
        std::sync::OnceLock::new();
    if !active() {
        return None;
    }
    WATCHER
        .get_or_init(|| {
            let sig = instance()?;
            let _ = event_socket_path(&sig)?;
            let (tx, rx) = tokio::sync::watch::channel(());
            tokio::spawn(async move {
                loop {
                    let Some(sig) = instance() else {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        continue;
                    };
                    let Some(path) = event_socket_path(&sig) else {
                        return;
                    };
                    if let Err(e) = pump_event_socket(&path, &tx).await {
                        warn!("Hyprland event socket ({}) ended: {}", path.display(), e);
                    }
                    if tx.is_closed() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            });
            Some(rx)
        })
        .clone()
}

/// The Lua-config spelling of the keywords this module issues, if it has one.
fn lua_rule(key: &str, value: &str) -> Option<String> {
    let q = |s: &str| {
        format!(
            "\"{}\"",
            s.replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n")
                .replace('\r', "\\r")
        )
    };
    if key == "monitor" {
        let parts: Vec<&str> = value.split(',').map(str::trim).collect();
        return match parts.as_slice() {
            [name, "disable"] => Some(format!("hl.monitor({{ output = {}, disabled = true }})", q(name))),
            [name, mode, pos, scale] => {
                let scale = scale.parse::<f64>().ok().filter(|s| s.is_finite())?;
                Some(format!(
                    "hl.monitor({{ output = {}, mode = {}, position = {}, scale = {} }})",
                    q(name), q(mode), q(pos), scale
                ))
            }
            _ => None,
        };
    }
    let dev = key.strip_prefix("device[")?.strip_suffix("]:output")?;
    Some(format!("hl.device({{ name = {}, output = {} }})", q(dev), q(value)))
}

#[derive(Debug, Clone)]
pub struct Monitor {
    pub name: String,
    pub x: f64,
    pub y: f64,
    /// Current mode in pixels; 0x0 while Hyprland has not switched it on.
    pub width: f64,
    pub height: f64,
    pub scale: f64,
    /// Hyprland transform enum (0..=7); odd values are 90°/270° rotations.
    pub transform: u8,
    pub disabled: bool,
    pub focused: bool,
    /// Largest advertised mode, e.g. 3000x2120 from "3000x2120@60.00Hz".
    pub best_mode: Option<(u32, u32)>,
}

impl Monitor {
    pub fn is_on(&self) -> bool {
        !self.disabled && self.width > 0.0 && self.height > 0.0
    }
    /// The box this monitor covers on the desktop, in layout coordinates.
    pub fn logical(&self) -> (f64, f64, f64, f64) {
        let s = self.scale.max(0.01);
        let (w, h) = if self.transform % 2 == 1 {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        };
        (self.x, self.y, w / s, h / s)
    }
}

/// Every monitor Hyprland knows, including the ones it left off.
pub async fn monitors() -> Option<Vec<Monitor>> {
    HyprClient::live()?.monitors().await
}

fn parse_monitors(json: &str) -> Option<Vec<Monitor>> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let f = |m: &serde_json::Value, k: &str| m.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0);
    Some(
        v.as_array()?
            .iter()
            .map(|m| Monitor {
                name: m.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                x: f(m, "x"),
                y: f(m, "y"),
                width: f(m, "width"),
                height: f(m, "height"),
                scale: f(m, "scale"),
                transform: m.get("transform").and_then(|v| v.as_u64()).unwrap_or(0) as u8,
                disabled: m.get("disabled").and_then(|v| v.as_bool()).unwrap_or(false),
                focused: m.get("focused").and_then(|v| v.as_bool()).unwrap_or(false),
                best_mode: m
                    .get("availableModes")
                    .and_then(|v| v.as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(|s| {
                        let (w, rest) = s.as_str()?.split_once('x')?;
                        let h = rest.split('@').next()?;
                        Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?))
                    })
                    .max_by_key(|(w, h)| w * h),
            })
            .collect(),
    )
}

/// An integer scale, so the logical size is whole and Hyprland has nothing
/// to round: 2 for a tablet-class panel (its desktop is still at least 1280
/// wide), 1 otherwise. Fractional scaling is left to a rule of the user's.
fn scale_for(w: u32, h: u32) -> u32 {
    if w.is_multiple_of(2) && h.is_multiple_of(2) && w / 2 >= 1280 {
        2
    } else {
        1
    }
}

/// Switch one of `names` on if Hyprland left it off, placed on the requested
/// side of the other screens. Called on every pass of the capture loop, so it
/// does nothing at all while the output is already on.
pub async fn enable_output(names: &[String], position: crate::config::Position) {
    // The output shows up a moment after the helper connects, and Hyprland
    // may still be applying a rule of its own to it — so give it a second
    // before deciding it was left off.
    let mut seen_off = 0;
    for attempt in 0..15 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        let Some(all) = monitors().await else { continue };
        let Some(mon) = all.iter().find(|m| names.contains(&m.name)) else {
            continue;
        };
        if mon.is_on() {
            return;
        }
        seen_off += 1;
        if seen_off < 5 {
            continue;
        }

        let side = match position {
            crate::config::Position::Right => "auto-right",
            crate::config::Position::Left => "auto-left",
            crate::config::Position::Above => "auto-up",
            crate::config::Position::Below => "auto-down",
        };
        let scale = mon.best_mode.map(|(w, h)| scale_for(w, h)).unwrap_or(1);
        info!("Hyprland left {} off — switching it on", mon.name);
        keyword("monitor", &format!("{},preferred,{},{}", mon.name, side, scale)).await;

        for _ in 0..10 {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let on = monitors()
                .await
                .and_then(|all| all.into_iter().find(|m| m.name == mon.name))
                .is_some_and(|m| m.is_on());
            if on {
                return;
            }
        }
        let (w, h) = mon.best_mode.unwrap_or((1920, 1200));
        warn!(
            "Hyprland did not switch {} on. By hand, at half resolution: \
             hyprctl keyword monitor {},{}x{}@60,{},1",
            mon.name, mon.name, w / 2, h / 2, side
        );
        return;
    }
    warn!("The virtual output did not appear in `hyprctl monitors` within 3s");
}

/// Switch the output off so Hyprland moves its workspaces back to the real
/// screens. The rule replaces ours, and the next `enable_output` replaces it.
pub async fn disable_output(names: &[String]) {
    let Some(all) = monitors().await else { return };
    // Headless outputs belong to hypr_helper, which removes them when it exits.
    // Disabling one here first leaves Hyprland unable to remove it, and a
    // monitor-profile daemon can switch it back on as a phantom screen.
    for mon in all.iter().filter(|m| {
        names.contains(&m.name)
            && m.is_on()
            && !m.name.starts_with(crate::vdisplay::HEADLESS_OUTPUT_PREFIX)
    }) {
        info!("Disabling Hyprland output {}", mon.name);
        keyword("monitor", &format!("{},disable", mon.name)).await;
    }
}

/// Wait until one of `names` is switched on AND the enabled monitor layout
/// settles (stops changing mode/position/scale), waiting up to `timeout`.
pub async fn wait_on_settled(names: &[String], timeout: Duration) -> Option<SettledOutput> {
    let client = HyprClient::live()?;
    client
        .wait_on_settled(names, SettleConfig::for_wait(timeout))
        .await
}

/// The screen the user is looking at, for graphics-tablet mode: the focused
/// monitor unless it is one of ours, else the first real one that is on.
pub async fn primary_output(ours: &[String]) -> Option<SettledOutput> {
    let all = monitors().await?;
    let name = {
        let real: Vec<&Monitor> = all
            .iter()
            .filter(|m| m.is_on() && !ours.contains(&m.name))
            .collect();
        real.iter()
            .find(|m| m.focused)
            .or_else(|| real.first())
            .map(|m| m.name.clone())?
    };
    let layout = layout_snapshot(&all);
    Some(SettledOutput {
        name,
        monitors: all,
        layout,
    })
}

/// Hyprland's name for an input device: lower case, spaces as dashes, which is
/// what `hyprctl devices` prints and what `device[...]` has to match.
fn device_key(name: &str) -> String {
    name.replace([' ', '\n'], "-").to_lowercase()
}

/// Pin each named device to `output`, retrying until Hyprland lists and
/// accepts every device or the retry budget expires.
pub async fn map_devices_with_retry(device_names: &[&str], output: &str) -> usize {
    let Some(client) = HyprClient::live() else {
        return 0;
    };
    client
        .map_devices_with_retry(
            device_names,
            output,
            DEFAULT_DEVICE_RETRY_ATTEMPTS,
            DEFAULT_DEVICE_RETRY_INTERVAL,
        )
        .await
}

/// Where `output` sits on the desktop, as fractions of the whole layout's
/// bounding box: (x, y, width, height), computed from an already-fetched
/// monitor list.
pub fn output_area_from_monitors(all: &[Monitor], output: &str) -> Option<(f64, f64, f64, f64)> {
    let on: Vec<(f64, f64, f64, f64)> = all.iter().filter(|m| m.is_on()).map(Monitor::logical).collect();
    let (x, y, w, h) = all.iter().find(|m| m.name == output && m.is_on())?.logical();
    let min_x = on.iter().map(|b| b.0).fold(f64::INFINITY, f64::min);
    let min_y = on.iter().map(|b| b.1).fold(f64::INFINITY, f64::min);
    let max_x = on.iter().map(|b| b.0 + b.2).fold(f64::NEG_INFINITY, f64::max);
    let max_y = on.iter().map(|b| b.1 + b.3).fold(f64::NEG_INFINITY, f64::max);
    let (tw, th) = (max_x - min_x, max_y - min_y);
    (tw > 0.0 && th > 0.0).then(|| ((x - min_x) / tw, (y - min_y) / th, w / tw, h / th))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn make_fake_hyprctl(name: &str, body: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "uscreen-hyprctl-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("hyprctl");
        std::fs::write(&script, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        (dir, script)
    }

    #[test]
    fn keywords_have_lua_spellings() {
        assert_eq!(
            lua_rule("monitor", "USCREEN-1,preferred,auto-right,2").unwrap(),
            r#"hl.monitor({ output = "USCREEN-1", mode = "preferred", position = "auto-right", scale = 2 })"#
        );
        assert_eq!(lua_rule("monitor", "DVI-I-1,disable").unwrap(), r#"hl.monitor({ output = "DVI-I-1", disabled = true })"#);
        assert_eq!(
            lua_rule("device[uscreen-pen]:output", "USCREEN-1").unwrap(),
            r#"hl.device({ name = "uscreen-pen", output = "USCREEN-1" })"#
        );
        assert!(lua_rule("device:uscreen-pen:output", "x").is_none());
        assert!(lua_rule("monitor", "USCREEN-1,preferred,auto-right,NaN").is_none());
        assert!(lua_rule("monitor", "USCREEN-1,preferred,auto-right,inf").is_none());
    }

    #[test]
    fn device_keys_match_hyprctl_devices() {
        assert_eq!(device_key("UScreen Pen"), "uscreen-pen");
        assert_eq!(device_key("UScreen Touch 2"), "uscreen-touch-2");
    }

    #[test]
    fn devices_json_matches_nested_and_direct_device_names() {
        let json = r#"{
          "mice": [{"name": "uscreen-pointer"}],
          "touch": [{"name": "uscreen-touch"}],
          "tablets": [
            {"type": "tabletTool", "belongsTo": {"name": "uscreen-pen"}}
          ],
          "keyboards": [{"layout": "uscreen-pen-layout", "name": "at-translated-set-2-keyboard"}]
        }"#;
        assert!(devices_contain(json, "uscreen-touch"));
        assert!(devices_contain(json, "uscreen-pen"));
        assert!(!devices_contain(json, "uscreen-pen-layout"));
        assert!(!devices_contain(json, "uscreen-pen-2"));
        assert!(!devices_contain("not json", "uscreen-pen"));
    }

    #[test]
    fn reads_an_output_hyprland_left_off() {
        // Shaped like #19: the laptop panel on, the EVDI output listed with
        // its mode but at 0x0.
        let json = r#"[
          {"id":0,"name":"eDP-1","width":1920,"height":1080,"refreshRate":60.0,
           "x":0,"y":0,"scale":1.6,"focused":true,"disabled":false,
           "availableModes":["1920x1080@60.00Hz"]},
          {"id":1,"name":"DVI-I-2","width":0,"height":0,"refreshRate":60.0,
           "x":0,"y":0,"scale":1.0,"focused":false,"disabled":true,
           "availableModes":["3000x2120@60.00Hz"]}
        ]"#;
        let m = parse_monitors(json).unwrap();
        assert!(m[0].is_on());
        assert!(!m[1].is_on());
        assert_eq!(m[1].best_mode, Some((3000, 2120)));
        assert_eq!(m[0].logical(), (0.0, 0.0, 1200.0, 675.0));
    }

    #[test]
    fn output_area_handles_negative_coordinates_and_rotation() {
        // Laptop eDP-1 at (0,0) 1920x1080@1x, tablet USCREEN-1 below at (-380,1080) 2960x1848@2x
        // -> logical tablet box is (-380, 1080, 1480, 924).
        // Bounding box: x in [-380, 1920] (tw=2300), y in [0, 2004] (th=2004).
        let json = r#"[
          {"name":"eDP-1","width":1920,"height":1080,"x":0,"y":0,"scale":1.0,"transform":0,"disabled":false,"focused":true},
          {"name":"USCREEN-1","width":2960,"height":1848,"x":-380,"y":1080,"scale":2.0,"transform":0,"disabled":false,"focused":false}
        ]"#;
        let mons = parse_monitors(json).unwrap();
        let (x, y, w, h) = output_area_from_monitors(&mons, "USCREEN-1").unwrap();
        assert!(x.abs() < 1e-6);
        assert!((y - 1080.0 / 2004.0).abs() < 1e-6);
        assert!((w - 1480.0 / 2300.0).abs() < 1e-6);
        assert!((h - 924.0 / 2004.0).abs() < 1e-6);

        // 90-degree rotated monitor swaps logical width and height.
        let rotated = parse_monitors(
            r#"[{"name":"USCREEN-1","width":2960,"height":1848,"x":0,"y":0,"scale":2.0,"transform":1,"disabled":false,"focused":false}]"#,
        )
        .unwrap();
        assert_eq!(rotated[0].logical(), (0.0, 0.0, 924.0, 1480.0));
    }

    #[test]
    fn scale_is_whole_and_tablet_sized() {
        assert_eq!(scale_for(3000, 2120), 2);
        assert_eq!(scale_for(2960, 1848), 2);
        assert_eq!(scale_for(1920, 1200), 1);
        assert_eq!(scale_for(2561, 1600), 1);
    }

    #[test]
    fn relevant_ipc_events_match_monitor_and_reload_events() {
        assert!(is_relevant_event("monitoradded>>USCREEN-1"));
        assert!(is_relevant_event("monitoraddedv2>>1,USCREEN-1,Headless"));
        assert!(is_relevant_event("monitorremoved>>USCREEN-1"));
        assert!(is_relevant_event("monitorremovedv2>>1,USCREEN-1,Headless"));
        assert!(is_relevant_event("configreloaded>>"));
        assert!(!is_relevant_event("activewindow>>kitty,shell"));
        assert!(!is_relevant_event("workspace>>2"));
    }

    #[tokio::test]
    async fn map_devices_falls_back_from_keyword_to_lua_eval_and_retries() {
        let (dir, script) = make_fake_hyprctl(
            "lua-fallback",
            r#"
log="$0.log"
state="$0.devices_polls"
printf '%s\n' "$*" >> "$log"
if [ "$1" = "-j" ] && [ "$2" = "devices" ]; then
    n=$(cat "$state" 2>/dev/null || echo 0)
    n=$((n + 1))
    echo "$n" > "$state"
    if [ "$n" -eq 1 ]; then
        echo '{"touch":[{"name":"uscreen-touch"}],"tablets":[]}'
    else
        echo '{"touch":[{"name":"uscreen-touch"}],"tablets":[{"name":"uscreen-pen"}]}'
    fi
    exit 0
fi
if [ "$1" = "keyword" ]; then
    echo "keyword is not supported with lua config"
    exit 1
fi
if [ "$1" = "eval" ]; then
    echo "ok"
    exit 0
fi
exit 1
"#,
        );

        let client = HyprClient::new(&script, "test-sig", Duration::from_secs(1));
        let mapped = client
            .map_devices_with_retry(
                &["UScreen Touch", "UScreen Pen"],
                "USCREEN-1",
                5,
                Duration::from_millis(10),
            )
            .await;
        assert_eq!(mapped, 2);

        let log = std::fs::read_to_string(dir.join("hyprctl.log")).unwrap();
        assert!(log.contains("keyword device[uscreen-touch]:output USCREEN-1"));
        assert!(log.contains(
            r#"eval hl.device({ name = "uscreen-touch", output = "USCREEN-1" })"#
        ));
        assert!(log.contains("keyword device[uscreen-pen]:output USCREEN-1"));
        assert!(log.contains(
            r#"eval hl.device({ name = "uscreen-pen", output = "USCREEN-1" })"#
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn map_devices_uses_keyword_directly_when_hyprland_accepts_it() {
        let (dir, script) = make_fake_hyprctl(
            "classic-keyword",
            r#"
log="$0.log"
printf '%s\n' "$*" >> "$log"
if [ "$1" = "-j" ] && [ "$2" = "devices" ]; then
    echo '{"touch":[{"name":"uscreen-touch"}],"tablets":[{"name":"uscreen-pen"}]}'
    exit 0
fi
if [ "$1" = "keyword" ]; then
    echo "ok"
    exit 0
fi
exit 1
"#,
        );

        let client = HyprClient::new(&script, "test-sig", Duration::from_secs(1));
        let mapped = client
            .map_devices(&["UScreen Touch", "UScreen Pen"], "USCREEN-1")
            .await;
        assert_eq!(mapped, 2);

        let log = std::fs::read_to_string(dir.join("hyprctl.log")).unwrap();
        assert!(log.contains("keyword device[uscreen-touch]:output USCREEN-1"));
        assert!(log.contains("keyword device[uscreen-pen]:output USCREEN-1"));
        assert!(!log.contains("eval "), "must not invoke eval when keyword succeeded");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn wait_on_settled_waits_for_repositioning_to_stop() {
        // Simulate:
        // poll 1: only eDP-1
        // poll 2: USCREEN-1 appears at 1920x1080 @ 2720,0 (default headless)
        // poll 3: hypr_helper applies 2960x1848 @ 2720,0
        // poll 4..6: external profile manager moves USCREEN-1 to -380,1080 and stabilizes
        let (dir, script) = make_fake_hyprctl(
            "settle",
            r#"
state="$0.polls"
n=$(cat "$state" 2>/dev/null || echo 0)
n=$((n + 1))
echo "$n" > "$state"
if [ "$n" -eq 1 ]; then
    echo '[{"name":"eDP-1","width":1920,"height":1080,"x":0,"y":0,"scale":1.0,"disabled":false,"focused":true}]'
elif [ "$n" -eq 2 ]; then
    echo '[{"name":"eDP-1","width":1920,"height":1080,"x":0,"y":0,"scale":1.0,"disabled":false,"focused":true},{"name":"USCREEN-1","width":1920,"height":1080,"x":2720,"y":0,"scale":1.0,"disabled":false,"focused":false}]'
elif [ "$n" -eq 3 ]; then
    echo '[{"name":"eDP-1","width":1920,"height":1080,"x":0,"y":0,"scale":1.0,"disabled":false,"focused":true},{"name":"USCREEN-1","width":2960,"height":1848,"x":2720,"y":0,"scale":2.0,"disabled":false,"focused":false}]'
else
    echo '[{"name":"eDP-1","width":1920,"height":1080,"x":0,"y":0,"scale":1.0,"disabled":false,"focused":true},{"name":"USCREEN-1","width":2960,"height":1848,"x":-380,"y":1080,"scale":2.0,"disabled":false,"focused":false}]'
fi
"#,
        );

        let client = HyprClient::new(&script, "test-sig", Duration::from_secs(1));
        let settled = client
            .wait_on_settled(
                &["USCREEN-1".to_string()],
                SettleConfig {
                    wait_timeout: Duration::from_secs(2),
                    settle_timeout: Duration::from_secs(1),
                    poll_interval: Duration::from_millis(10),
                    stable_polls: 3,
                },
            )
            .await
            .expect("should settle on USCREEN-1");
        assert_eq!(settled.name, "USCREEN-1");
        let mon = settled
            .monitors
            .iter()
            .find(|m| m.name == "USCREEN-1")
            .unwrap();
        assert_eq!((mon.x as i64, mon.y as i64), (-380, 1080));
        assert_eq!((mon.width as i64, mon.height as i64), (2960, 1848));
        let polls: usize = std::fs::read_to_string(dir.join("hyprctl.polls"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(polls, 6, "should wait for 3 identical polls after moving");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn wait_on_settled_binds_after_settle_timeout_if_layout_keeps_moving() {
        let (dir, script) = make_fake_hyprctl(
            "settle-timeout",
            r#"
state="$0.polls"
n=$(cat "$state" 2>/dev/null || echo 0)
n=$((n + 1))
echo "$n" > "$state"
printf '[{"name":"eDP-1","width":1920,"height":1080,"x":0,"y":0,"scale":1.0,"disabled":false,"focused":true},{"name":"USCREEN-1","width":2960,"height":1848,"x":%d,"y":0,"scale":2.0,"disabled":false,"focused":false}]\n' "$((2000 + n))"
"#,
        );

        let client = HyprClient::new(&script, "test-sig", Duration::from_secs(1));
        let settled = client
            .wait_on_settled(
                &["USCREEN-1".to_string()],
                SettleConfig {
                    wait_timeout: Duration::from_secs(2),
                    settle_timeout: Duration::from_millis(80),
                    poll_interval: Duration::from_millis(10),
                    stable_polls: 3,
                },
            )
            .await
            .expect("should still return output once settle_timeout expires");
        assert_eq!(settled.name, "USCREEN-1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn hyprctl_enforces_call_timeout_without_hanging() {
        let (dir, script) = make_fake_hyprctl("timeout", "sleep 5\necho ok\n");
        let client = HyprClient::new(&script, "test-sig", Duration::from_millis(80));
        let started = tokio::time::Instant::now();
        assert!(client.run_raw(&["-j", "monitors", "all"]).await.is_none());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "timed-out hyprctl must return promptly"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn event_socket_notifies_on_monitor_and_reload_events() {
        use tokio::io::AsyncWriteExt;
        let dir = std::env::temp_dir().join(format!(
            "uscreen-hypr-sock-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join(".socket2.sock");
        let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
        let (tx, mut rx) = tokio::sync::watch::channel(());
        let pump_path = sock_path.clone();
        let pump = tokio::spawn(async move {
            let _ = pump_event_socket(&pump_path, &tx).await;
        });

        let (mut server, _) = listener.accept().await.unwrap();
        server.write_all(b"activewindow>>foo,bar\n").await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!rx.has_changed().unwrap());

        server.write_all(b"configreloaded>>\n").await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), rx.changed())
            .await
            .unwrap()
            .unwrap();
        drop(server);
        let _ = pump.await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
