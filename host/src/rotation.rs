//! Turn the tablet's screen as the tablet turns, the way its own setting says.
//!
//! The app only ever shows landscape, flipping itself between landscape and
//! reverse landscape. Held in portrait, the desktop on it lies on its side.
//! This turns the virtual output on the desktop instead, so the desktop
//! stands up on the tablet:
//!
//! - auto-rotate on: it follows how the tablet is held (the orientation
//!   sensor's proposal, `mProposedRotation`);
//! - auto-rotate off: it stays at the rotation chosen on the tablet.
//!
//! Everything is read over the same adb connection the daemon already drives
//! the tablet through, so it works the same over USB and Wi-Fi. Only the part
//! the app does not already do is turned: the picture is drawn at the
//! tablet's current rotation (`mCurrentRotation`), which already includes the
//! app's own flip.
//!
//! GNOME only for now (Mutter's `ApplyMonitorsConfig`, see `gnome.rs`); on
//! other desktops this says so once and does nothing.

use std::time::Duration;

use tokio::sync::watch;
use tracing::{debug, info};

/// How often the tablet is asked how it is held.
const POLL: Duration = Duration::from_secs(2);

/// A position must be read this many times in a row before the screen turns,
/// so that it does not flip back and forth while the tablet is handled.
const STABLE_POLLS: u32 = 2;

/// The desktop is asked again after this long even if nothing moved: it falls
/// back to its saved layout when the virtual output is created again.
const RECHECK: Duration = Duration::from_secs(30);

/// One `adb shell` for everything. `dumpsys` complains on stderr when `grep`
/// stops reading early, and `app_query` refuses any stderr.
const QUERY: &str = "settings get system accelerometer_rotation; \
    settings get system user_rotation; \
    dumpsys window 2>/dev/null | grep -m2 -E 'mProposedRotation|mCurrentRotation'";

/// What the tablet said, as Android `Surface.ROTATION_*` quarter turns (0..3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading {
    /// The rotation the screen should match, per the tablet's setting. `None`
    /// when unknown, e.g. lying flat with auto-rotate on.
    pub wanted: Option<u8>,
    /// The rotation the tablet draws at now.
    pub shown: Option<u8>,
}

fn rotation_after(text: &str, key: &str) -> Option<u8> {
    let rest = &text[text.find(key)? + key.len()..];
    let degrees: u32 = rest
        .strip_prefix("ROTATION_")?
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    (degrees.is_multiple_of(90) && degrees < 360).then_some((degrees / 90) as u8)
}

pub fn parse(out: &str) -> Reading {
    let mut lines = out.lines().map(str::trim);
    let auto = lines.next().unwrap_or("");
    let user = lines.next().unwrap_or("");
    let wanted = if auto == "0" {
        user.parse::<u8>().ok().filter(|r| *r < 4)
    } else {
        rotation_after(out, "mProposedRotation=")
    };
    Reading { wanted, shown: rotation_after(out, "mCurrentRotation=") }
}

/// Mutter transform (`0` normal, `1` 90°, `2` 180°, `3` 270°) that makes the
/// desktop upright on the tablet. Android counts quarter turns the other way
/// round from Mutter, hence `shown - wanted`. Checked on a Galaxy Tab S8 in
/// all four positions, with the app flipped either way.
pub fn transform(wanted: u8, shown: u8) -> u32 {
    u32::from((shown + 4 - wanted % 4) % 4)
}

/// A value that only counts once it has been read the same `needed` times.
struct Steady {
    needed: u32,
    candidate: Option<u32>,
    count: u32,
}

impl Steady {
    fn new(needed: u32) -> Self {
        Self { needed, candidate: None, count: 0 }
    }

    fn feed(&mut self, value: u32) -> Option<u32> {
        if self.candidate == Some(value) {
            self.count += 1;
        } else {
            self.candidate = Some(value);
            self.count = 1;
        }
        (self.count >= self.needed).then_some(value)
    }
}

/// How the current tablet is held, as last read from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Orientation {
    /// The adb serial it was read through.
    pub serial: String,
    pub reading: Reading,
}

