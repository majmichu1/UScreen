//! Discovery of virtual displays (EVDI through sysfs, or Hyprland headless
//! outputs via `hypr_helper`) and backend selection.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};

/// DRM card indices backed by the EVDI driver, read from sysfs.
///
/// Matching on the connector name alone ("contains DVI") is not safe: a real
/// DVI monitor on a dock produces exactly the same name pattern, and acting on
/// it would enable/move the user's physical screen instead of ours.
pub fn evdi_cards() -> Vec<u32> {
    let mut cards = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/devices/platform") else {
        return cards;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("evdi.") {
            continue;
        }
        let Ok(drm) = std::fs::read_dir(entry.path().join("drm")) else {
            continue;
        };
        for card in drm.flatten() {
            if let Some(idx) = card
                .file_name()
                .to_str()
                .and_then(|n| n.strip_prefix("card"))
                .and_then(|n| n.parse::<u32>().ok())
            {
                cards.push(idx);
            }
        }
    }
    cards.sort_unstable();
    cards.dedup();
    cards
}

/// A DRM connector belonging to an EVDI card, e.g. `DVI-I-1`.
/// The name is exactly what KWin/kscreen-doctor calls the output.
pub struct EvdiConnector {
    pub name: String,
    pub card: u32,
    pub connected: bool,
    /// The EDID the kernel holds for this connector (ours, written by the
    /// helper); empty when it cannot be read. X11 names the same output
    /// differently (`DVI-I-1-1`), so this is what identifies it there.
    pub edid: Vec<u8>,
}

/// Enumerate the connectors of every EVDI card. Used to address the virtual
/// display unambiguously instead of guessing from the output name.
pub fn evdi_connectors() -> Vec<EvdiConnector> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return out;
    };
    let cards = evdi_cards();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else { continue };
        // Entries look like "card2-DVI-I-1"; the part after the dash is the
        // connector name the compositor uses.
        let Some((card_part, connector)) = name.split_once('-') else {
            continue;
        };
        let Some(idx) = card_part
            .strip_prefix("card")
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if !cards.contains(&idx) {
            continue;
        }
        let connected = std::fs::read_to_string(entry.path().join("status"))
            .map(|s| s.trim() == "connected")
            .unwrap_or(false);
        let edid = std::fs::read(entry.path().join("edid")).unwrap_or_default();
        out.push(EvdiConnector {
            name: connector.to_string(),
            card: idx,
            connected,
            edid,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Cards at and above this index are not DRM devices: they stand for
/// Hyprland headless outputs driven by `hypr_helper`, which reports them in
/// its `EVDI_CONNECTED` line so the rest of the daemon can stay card-based.
pub const HEADLESS_CARD_BASE: u32 = 1000;
/// Prefix of output names created by `hypr_helper` (`USCREEN-1`, ...).
pub const HEADLESS_OUTPUT_PREFIX: &str = "USCREEN-";
const HEADLESS_SLOTS: u32 = 4;

/// User preference for which virtual-display backend to use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum BackendPreference {
    /// Use Hyprland headless outputs when running under Hyprland with no EVDI
    /// cards and `hypr_helper` available; otherwise use EVDI.
    #[default]
    Auto,
    /// Always use the EVDI kernel-module backend.
    Evdi,
    /// Always use Hyprland headless outputs via `hypr_helper`.
    Headless,
}

impl BackendPreference {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "evdi" => Some(Self::Evdi),
            "headless" => Some(Self::Headless),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Evdi => "evdi",
            Self::Headless => "headless",
        }
    }
}

/// Concrete virtual-display backend selected for a daemon run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Backend {
    #[default]
    Evdi,
    Headless,
}

impl Backend {
    pub fn label(self) -> &'static str {
        match self {
            Self::Evdi => "evdi",
            Self::Headless => "headless",
        }
    }
}

/// Effective backend preference: CLI flag > `USCREEN_BACKEND` env > config file.
/// Empty or unrecognised values fall through to the next source, then `Auto`.
pub fn resolve_preference(
    cli: Option<BackendPreference>,
    env: Option<&str>,
    config: &str,
) -> BackendPreference {
    if let Some(pref) = cli {
        return pref;
    }
    if let Some(raw) = env.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(pref) = BackendPreference::parse(raw) {
            return pref;
        }
        tracing::warn!(
            "Unknown USCREEN_BACKEND {:?} — expected auto, evdi, or headless; ignoring",
            raw
        );
    }
    BackendPreference::parse(config).unwrap_or(BackendPreference::Auto)
}

