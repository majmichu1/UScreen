//! Runtime EDID generation (port of scripts/gen-edid.py).
//! Lets the virtual display match any tablet resolution without shipping
//! pre-baked EDID binaries.

use anyhow::{ensure, Context, Result};
use std::path::PathBuf;

fn encode_manufacturer_id(s: &[u8; 3]) -> (u8, u8) {
    let c1 = (s[0] - b'A' + 1) as u16;
    let c2 = (s[1] - b'A' + 1) as u16;
    let c3 = (s[2] - b'A' + 1) as u16;
    let byte8 = ((c1 & 0x1F) << 2) | ((c2 >> 3) & 0x03);
    let byte9 = ((c2 & 0x07) << 5) | (c3 & 0x1F);
    (byte8 as u8, byte9 as u8)
}

/// Physical size assumed when the tablet has not reported its own, in mm.
/// Roughly a 14.6" 16:10 panel.
pub const DEFAULT_WIDTH_MM: u32 = 310;
pub const DEFAULT_HEIGHT_MM: u32 = 194;

fn checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |sum, &b| sum.wrapping_sub(b))
}

/// Build a base EDID and add DisplayID when the clock exceeds 655.35 MHz.
///
/// `width_mm`/`height_mm` are the panel's real physical size. They matter more
/// than they look: the compositor derives DPI from them, and that is what KDE
/// uses to pick a default scale factor. A wrong size means the desktop comes up
/// at the wrong scale on every fresh connection.
fn make_edid_sized(
    width: u32,
    height: u32,
    refresh: u32,
    width_mm: u32,
    height_mm: u32,
    instance: u32,
) -> Result<Vec<u8>> {
    ensure!(
        (1..=4095).contains(&width) && (1..=4095).contains(&height),
        "The base EDID cannot encode {width}x{height}"
    );
    ensure!(
        width_mm <= 4095 && height_mm <= 4095,
        "Panel dimensions exceed the EDID limit"
    );
    ensure!(
        (1..=145).contains(&refresh),
        "Invalid EDID refresh rate: {refresh} Hz"
    );
    let serial = instance
        .checked_add(1)
        .context("EDID serial number overflow")?;
    let mut edid = vec![0u8; 128];

    // Header
    edid[0..8].copy_from_slice(&[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);

    // Manufacturer ID (USC = UScreen)
    let (b8, b9) = encode_manufacturer_id(b"USC");
    edid[8] = b8;
    edid[9] = b9;

    // Product code / serial
    edid[10] = 0x01;
    edid[12..16].copy_from_slice(&serial.to_le_bytes());

    edid[16] = 0; // week
    edid[17] = 34; // year (2024-1990)
    edid[18] = 1; // version
    edid[19] = 4; // revision

    edid[20] = 0xA5; // Digital, 8 bpc, DisplayPort
    edid[21] = (width_mm / 10).clamp(1, 255) as u8; // max image size, cm
    edid[22] = (height_mm / 10).clamp(1, 255) as u8;
    edid[23] = 0x78; // gamma 2.2
    edid[24] = 0xEE; // RGB, DPMS

    // Chromaticity (sRGB). Bytes 25..=34 inclusive — ten of them; the previous
    // nine-byte copy left the last one zeroed.
    edid[25..35].copy_from_slice(&[0xEE, 0x91, 0xA3, 0x54, 0x4C, 0x99, 0x26, 0x0F, 0x50, 0x54]);

    // No established timings; standard timings unused
    for i in 0..8 {
        edid[38 + i * 2] = 0x01;
        edid[39 + i * 2] = 0x01;
    }

    // CVT-RB style blanking
    let h_active = width;
    let v_active = height;
    let (h_front, h_sync, h_back) = (48u32, 32u32, 80u32);
    let h_blank = h_front + h_sync + h_back;
    let (v_front, v_sync, v_back) = (3u32, 10u32, 25u32);
    let v_blank = v_front + v_sync + v_back;

    let h_total = h_active + h_blank;
    let v_total = v_active + v_blank;
    let total = u64::from(h_total) * u64::from(v_total);
    let clock_hz = total * u64::from(refresh);
    const MAX_BASE_CLOCK: u64 = u16::MAX as u64 * 10_000;
    let extended = clock_hz > MAX_BASE_CLOCK;
    // A fixed 90 Hz fallback lets GNOME restore a saved 90 Hz mode even
    // when the user requests 120 Hz. Use the fastest base timing instead.
    let base_hz = clock_hz.min(MAX_BASE_CLOCK);
    let pixel_clock_10khz = ((base_hz + 5000) / 10_000) as u16;
    ensure!(pixel_clock_10khz > 0, "EDID pixel clock is too low");

    let h_image = width_mm;
    let v_image = height_mm;

    // === DTD 1 (bytes 54-71) ===
    let i = 54;
    edid[i..i + 2].copy_from_slice(&pixel_clock_10khz.to_le_bytes());
    edid[i + 2] = (h_active & 0xFF) as u8;
    edid[i + 3] = (h_blank & 0xFF) as u8;
    edid[i + 4] = ((((h_active >> 8) & 0x0F) << 4) | ((h_blank >> 8) & 0x0F)) as u8;
    edid[i + 5] = (v_active & 0xFF) as u8;
    edid[i + 6] = (v_blank & 0xFF) as u8;
    edid[i + 7] = ((((v_active >> 8) & 0x0F) << 4) | ((v_blank >> 8) & 0x0F)) as u8;
    edid[i + 8] = (h_front & 0xFF) as u8;
    edid[i + 9] = (h_sync & 0xFF) as u8;
    edid[i + 10] = (((v_front & 0x0F) << 4) | (v_sync & 0x0F)) as u8;
    edid[i + 11] = ((((h_front >> 8) & 0x03) << 6)
        | (((h_sync >> 8) & 0x03) << 4)
        | (((v_front >> 4) & 0x03) << 2)
        | ((v_sync >> 4) & 0x03)) as u8;
    edid[i + 12] = (h_image & 0xFF) as u8;
    edid[i + 13] = (v_image & 0xFF) as u8;
    edid[i + 14] = ((((h_image >> 8) & 0x0F) << 4) | ((v_image >> 8) & 0x0F)) as u8;
    edid[i + 17] = 0x1E; // non-interlaced, digital separate sync, +h +v

    edid[75] = 0x10; // Dummy descriptor in the unused second slot.

    // === Monitor name descriptor (bytes 90-107) ===
    let i = 90;
    edid[i + 3] = 0xFC;
    let name = b"UScreen\n     ";
    edid[i + 5..i + 5 + 13].copy_from_slice(&name[..13]);

    // === Range limits descriptor (bytes 108-125) ===
    let i = 108;
    edid[i + 3] = 0xFD;
    edid[i + 5] = refresh.min(23) as u8;
    edid[i + 6] = 145; // max V rate Hz
    edid[i + 7] = (v_total * refresh / 1000).min(30) as u8;
    let max_h_khz = (v_total * refresh).div_ceil(1000);
    ensure!(
        max_h_khz <= 510 && clock_hz <= 2_550_000_000,
        "Timing exceeds EDID range limits"
    );
    if max_h_khz > 255 {
        edid[i + 4] = 0x08; // Add 255 kHz to the upper horizontal limit.
        edid[i + 8] = (max_h_khz - 255) as u8;
    } else {
        edid[i + 8] = 255;
    }
    edid[i + 9] = clock_hz.div_ceil(10_000_000) as u8;
    edid[i + 10] = 0x01; // Range limits only
    edid[i + 11..i + 18].copy_from_slice(b"\x0A      ");

    if extended {
        edid[126] = 1;
        let mut ext = [0u8; 128];
        // DisplayID 2.0, desktop display, 55 bytes of data blocks.
        ext[..8].copy_from_slice(&[0x70, 0x20, 55, 4, 0, 0x21, 0, 29]);
        let dimensions = [width_mm * 10, height_mm * 10, width, height];
        for (field, value) in ext[8..16].chunks_exact_mut(2).zip(dimensions) {
            field.copy_from_slice(&(value as u16).to_le_bytes());
        }
        ext[16] = 0x80; // No integrated speakers.

        // sRGB primaries and white point, packed as 12-bit CIE x,y pairs.
        ext[17..29].copy_from_slice(&[
            0x3d, 0x8a, 0x54, 0xcd, 0xa4, 0x99, 0x66, 0x62, 0x0f, 0x01, 0x45, 0x54,
        ]);
        // Unspecified luminance, 8 bits per channel, gamma 2.2.
        ext[29..37].copy_from_slice(&[0, 0x80, 0, 0x80, 0, 0x80, 1, 120]);

        // Type VII encodes the pixel clock in kHz and all timing fields minus one.
        ext[37..40].copy_from_slice(&[0x22, 0, 20]);
        let clock_khz = ((clock_hz + 500) / 1000) as u32;
        ext[40..43].copy_from_slice(&(clock_khz - 1).to_le_bytes()[..3]);
        ext[43] = 0x88; // Preferred, no fixed aspect ratio.
        let timing = [
            width, h_blank, h_front, h_sync, height, v_blank, v_front, v_sync,
        ];
        for (field, value) in ext[44..60].chunks_exact_mut(2).zip(timing) {
            field.copy_from_slice(&((value - 1) as u16).to_le_bytes());
        }
        ext[49] |= 0x80; // Positive horizontal sync.
        ext[57] |= 0x80; // Positive vertical sync.
        ext[60] = checksum(&ext[1..60]);
        ext[127] = checksum(&ext[..127]);
        edid.extend_from_slice(&ext);
    }
    edid[127] = checksum(&edid[..127]);
    Ok(edid)
}

/// Build an EDID at the default physical size.
#[cfg(test)]
pub fn make_edid(width: u32, height: u32, refresh: u32) -> Vec<u8> {
    make_edid_sized(
        width,
        height,
        refresh,
        DEFAULT_WIDTH_MM,
        DEFAULT_HEIGHT_MM,
        0,
    )
    .unwrap()
}

/// Bumped whenever the generator changes. It is part of the cache filename so
/// that fixing a bug here actually reaches existing installs — without it, a
/// stale file from a previous version would be reused forever.
const EDID_GENERATION: u32 = 5;

/// Write (or reuse) a generated EDID for this mode and return its path.
pub fn ensure_edid_sized(
    width: u32,
    height: u32,
    refresh: u32,
    width_mm: u32,
    height_mm: u32,
    instance: u32,
) -> Result<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_default();
    let dir = PathBuf::from(home).join(".local/share/uscreen/edid");
    std::fs::create_dir_all(&dir).context("create EDID dir")?;
    let path = dir.join(format!(
        "auto-v{}-slot{}-{}x{}@{}-{}x{}mm.bin",
        EDID_GENERATION, instance, width, height, refresh, width_mm, height_mm
    ));
    if !path.exists() {
        // Written next to its final name and renamed into place: a crash
        // or a full disk half-way through would otherwise leave a short
        // file with the right name, and every later start would hand the
        // compositor a truncated EDID and never regenerate it.
        let tmp = path.with_extension("bin.tmp");
        std::fs::write(
            &tmp,
            make_edid_sized(width, height, refresh, width_mm, height_mm, instance)?,
        )
        .context("write EDID")?;
        std::fs::rename(&tmp, &path).context("place EDID")?;
        tracing::info!(
            "Generated EDID for {}x{}@{} ({}x{}mm) at {:?}",
            width,
            height,
            refresh,
            width_mm,
            height_mm,
            path
        );
    }
    Ok(path)
}

