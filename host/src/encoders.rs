//! Which video encoders actually work on this machine.
//!
//! `ffmpeg -encoders` lists what ffmpeg was *built* with, which is every
//! hardware encoder under the sun on a distribution build — the AMD laptop
//! in issue #15 had `h264_nvenc` "available" by that test and failed with
//! "Cannot load libcuda.so.1" the moment it was used. The only honest check
//! is to encode a frame. One tiny frame takes well under a second and only
//! happens when the configured encoder is in doubt.

use tracing::{info, warn};

/// In order of preference. NVENC and VAAPI are the two hardware paths this
/// project tunes for; libx264 works everywhere and is what a laptop without
/// either falls back to.
pub const CANDIDATES: [&str; 3] = ["h264_nvenc", "h264_vaapi", "libx264"];

const DEFAULT_VAAPI_DEVICE: &str = "/dev/dri/renderD128";
static VAAPI_DEVICE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
static VAAPI_PICKED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

/// The render node VAAPI encodes on: the configured or auto-picked one once
/// `ensure_vaapi_device` has run, `renderD128` before that.
pub fn vaapi_device() -> String {
    VAAPI_DEVICE.get().cloned().unwrap_or_else(|| DEFAULT_VAAPI_DEVICE.to_string())
}

/// The nodes worth trying for VAAPI, from `(number, driver)` pairs, in node
/// order. NVIDIA's proprietary driver is left out: its VA-API backend only
/// decodes, so on a hybrid laptop where it owns `renderD128` the Intel or AMD
/// node after it is the one that can encode.
fn order_nodes(mut found: Vec<(u32, String)>) -> Vec<String> {
    found.retain(|(_, driver)| driver != "nvidia");
    found.sort();
    found.into_iter().map(|(n, _)| format!("/dev/dri/renderD{}", n)).collect()
}

/// `(number, driver)` of every render node on the machine.
fn render_drivers() -> Vec<(u32, String)> {
    let Ok(dir) = std::fs::read_dir("/sys/class/drm") else { return Vec::new() };
    dir.flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let num = name.strip_prefix("renderD")?.parse::<u32>().ok()?;
            let driver = std::fs::read_link(e.path().join("device/driver"))
                .ok()
                .and_then(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()))
                .unwrap_or_default();
            Some((num, driver))
        })
        .collect()
}

fn render_nodes() -> Vec<String> {
    order_nodes(render_drivers())
}

fn has_nvidia(found: &[(u32, String)]) -> bool {
    found.iter().any(|(_, driver)| driver == "nvidia")
}

/// Whether an NVIDIA GPU with its proprietary driver is in the machine. With
/// VAAPI that usually means encoding happens on a different GPU from the one
/// drawing the desktop.
pub fn nvidia_gpu_present() -> bool {
    has_nvidia(&render_drivers())
}

/// Settle which render node VAAPI uses, once per run: `configured` when it is
/// set, otherwise the first node that encodes a test frame. Falls back to the
/// old default when none does, so the failure still reads the way it used to.
pub async fn ensure_vaapi_device(configured: &str) {
    VAAPI_PICKED
        .get_or_init(|| async {
            if !configured.is_empty() {
                info!("VAAPI device: {} (from the config)", configured);
                let _ = VAAPI_DEVICE.set(configured.to_string());
                return;
            }
            for node in render_nodes() {
                if probe_with("h264_vaapi", Some(&node), false).await.is_ok() {
                    if node != DEFAULT_VAAPI_DEVICE {
                        info!("VAAPI device: {} ({} cannot encode here)", node, DEFAULT_VAAPI_DEVICE);
                    }
                    let _ = VAAPI_DEVICE.set(node);
                    return;
                }
            }
        })
        .await;
}

pub fn vaapi_cqp_options(encoder: &str, quality: u32) -> Vec<(&'static str, String)> {
    let mut options = vec![("rc_mode", "CQP".into()), ("qp", quality.to_string())];
    if encoder == "hevc_vaapi" {
        // Large I-frames delay presentation. Larger offsets shift the burst
        // to the next frame as the encoder restores detail.
        let offset = 21_u32.saturating_sub(quality).min(3);
        if offset > 0 {
            options.push(("i_qfactor", "1".into()));
            options.push(("i_qoffset", offset.to_string()));
        }
    }
    options
}