/// Pick the active backend from the preference and host environment.
///
/// EVDI remains the default and fallback everywhere outside Hyprland, whenever
/// EVDI devices already exist, or when `hypr_helper` is not installed. Under
/// Hyprland with no EVDI devices (e.g. Secure Boot with kernel lockdown) and
/// `hypr_helper` present, `Auto` picks Hyprland headless outputs automatically.
pub fn resolve_backend(
    pref: BackendPreference,
    has_evdi_cards: bool,
    hyprland_active: bool,
    has_hypr_helper: bool,
) -> Backend {
    match pref {
        BackendPreference::Evdi => Backend::Evdi,
        BackendPreference::Headless => Backend::Headless,
        BackendPreference::Auto => {
            if !has_evdi_cards && hyprland_active && has_hypr_helper {
                Backend::Headless
            } else {
                Backend::Evdi
            }
        }
    }
}

// Selected backend for the running daemon (0 = unset, 1 = Evdi, 2 = Headless).
static ACTIVE_BACKEND: AtomicU8 = AtomicU8::new(0);

/// Record the backend chosen at daemon startup so modules querying output names
/// stay consistent with `--backend`, `USCREEN_BACKEND`, and `config.toml`.
pub fn set_active_backend(backend: Backend) {
    let val = match backend {
        Backend::Evdi => 1,
        Backend::Headless => 2,
    };
    ACTIVE_BACKEND.store(val, Ordering::Relaxed);
}

/// The backend active in this process. If `set_active_backend` has not been
/// called yet, resolves from `USCREEN_BACKEND` and host environment.
pub fn active_backend() -> Backend {
    match ACTIVE_BACKEND.load(Ordering::Relaxed) {
        1 => Backend::Evdi,
        2 => Backend::Headless,
        _ => {
            let env = std::env::var("USCREEN_BACKEND").ok();
            let pref = resolve_preference(None, env.as_deref(), "auto");
            resolve_backend(pref, !evdi_cards().is_empty(), crate::hyprland::active(), true)
        }
    }
}

pub fn is_headless_card(card: u32) -> bool {
    card >= HEADLESS_CARD_BASE
}

/// The virtual display "cards" available for `backend`: EVDI's, or one per
/// headless slot.
pub fn display_cards_for(backend: Backend) -> Vec<u32> {
    match backend {
        Backend::Headless => (0..HEADLESS_SLOTS).map(|i| HEADLESS_CARD_BASE + i).collect(),
        Backend::Evdi => evdi_cards(),
    }
}

/// The output name `hypr_helper` gives the headless output of `card`.
pub fn headless_name(card: u32) -> String {
    format!(
        "{}{}",
        HEADLESS_OUTPUT_PREFIX,
        card.saturating_sub(HEADLESS_CARD_BASE) + 1
    )
}

/// Compositor names of our virtual outputs for `backend`, optionally narrowed
/// to `card`: the EVDI connectors, or the headless outputs.
pub fn output_names_for(backend: Backend, card: Option<u32>) -> Vec<String> {
    match card {
        Some(c) if is_headless_card(c) => vec![headless_name(c)],
        None if backend == Backend::Headless => (0..HEADLESS_SLOTS)
            .map(|i| headless_name(HEADLESS_CARD_BASE + i))
            .collect(),
        _ => evdi_connectors()
            .into_iter()
            .filter(|c| card.is_none_or(|want| c.card == want))
            .map(|c| c.name)
            .collect(),
    }
}

/// Compositor names of our virtual outputs for the active backend.
pub fn output_names(card: Option<u32>) -> Vec<String> {
    output_names_for(active_backend(), card)
}

/// Locate `hypr_helper`, mirroring `find_helper`'s install-first search order:
/// an explicit `--helper` pointing at `hypr_helper`, then a sibling of the
/// resolved EVDI helper (covers `uscreen.service`'s `--helper .../evdi_helper`),
/// then next to the current binary, standard install paths, and a dev checkout.
pub fn find_hypr_helper(cli_helper: &Path, resolved_evdi: &Path) -> Option<PathBuf> {
    if cli_helper
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.contains("hypr_helper"))
        && cli_helper.exists()
    {
        return Some(cli_helper.canonicalize().unwrap_or_else(|_| cli_helper.to_path_buf()));
    }

    let home = std::env::var("HOME").unwrap_or_default();
    let mut candidates: Vec<PathBuf> = vec![resolved_evdi.with_file_name("hypr_helper")];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("hypr_helper"));
            if let Some(prefix) = dir.parent() {
                candidates.push(prefix.join("lib/uscreen/hypr_helper"));
                candidates.push(prefix.join("lib64/uscreen/hypr_helper"));
                candidates.push(prefix.join("libexec/uscreen/hypr_helper"));
            }
        }
    }
    candidates.extend(
        [
            format!("{}/.local/bin/hypr_helper", home),
            "/usr/lib/uscreen/hypr_helper".to_string(),
            "/usr/lib64/uscreen/hypr_helper".to_string(),
            "/usr/libexec/uscreen/hypr_helper".to_string(),
            "/usr/local/lib/uscreen/hypr_helper".to_string(),
            "host/hypr/hypr_helper".to_string(),
        ]
        .into_iter()
        .map(PathBuf::from),
    );
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent();
        for _ in 0..5 {
            if let Some(d) = dir {
                candidates.push(d.join("host").join("hypr").join("hypr_helper"));
                dir = d.parent();
            } else {
                break;
            }
        }
    }

    candidates
        .into_iter()
        .find(|p| p.exists())
        .map(|p| p.canonicalize().unwrap_or(p))
}

