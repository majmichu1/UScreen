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
//! from DHCP is picked up without touching the config.
//!
//! This is the one thing UScreen sends outside loopback: unencrypted, and
//! without the session token. So the address is only ever the tablet's own on
//! wlan0, never mobile data, a VPN or a configured one; without it there is
//! no sound.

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
/// How often a tablet without a Wi-Fi address is asked again.
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(10);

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
            info!("Sound on the tablet: output \"Tablet (UScreen)\" sends to {}, unencrypted", host);
            Some(child)
        }
        Err(e) => {
            warn!("Sound on the tablet: cannot run pipewire: {}", e);
            None
        }
    }
}

/// Keep the output there exactly while the setting is on and a tablet is
/// attached. `on_rx` is the setting, switchable from the tray while running;
/// `serial_rx` names the attached tablet. `no_wifi_tx` tells the tray that
/// there is no sound because the tablet has no Wi-Fi address.
pub async fn run(
    mut on_rx: watch::Receiver<bool>,
    mut serial_rx: watch::Receiver<Option<String>>,
    no_wifi_tx: watch::Sender<bool>,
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
            no_wifi_tx.send_if_modified(|no_wifi| std::mem::replace(no_wifi, false));
            tokio::select! {
                r = on_rx.changed() => if r.is_err() { break },
                r = serial_rx.changed() => if r.is_err() { break },
            }
            failed = false;
            continue;
        };
        if host_stale {
            host_stale = false;
            let new_host = crate::wlan_ip(&serial).await;
            if new_host != host {
                // The tablet came back with another address: send there.
                if let Some((mut child, _)) = sink.take() {
                    let _ = child.kill().await;
                }
                host = new_host;
            }
            let missing = host.is_none();
            let changed = no_wifi_tx
                .send_if_modified(|no_wifi| std::mem::replace(no_wifi, missing) != missing);
            if changed && missing {
                warn!(
                    "Sound on the tablet: no sound, {} has no Wi-Fi (wlan0) address. Sound goes \
                     over Wi-Fi even with the cable in; connect the tablet to the same network.",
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
            _ = tokio::time::sleep(ASK_AGAIN_AFTER), if host.is_none() => host_stale = true,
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
