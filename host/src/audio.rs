//! The computer's sound on the tablet (`audio`, off by default).
//!
//! PipeWire's Roc sink sends the sound over the network, and the Roc Droid
//! app on the tablet, set to receive, plays it. The sink shows up next to the
//! other outputs as "Tablet (UScreen)"; nothing is rerouted, the user picks
//! it like any other output.
//!
//! The sink lives in a PipeWire client process of our own instead of in the
//! session's PipeWire. That way it can come and go with the tablet without
//! touching the user's PipeWire configuration, and it is gone the moment that
//! process is: with no tablet there is no dead output left to send sound into.
//!
//! Roc is UDP and `adb reverse` forwards TCP only, so the sound needs the
//! tablet's network address even while the picture goes over the cable. The
//! tablet is asked for it over adb each time it attaches, so a new address
//! from DHCP is picked up without touching the config; `wifi_address` is only
//! the fallback when the tablet cannot be asked.

use std::path::Path;
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tracing::{info, warn};

/// The ports Roc Droid listens on as a receiver.
const SOURCE_PORT: u16 = 10001;
const REPAIR_PORT: u16 = 10002;
const CONTROL_PORT: u16 = 10003;

/// A sink that dies sooner than this never worked (no Roc module, no
/// PipeWire session); one that ran longer lost its PipeWire and is retried.
const STARTED_AFTER: Duration = Duration::from_secs(3);
const RETRY_AFTER: Duration = Duration::from_secs(3);

/// The host part of `wifi_address` (`ip:port`). `None` when there is no
/// address, or when it holds anything that is not part of a host name or an
/// IP address: the value goes into a PipeWire config file.
pub fn tablet_host(wifi_address: &str) -> Option<&str> {
    let address = wifi_address.trim();
    let host = match address.strip_prefix('[') {
        // [v6]:port
        Some(rest) => rest.split_once(']')?.0,
        None => address.rsplit_once(':').map_or(address, |(host, _)| host),
    };
    let valid = !host.is_empty()
        && host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'));
    valid.then_some(host)
}

fn pipewire_conf(host: &str) -> String {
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
    {{ name = libpipewire-module-roc-sink
        args = {{
            remote.ip = "{host}"
            remote.source.port = {SOURCE_PORT}
            remote.repair.port = {REPAIR_PORT}
            remote.control.port = {CONTROL_PORT}
            fec.code = rs8m
            sink.name = "Tablet (UScreen)"
            sink.props = {{
                node.name = "uscreen-tablet"
                node.description = "Tablet (UScreen)"
            }}
        }}
    }}
]
"#
    )
}

fn start(conf: &Path, host: &str) -> Option<Child> {
    if let Err(e) = std::fs::write(conf, pipewire_conf(host)) {
        warn!("Sound on the tablet: cannot write {}: {}", conf.display(), e);
        return None;
    }
    match Command::new("pipewire").arg("-c").arg(conf).kill_on_drop(true).spawn() {
        Ok(child) => {
            info!("Sound on the tablet: output \"Tablet (UScreen)\" sends to {}", host);
            Some(child)
        }
        Err(e) => {
            warn!("Sound on the tablet: cannot run pipewire: {}", e);
            None
        }
    }
}

/// The tablet's address right now: asked over adb, else the host part of
/// `wifi_address`.
async fn resolve_host(serial: &str, fallback: Option<&str>) -> Option<String> {
    if let Some(ip) = crate::tablet_ip(serial).await {
        return Some(ip);
    }
    let host = fallback?;
    warn!("Sound on the tablet: could not ask {} for its address, using {} from wifi_address", serial, host);
    Some(host.to_owned())
}

/// Keep the output there exactly while the setting is on and a tablet is
/// attached. `on_rx` is the setting, switchable from the tray while running;
/// `serial_rx` names the attached tablet. `fallback` is the host part of
/// `wifi_address`.
pub async fn run(
    mut on_rx: watch::Receiver<bool>,
    mut serial_rx: watch::Receiver<Option<String>>,
    fallback: Option<String>,
) {
    let conf = crate::runtime::runtime_dir().join("audio.conf");
    let mut sink: Option<(Child, Instant)> = None;
    // Where the sound goes, looked up again whenever the tablet changes.
    let mut host: Option<String> = None;
    let mut host_stale = true;
    // Set when a start failed outright. Cleared by the next change of the
    // setting or of the tablet, so a broken setup is tried once per change
    // instead of every few seconds forever.
    let mut failed = false;
    loop {
        let on = *on_rx.borrow_and_update();
        let serial = serial_rx.borrow_and_update().clone();
        let Some(serial) = serial.filter(|_| on) else {
            if let Some((mut child, _)) = sink.take() {
                let _ = child.kill().await;
                info!("Sound on the tablet: output removed");
            }
            host_stale = true;
            tokio::select! {
                r = on_rx.changed() => if r.is_err() { break },
                r = serial_rx.changed() => if r.is_err() { break },
            }
            failed = false;
            continue;
        };
        if host_stale {
            host_stale = false;
            let new_host = resolve_host(&serial, fallback.as_deref()).await;
            if new_host != host {
                // The tablet came back with another address: send there.
                if let Some((mut child, _)) = sink.take() {
                    let _ = child.kill().await;
                }
                host = new_host;
            }
            if host.is_none() {
                warn!(
                    "Sound on the tablet: {} has no network address. Sound goes over Wi-Fi \
                     even with the cable in; connect the tablet to the same network.",
                    serial
                );
            }
        }
        if sink.is_none() && !failed {
            if let Some(h) = &host {
                sink = start(&conf, h).map(|child| (child, Instant::now()));
                failed = sink.is_none();
            }
        }
        tokio::select! {
            r = on_rx.changed() => {
                if r.is_err() { break; }
                failed = false;
            }
            r = serial_rx.changed() => {
                if r.is_err() { break; }
                failed = false;
                host_stale = true;
            }
            status = async { sink.as_mut().unwrap().0.wait().await }, if sink.is_some() => {
                let (_, started) = sink.take().unwrap();
                let status = status.map(|s| s.to_string()).unwrap_or_else(|e| e.to_string());
                if started.elapsed() < STARTED_AFTER {
                    warn!("Sound on the tablet: pipewire stopped at once ({}). `uscreen doctor` checks what it needs.", status);
                    failed = true;
                } else {
                    warn!("Sound on the tablet: pipewire stopped ({}), starting it again", status);
                    tokio::time::sleep(RETRY_AFTER).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_is_the_address_without_its_port() {
        assert_eq!(tablet_host("192.168.1.110:5555"), Some("192.168.1.110"));
        assert_eq!(tablet_host("tablet.lan:5555"), Some("tablet.lan"));
        assert_eq!(tablet_host("[fe80::1]:5555"), Some("fe80::1"));
        assert_eq!(tablet_host("192.168.1.110"), Some("192.168.1.110"));
    }

    #[test]
    fn no_host_without_an_address() {
        assert_eq!(tablet_host(""), None);
        assert_eq!(tablet_host(":5555"), None);
    }

    /// The host is written into a PipeWire config file.
    #[test]
    fn host_cannot_carry_config_syntax() {
        assert_eq!(tablet_host("1.2.3.4\" } evil = { \":5555"), None);
        assert_eq!(tablet_host("1.2.3.4\nremote.ip = 5.6.7.8:5555"), None);
    }
}