#[cfg(test)]
mod headless_tests {
    use super::*;

    #[test]
    fn headless_names_follow_cards() {
        assert_eq!(headless_name(HEADLESS_CARD_BASE), "USCREEN-1");
        assert_eq!(headless_name(HEADLESS_CARD_BASE + 2), "USCREEN-3");
        assert_eq!(
            output_names_for(Backend::Headless, Some(HEADLESS_CARD_BASE + 1)),
            vec!["USCREEN-2"]
        );
        assert_eq!(
            output_names_for(Backend::Headless, None),
            vec!["USCREEN-1", "USCREEN-2", "USCREEN-3", "USCREEN-4"]
        );
    }

    #[test]
    fn backend_preference_parses_case_insensitively() {
        assert_eq!(BackendPreference::parse("auto"), Some(BackendPreference::Auto));
        assert_eq!(BackendPreference::parse(" AUTO "), Some(BackendPreference::Auto));
        assert_eq!(BackendPreference::parse("evdi"), Some(BackendPreference::Evdi));
        assert_eq!(BackendPreference::parse("EVDI"), Some(BackendPreference::Evdi));
        assert_eq!(BackendPreference::parse("headless"), Some(BackendPreference::Headless));
        assert_eq!(BackendPreference::parse("Headless"), Some(BackendPreference::Headless));
        assert_eq!(BackendPreference::parse(""), None);
        assert_eq!(BackendPreference::parse("wayland"), None);
    }

    #[test]
    fn preference_precedence_cli_beats_env_beats_config() {
        assert_eq!(
            resolve_preference(Some(BackendPreference::Evdi), Some("headless"), "headless"),
            BackendPreference::Evdi
        );
        assert_eq!(
            resolve_preference(None, Some("headless"), "evdi"),
            BackendPreference::Headless
        );
        assert_eq!(
            resolve_preference(None, Some(""), "headless"),
            BackendPreference::Headless
        );
        assert_eq!(
            resolve_preference(None, Some("bogus"), "evdi"),
            BackendPreference::Evdi
        );
        assert_eq!(
            resolve_preference(None, None, "headless"),
            BackendPreference::Headless
        );
        assert_eq!(
            resolve_preference(None, None, "invalid"),
            BackendPreference::Auto
        );
    }

    #[test]
    fn auto_selects_headless_under_hyprland_without_evdi_and_falls_back_to_evdi() {
        // Hyprland with no EVDI cards and hypr_helper present -> headless.
        assert_eq!(
            resolve_backend(BackendPreference::Auto, false, true, true),
            Backend::Headless
        );
        // Outside Hyprland -> EVDI.
        assert_eq!(
            resolve_backend(BackendPreference::Auto, false, false, true),
            Backend::Evdi
        );
        // Existing EVDI devices present on Hyprland -> EVDI stays the default.
        assert_eq!(
            resolve_backend(BackendPreference::Auto, true, true, true),
            Backend::Evdi
        );
        // hypr_helper not installed -> fall back cleanly to EVDI.
        assert_eq!(
            resolve_backend(BackendPreference::Auto, false, true, false),
            Backend::Evdi
        );
    }

    #[test]
    fn explicit_backend_overrides_auto_detection() {
        assert_eq!(
            resolve_backend(BackendPreference::Headless, true, true, true),
            Backend::Headless
        );
        assert_eq!(
            resolve_backend(BackendPreference::Headless, true, false, false),
            Backend::Headless
        );
        assert_eq!(
            resolve_backend(BackendPreference::Evdi, false, true, true),
            Backend::Evdi
        );
    }

    #[test]
    fn headless_display_cards_start_at_base() {
        assert_eq!(
            display_cards_for(Backend::Headless),
            vec![1000, 1001, 1002, 1003]
        );
        assert!(is_headless_card(HEADLESS_CARD_BASE));
        assert!(!is_headless_card(0));
    }

    #[test]
    fn find_hypr_helper_picks_explicit_or_sibling() {
        let dir = std::env::temp_dir().join(format!("uscreen-hypr-helper-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let evdi = dir.join("evdi_helper");
        let hypr = dir.join("hypr_helper");
        std::fs::write(&evdi, "").unwrap();
        std::fs::write(&hypr, "").unwrap();
        let canon = hypr.canonicalize().unwrap();

        // Sibling of evdi_helper (e.g. systemd unit passing --helper .../evdi_helper).
        assert_eq!(find_hypr_helper(&evdi, &evdi), Some(canon.clone()));
        // Explicit --helper pointing directly to hypr_helper.
        assert_eq!(find_hypr_helper(&hypr, &evdi), Some(canon));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