/// Ask the tablet `serial_rx` names how it is held, every `POLL`, and publish
/// each reading: one `adb shell` feeds both the screen and the webcams.
/// `None` while no tablet is connected.
pub async fn watch(
    mut serial_rx: watch::Receiver<Option<String>>,
    mut shutdown_rx: watch::Receiver<bool>,
    tx: watch::Sender<Option<Orientation>>,
) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(POLL) => {}
            changed = serial_rx.changed() => if changed.is_err() { return },
            _ = shutdown_rx.changed() => return,
        }
        let Some(serial) = serial_rx.borrow().clone() else {
            tx.send_if_modified(|o| o.take().is_some());
            continue;
        };
        let Some((0, out)) = crate::app_query(&serial, &[QUERY]).await else { continue };
        let reading = parse(&out);
        debug!("Tablet rotation: {:?}", reading);
        tx.send_replace(Some(Orientation { serial, reading }));
    }
}

/// Keep the first tablet's output (`instance` 0) upright as it turns.
pub async fn follow_screen(mut orientation_rx: watch::Receiver<Option<Orientation>>) {
    if !crate::gnome::active() {
        info!("Following the tablet's rotation needs GNOME on Wayland for now — the screen stays landscape");
        return;
    }
    let mut steady = Steady::new(STABLE_POLLS);
    let mut applied: Option<u32> = None;
    let mut serial: Option<String> = None;
    let mut checked_at = tokio::time::Instant::now();
    while orientation_rx.changed().await.is_ok() {
        let Some(o) = orientation_rx.borrow_and_update().clone() else { continue };
        if serial.as_ref() != Some(&o.serial) {
            // A new tablet, or the same one over another transport: its
            // output may have been rebuilt, so ask the desktop again.
            serial = Some(o.serial.clone());
            steady = Steady::new(STABLE_POLLS);
            applied = None;
        }
        let (Some(wanted), Some(shown)) = (o.reading.wanted, o.reading.shown) else { continue };
        let Some(transform) = steady.feed(transform(wanted, shown)) else { continue };
        if applied == Some(transform) && checked_at.elapsed() < RECHECK {
            continue;
        }
        checked_at = tokio::time::Instant::now();
        if crate::gnome::turn_output(0, transform).await.is_some() {
            applied = Some(transform);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Positions of a Galaxy Tab S8 (natural orientation landscape): A camera
    // on top = 1, B portrait camera on the left = 2, C camera at the bottom =
    // 3, D portrait camera on the right = 0. The app shows 1 or 3.

    fn out(auto: &str, user: &str, proposed: &str, current: &str) -> String {
        format!(
            "{auto}\n{user}\n      mCurrentRotation=ROTATION_{current}\n        mProposedRotation=ROTATION_{proposed}\n"
        )
    }

    #[test]
    fn auto_rotate_follows_the_sensor() {
        let r = parse(&out("1", "1", "180", "270"));
        assert_eq!(r, Reading { wanted: Some(2), shown: Some(3) });
    }

    #[test]
    fn locked_rotation_stays_where_it_was_chosen() {
        let r = parse(&out("0", "1", "180", "90"));
        assert_eq!(r.wanted, Some(1));
    }

    #[test]
    fn lying_flat_is_no_reading() {
        let r = parse("1\n1\n  mCurrentRotation=ROTATION_90\n  mProposedRotation=-1\n");
        assert_eq!(r, Reading { wanted: None, shown: Some(1) });
    }

    #[test]
    fn nothing_readable_is_no_reading() {
        assert_eq!(parse(""), Reading { wanted: None, shown: None });
        assert_eq!(parse(&out("0", "null", "180", "90")).wanted, None);
    }

    #[test]
    fn landscape_needs_no_turn_whichever_way_the_app_flipped() {
        assert_eq!(transform(1, 1), 0); // A
        assert_eq!(transform(3, 3), 0); // C: the app already flipped it
    }

    #[test]
    fn portrait_checked_on_the_tablet() {
        // B with the app in reverse landscape: 90° was upright, 270° was not.
        assert_eq!(transform(2, 3), 1);
    }

    #[test]
    fn portrait_follows_the_side_the_app_flipped_to() {
        assert_eq!(transform(2, 1), 3);
        assert_eq!(transform(0, 1), 1);
        assert_eq!(transform(0, 3), 3);
    }

    #[test]
    fn steady_needs_the_same_value_twice() {
        let mut s = Steady::new(2);
        assert_eq!(s.feed(1), None);
        assert_eq!(s.feed(1), Some(1));
        assert_eq!(s.feed(3), None);
        assert_eq!(s.feed(1), None);
    }
}