/// Extra ffmpeg arguments an encoder needs before it will accept a frame.
fn setup_args(encoder: &str, vaapi_device: &str, ten_bit: bool) -> Vec<String> {
    match encoder {
        "h264_vaapi" | "hevc_vaapi" => vec![
            "-vaapi_device".into(),
            vaapi_device.into(),
            "-vf".into(),
            if ten_bit && encoder.contains("hevc") {
                "format=p010,hwupload"
            } else {
                "format=nv12,hwupload"
            }
            .into(),
        ],
        "hevc_nvenc" if ten_bit => vec!["-vf".into(), "format=p010le".into()],
        _ => vec![],
    }
}

/// Encode one 256x144 frame with `encoder`, bounded to a few seconds.
/// The error is ffmpeg's own last line, which is what a bug report needs —
/// "cannot encode" alone does not say whether the driver, the device node
/// or the ffmpeg build is at fault.
pub async fn probe(encoder: &str) -> Result<(), String> {
    if encoder.contains("vaapi") {
        ensure_vaapi_device(&crate::config::FileConfig::load().vaapi_device).await;
    }
    probe_with(encoder, None, false).await
}

/// Like [`probe`], but also checks 10-bit (`main10` / `p010`) encoding for HEVC.
pub async fn probe_ten_bit(encoder: &str) -> Result<(), String> {
    if encoder.contains("vaapi") {
        ensure_vaapi_device(&crate::config::FileConfig::load().vaapi_device).await;
    }
    probe_with(encoder, None, true).await
}

