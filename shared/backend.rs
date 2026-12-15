//! Virtual-display backend preference, selection, Hyprland session detection,
//! and `hypr_helper` discovery shared by the daemon (`uscreen`) and settings
//! window (`uscreen-gui`).

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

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

    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Evdi => "evdi",
            Self::Headless => "headless",
        }
    }
}

/// Concrete virtual-display backend selected for a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Backend {
    #[default]
    Evdi,
    Headless,
}

impl Backend {
    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            Self::Evdi => "evdi",
            Self::Headless => "headless",
        }
    }
}

/// Effective backend preference: CLI flag > `USCREEN_BACKEND` env > config file.
/// Returns `(preference, unknown_env_value)` so callers with logging can warn
/// when `USCREEN_BACKEND` is non-empty but unrecognised; empty or unrecognised
/// values fall through to the next source, then `Auto`.
pub fn resolve_preference_checked<'a>(
    cli: Option<BackendPreference>,
    env: Option<&'a str>,
    config: &str,
) -> (BackendPreference, Option<&'a str>) {
    if let Some(pref) = cli {
        return (pref, None);
    }
    let mut unknown_env = None;
    if let Some(raw) = env.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(pref) = BackendPreference::parse(raw) {
            return (pref, None);
        }
        unknown_env = Some(raw);
    }
    (
        BackendPreference::parse(config).unwrap_or(BackendPreference::Auto),
        unknown_env,
    )
}

/// Effective backend preference without warning reporting.
#[allow(dead_code)]
pub fn resolve_preference(
    cli: Option<BackendPreference>,
    env: Option<&str>,
    config: &str,
) -> BackendPreference {
    resolve_preference_checked(cli, env, config).0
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

/// The instance signature `hyprctl` needs, for a Hyprland that is running.
///
/// A systemd user service does not always inherit
/// `HYPRLAND_INSTANCE_SIGNATURE` (only when the session exports its
/// environment to systemd), so the newest instance directory under the
/// runtime dir is the fallback — the same place `hyprctl` looks. Either way
/// the socket has to accept a connection: a crashed Hyprland leaves its
/// directory behind, and the user manager can keep an old session's variable
/// into a later Plasma login, and neither must turn a KDE machine into a
/// Hyprland one.
pub fn hyprland_instance() -> Option<String> {
    let dir = PathBuf::from(std::env::var("XDG_RUNTIME_DIR").ok()?).join("hypr");
    let live = |sig: &str| UnixStream::connect(dir.join(sig).join(".socket.sock")).is_ok();
    if let Ok(sig) = std::env::var("HYPRLAND_INSTANCE_SIGNATURE") {
        if !sig.is_empty() && live(&sig) {
            return Some(sig);
        }
    }
    let mut found: Vec<(std::time::SystemTime, String)> = std::fs::read_dir(&dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let modified = e.metadata().and_then(|m| m.modified()).ok()?;
            Some((modified, e.file_name().to_string_lossy().into_owned()))
        })
        .collect();
    found.sort();
    found.into_iter().rev().map(|(_, sig)| sig).find(|sig| live(sig))
}

/// Whether this is a Hyprland session we can talk to.
pub fn hyprland_active() -> bool {
    hyprland_instance().is_some()
}

/// Locate `hypr_helper`, mirroring `find_helper`'s install-first search order:
/// an explicit `--helper` pointing at `hypr_helper`, then a sibling of the
/// resolved EVDI helper (covers `uscreen.service`'s `--helper .../evdi_helper`),
/// then next to the current binary, standard install paths, and a dev checkout.
pub fn find_hypr_helper(
    cli_helper: Option<&Path>,
    resolved_evdi: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(cli) = cli_helper {
        if cli
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.contains("hypr_helper"))
            && cli.exists()
        {
            return Some(cli.canonicalize().unwrap_or_else(|_| cli.to_path_buf()));
        }
    }

    let home = std::env::var("HOME").unwrap_or_default();
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(evdi) = resolved_evdi {
        candidates.push(evdi.with_file_name("hypr_helper"));
    }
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
    if !home.is_empty() {
        candidates.push(PathBuf::from(home).join(".local/bin/hypr_helper"));
    }
    candidates.extend(
        [
            "/usr/lib/uscreen/hypr_helper",
            "/usr/lib64/uscreen/hypr_helper",
            "/usr/libexec/uscreen/hypr_helper",
            "/usr/local/lib/uscreen/hypr_helper",
            "host/hypr/hypr_helper",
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