/// Write (or reuse) a generated EDID at the default physical size.
#[allow(dead_code)]
pub fn ensure_edid(width: u32, height: u32, refresh: u32) -> Result<PathBuf> {
    ensure_edid_sized(
        width,
        height,
        refresh,
        DEFAULT_WIDTH_MM,
        DEFAULT_HEIGHT_MM,
        0,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detailed_timing_preserves_physical_size() {
        for (width_px, height_px) in [(1536, 960), (2560, 1600), (2960, 1848)] {
            let edid = make_edid(width_px, height_px, 60);
            let width = edid[66] as u32 | ((edid[68] as u32 >> 4) << 8);
            let height = edid[67] as u32 | ((edid[68] as u32 & 15) << 8);
            assert_eq!((width, height), (DEFAULT_WIDTH_MM, DEFAULT_HEIGHT_MM));
        }
    }

    #[test]
    fn edid_checksum_is_valid() {
        for (w, h) in [(2960u32, 1848u32), (2560, 1600), (1920, 1200), (2000, 1200)] {
            let edid = make_edid(w, h, 60);
            assert_eq!(edid.len(), 128);
            let sum: u32 = edid.iter().map(|&b| b as u32).sum();
            assert_eq!(sum % 256, 0, "checksum for {}x{}", w, h);
            // Decode DTD active size back
            let h_act = edid[56] as u32 | (((edid[58] >> 4) as u32) << 8);
            let v_act = edid[59] as u32 | (((edid[61] >> 4) as u32) << 8);
            assert_eq!((h_act, v_act), (w, h));
        }
    }

    #[test]
    fn native_120hz_has_a_preferred_displayid_timing_and_a_base_fallback() {
        let edid = make_edid(2960, 1848, 120);
        let base = make_edid(2960, 1848, 90);
        assert_eq!(base.len(), 128);
        assert_eq!(base[126], 0);
        assert_eq!(edid.len(), 256);
        assert_eq!(edid[126], 1);
        assert_eq!(&edid[56..72], &base[56..72]);
        assert_eq!(u16::from_le_bytes([base[54], base[55]]), 52_959);
        assert_eq!(u16::from_le_bytes([edid[54], edid[55]]), u16::MAX);
        assert_eq!(edid[117], 71);
        let ext = &edid[128..];
        assert_eq!(&ext[..5], &[0x70, 0x20, 55, 4, 0]);
        assert_eq!(&ext[37..40], &[0x22, 0, 20]);
        assert_eq!(
            u32::from_le_bytes([ext[40], ext[41], ext[42], 0]) + 1,
            706_118
        );
        assert_ne!(ext[43] & 0x80, 0);
        let fields: Vec<_> = ext[44..60]
            .chunks_exact(2)
            .map(|p| (u16::from_le_bytes([p[0], p[1]]) & 0x7fff) + 1)
            .collect();
        assert_eq!(fields, [2960, 160, 48, 32, 1848, 38, 3, 10]);
        for block in [&edid[..128], ext, &ext[1..=60]] {
            assert_eq!(block.iter().map(|&b| u32::from(b)).sum::<u32>() % 256, 0);
        }
    }

    #[test]
    fn timing_limits_follow_the_pixel_clock() {
        assert_eq!(make_edid(2560, 1600, 120).len(), 128);
        let wide = make_edid(3840, 2160, 120);
        assert_eq!((wide[112], wide[116]), (8, 9)); // 255 + 9 kHz
        assert_eq!(u16::from_le_bytes([wide[54], wide[55]]), u16::MAX);
        for (w, h, hz) in [
            (0, 1848, 120),
            (4096, 2160, 120),
            (4095, 4095, 145),
            (2960, 1848, 0),
        ] {
            assert!(make_edid_sized(w, h, hz, 310, 194, 0).is_err());
        }
    }

    #[test]
    fn identical_tablet_modes_have_distinct_slot_identities() {
        for instance in 0..3 {
            let edid = make_edid_sized(2560, 1600, 60, 227, 142, instance).unwrap();
            assert_eq!(
                u32::from_le_bytes(edid[12..16].try_into().unwrap()),
                instance + 1
            );
            assert_eq!(edid.iter().map(|&b| b as u32).sum::<u32>() % 256, 0);
        }
    }
}