/// `probe`, on a given VAAPI render node (`None` = the settled one).
async fn probe_with(
    encoder: &str,
    vaapi_device_override: Option<&str>,
    ten_bit: bool,
) -> Result<(), String> {
    let device = vaapi_device_override.map(str::to_string).unwrap_or_else(vaapi_device);
    let mut args: Vec<String> = [
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-f",
        "lavfi",
        "-i",
        "color=size=256x144:rate=1",
        // NVENC refuses anything smaller than about 145x49, and lavfi's
        // default is RGB, which no hardware encoder takes.
        "-pix_fmt",
        "nv12",
        "-frames:v",
        "1",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    args.extend(setup_args(encoder, &device, ten_bit));
    args.extend(["-c:v", encoder].map(String::from));
    if ten_bit && encoder.contains("hevc") {
        args.extend(["-profile:v", "main10"].map(String::from));
    }
    args.extend(["-f", "null", "-"].map(String::from));
    let run = tokio::process::Command::new("ffmpeg")
        .args(&args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(std::time::Duration::from_secs(8), run).await {
        Ok(Ok(out)) if out.status.success() => Ok(()),
        Ok(Ok(out)) => {
            // The first line is the cause ("Cannot load libcuda.so.1");
            // the last is ffmpeg's generic "Nothing was written" epilogue.
            let err = String::from_utf8_lossy(&out.stderr);
            let first = err
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("ffmpeg failed without a message");
            // Drop the "[h264_amf @ 0x55bd…] " context prefixes.
            let mut msg = first;
            while let Some(rest) = msg.strip_prefix('[').and_then(|r| r.split_once("] ")) {
                msg = rest.1;
            }
            Err(msg.to_string())
        }
        Ok(Err(e)) => Err(format!("could not run ffmpeg: {}", e)),
        Err(_) => Err("no frame within 8 s".to_string()),
    }
}

/// Whether this ffmpeg's `encoder` accepts `-option`. Options come and go
/// between ffmpeg versions, and an unknown one stops the encoder from starting.
pub async fn has_option(encoder: &str, option: &str) -> bool {
    let help = tokio::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-h", &format!("encoder={}", encoder)])
        .stderr(std::process::Stdio::null())
        .output()
        .await;
    match help {
        Ok(out) => help_lists_option(&String::from_utf8_lossy(&out.stdout), option),
        Err(e) => {
            warn!("Could not ask ffmpeg about {}: {}", encoder, e);
            false
        }
    }
}

fn help_lists_option(help: &str, option: &str) -> bool {
    let flag = format!("-{}", option);
    help.lines().any(|line| line.split_whitespace().next() == Some(flag.as_str()))
}

pub async fn works(encoder: &str) -> bool {
    probe(encoder).await.is_ok()
}

/// `configured` if it works, otherwise the first candidate that does — with
/// a log line saying why the configuration was overridden. `None` only when
/// nothing encodes at all, in which case the caller should say so and stop.
pub async fn resolve(configured: &str) -> Option<String> {
    // The old gstreamer-style alias.
    let configured = if configured == "vaapih264enc" { "h264_vaapi" } else { configured };
    let first = match probe(configured).await {
        Ok(()) => return Some(configured.to_string()),
        Err(e) => e,
    };
    // Once more before overriding what the user chose: at login a hybrid
    // laptop's discrete GPU may still be waking up, or its driver still
    // loading, and replacing the encoder is saved to the config.
    info!("Encoder {} failed a test frame ({}), trying once more", configured, first);
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    let reason = match probe(configured).await {
        Ok(()) => return Some(configured.to_string()),
        Err(e) => e,
    };
    let mut fallback = None;
    for e in CANDIDATES.into_iter().filter(|e| *e != configured) {
        if works(e).await {
            fallback = Some(e);
            break;
        }
    }
    match fallback {
        Some(e) => {
            warn!(
                "Encoder {} does not work on this machine ({}) — using {} instead. \
                 (Set `encoder` in the config or the GUI to keep a different choice.)",
                configured, reason, e
            );
            Some(e.to_string())
        }
        None => {
            info!("No H.264 encoder works here: tried {}", CANDIDATES.join(", "));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn spots_an_nvidia_render_node() {
        let intel_and_nvidia = vec![(128, "i915".to_string()), (129, "nvidia".to_string())];
        assert!(has_nvidia(&intel_and_nvidia));
        assert!(!has_nvidia(&[(128, "amdgpu".to_string())]));
        assert!(!has_nvidia(&[]));
    }

    use super::*;

    #[test]
    fn hevc_vaapi_limits_the_i_frame_offset_and_preserves_the_base_qp() {
        for (qp, offset) in [(12, "3"), (18, "3"), (19, "2"), (20, "1")] {
            assert_eq!(
                vaapi_cqp_options("hevc_vaapi", qp),
                [
                    ("rc_mode", "CQP".into()),
                    ("qp", qp.to_string()),
                    ("i_qfactor", "1".into()),
                    ("i_qoffset", offset.into()),
                ]
            );
        }
        for (encoder, qp) in [("hevc_vaapi", 21), ("hevc_vaapi", 32), ("h264_vaapi", 18)] {
            assert_eq!(
                vaapi_cqp_options(encoder, qp),
                [("rc_mode", "CQP".into()), ("qp", qp.to_string())]
            );
        }
    }

    #[test]
    fn skips_nvidia_and_keeps_node_order() {
        let found = vec![
            (129, "i915".to_string()),
            (128, "nvidia".to_string()),
            (130, "amdgpu".to_string()),
        ];
        assert_eq!(order_nodes(found), ["/dev/dri/renderD129", "/dev/dri/renderD130"]);
        assert!(order_nodes(vec![(128, "nvidia".into())]).is_empty());
    }

    #[test]
    fn finds_an_option_only_where_ffmpeg_lists_it() {
        let help = "h264_vaapi AVOptions:\n  -async_depth  <int>  E..V... Maximum processing parallelism\n  -low_power  <boolean>  uses async_depth internally\n";
        assert!(help_lists_option(help, "async_depth"));
        assert!(help_lists_option(help, "low_power"));
        assert!(!help_lists_option(help, "async"));
        assert!(!help_lists_option("h264_vaapi AVOptions:\n", "async_depth"));
    }

    #[test]
    fn vaapi_setup_names_the_chosen_render_node() {
        for enc in ["h264_vaapi", "hevc_vaapi"] {
            let a = setup_args(enc, "/dev/dri/renderD129", false);
            assert_eq!(a[0], "-vaapi_device", "{enc}");
            assert_eq!(a[1], "/dev/dri/renderD129", "{enc}");
            assert_eq!(a[3], "format=nv12,hwupload", "{enc}");
        }
        assert_eq!(setup_args("hevc_vaapi", "/dev/dri/renderD129", true)[3], "format=p010,hwupload");
        assert_eq!(setup_args("hevc_nvenc", "/dev/dri/renderD129", true), ["-vf", "format=p010le"]);
        assert!(setup_args("h264_nvenc", "/dev/dri/renderD129", false).is_empty());
    }
}
