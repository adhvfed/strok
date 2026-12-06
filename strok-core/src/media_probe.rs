//! Intrinsic pixel dimension probing for `template=image` and `template=video`.
//!
//! Powers auto-aspect sizing (`size=Wxauto`, `size=autoxH`, `size=auto`).
//! Raster images (PNG, JPEG, GIF, WebP) and SVGs are probed in-process from file
//! headers with zero external dependencies; video files fall back to a cached
//! `ffprobe` lookup that also accounts for stream rotation metadata.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

type CacheKey = (PathBuf, Option<SystemTime>);
type ProbeMap = HashMap<CacheKey, Option<(f64, f64)>>;

fn cache() -> &'static Mutex<ProbeMap> {
    static CACHE: OnceLock<Mutex<ProbeMap>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Probe intrinsic `(width, height)` for a local image or video file.
///
/// Results are cached per `(canonicalized_or_raw_path, mtime)` so multi-frame
/// animation exports probe each asset at most once.
pub fn probe_media_dimensions(path: &Path) -> Option<(f64, f64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok();
    let key = (path.to_path_buf(), mtime);

    if let Ok(guard) = cache().lock() {
        if let Some(cached) = guard.get(&key) {
            return *cached;
        }
    }

    let probed = probe_uncached(path)
        .filter(|(w, h)| w.is_finite() && h.is_finite() && *w > 0.0 && *h > 0.0);

    if let Ok(mut guard) = cache().lock() {
        guard.insert(key, probed);
    }

    probed
}

fn probe_uncached(path: &Path) -> Option<(f64, f64)> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    if ext == "svg" {
        return probe_svg(path);
    }

    // Read the first 64 KiB — enough for PNG/GIF/WebP headers and JPEG SOF
    // markers (even with EXIF/ICC APP segments ahead of them).
    if let Ok(mut file) = File::open(path) {
        let mut buf = vec![0u8; 65_536];
        let n = file.read(&mut buf).unwrap_or(0);
        buf.truncate(n);

        if let Some(dims) = probe_png(&buf)
            .or_else(|| probe_gif(&buf))
            .or_else(|| probe_webp(&buf))
            .or_else(|| probe_jpeg(&buf))
        {
            return Some(dims);
        }

        // Check for SVG without an `.svg` extension.
        if let Ok(prefix) = std::str::from_utf8(&buf[..buf.len().min(512)]) {
            let trimmed = prefix.trim_start();
            if trimmed.starts_with("<svg") || trimmed.starts_with("<?xml") {
                if let Some(dims) = probe_svg(path) {
                    return Some(dims);
                }
            }
        }
    }

    // Fall back to ffprobe for video formats (.mp4, .mov, .webm, .mkv, etc.)
    // or raster formats with unusually large headers.
    probe_ffprobe(path)
}

fn probe_png(buf: &[u8]) -> Option<(f64, f64)> {
    if buf.len() < 24 || &buf[..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let w = u32::from_be_bytes([buf[16], buf[17], buf[18], buf[19]]);
    let h = u32::from_be_bytes([buf[20], buf[21], buf[22], buf[23]]);
    (w > 0 && h > 0).then_some((f64::from(w), f64::from(h)))
}

fn probe_gif(buf: &[u8]) -> Option<(f64, f64)> {
    if buf.len() < 10 || (&buf[..6] != b"GIF87a" && &buf[..6] != b"GIF89a") {
        return None;
    }
    let w = u16::from_le_bytes([buf[6], buf[7]]);
    let h = u16::from_le_bytes([buf[8], buf[9]]);
    (w > 0 && h > 0).then_some((f64::from(w), f64::from(h)))
}

fn probe_webp(buf: &[u8]) -> Option<(f64, f64)> {
    if buf.len() < 30 || &buf[..4] != b"RIFF" || &buf[8..12] != b"WEBP" {
        return None;
    }
    match &buf[12..16] {
        b"VP8 " => {
            if buf.len() < 30 || &buf[23..26] != b"\x9d\x01\x2a" {
                return None;
            }
            let w = u16::from_le_bytes([buf[26], buf[27]]) & 0x3FFF;
            let h = u16::from_le_bytes([buf[28], buf[29]]) & 0x3FFF;
            (w > 0 && h > 0).then_some((f64::from(w), f64::from(h)))
        }
        b"VP8L" => {
            if buf.len() < 25 || buf[20] != 0x2F {
                return None;
            }
            let bits = u32::from_le_bytes([buf[21], buf[22], buf[23], buf[24]]);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            Some((f64::from(w), f64::from(h)))
        }
        b"VP8X" => {
            if buf.len() < 30 {
                return None;
            }
            let w =
                (u32::from(buf[24]) | (u32::from(buf[25]) << 8) | (u32::from(buf[26]) << 16)) + 1;
            let h =
                (u32::from(buf[27]) | (u32::from(buf[28]) << 8) | (u32::from(buf[29]) << 16)) + 1;
            Some((f64::from(w), f64::from(h)))
        }
        _ => None,
    }
}

fn probe_jpeg(buf: &[u8]) -> Option<(f64, f64)> {
    if buf.len() < 4 || buf[0] != 0xFF || buf[1] != 0xD8 {
        return None;
    }
    let mut i = 2;
    while i + 1 < buf.len() {
        // Skip fill bytes before marker.
        while i < buf.len() && buf[i] != 0xFF {
            i += 1;
        }
        while i < buf.len() && buf[i] == 0xFF {
            i += 1;
        }
        if i >= buf.len() {
            break;
        }
        let marker = buf[i];
        i += 1;

        // Standalone markers with no length field.
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }

        if i + 2 > buf.len() {
            break;
        }
        let seg_len = usize::from(u16::from_be_bytes([buf[i], buf[i + 1]]));
        if seg_len < 2 || i + seg_len > buf.len() {
            break;
        }

        // SOF0..SOF3, SOF5..SOF7, SOF9..SOF11, SOF13..SOF15
        let is_sof = matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        );
        if is_sof && seg_len >= 7 {
            let h = u16::from_be_bytes([buf[i + 3], buf[i + 4]]);
            let w = u16::from_be_bytes([buf[i + 5], buf[i + 6]]);
            if w > 0 && h > 0 {
                return Some((f64::from(w), f64::from(h)));
            }
        }
        i += seg_len;
    }
    None
}

fn probe_svg(path: &Path) -> Option<(f64, f64)> {
    let text = std::fs::read_to_string(path).ok()?;
    let doc = roxmltree::Document::parse(&text).ok()?;
    let root = doc.root_element();
    if root.tag_name().name() != "svg" {
        return None;
    }
    if let Some(vb) = root.attribute("viewBox") {
        let nums: Vec<f64> = vb
            .split(|c: char| c.is_ascii_whitespace() || c == ',')
            .filter(|s| !s.is_empty())
            .filter_map(|s| s.parse::<f64>().ok())
            .collect();
        if nums.len() == 4 && nums[2] > 0.0 && nums[3] > 0.0 {
            return Some((nums[2], nums[3]));
        }
    }
    let parse_len = |attr: &str| -> Option<f64> {
        let raw = root.attribute(attr)?.trim();
        let stripped = raw.strip_suffix("px").unwrap_or(raw).trim();
        stripped.parse::<f64>().ok().filter(|v| *v > 0.0)
    };
    Some((parse_len("width")?, parse_len("height")?))
}

fn probe_ffprobe(path: &Path) -> Option<(f64, f64)> {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height:stream_tags=rotate:stream_side_data=rotation",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut width: Option<f64> = None;
    let mut height: Option<f64> = None;
    let mut rotation: i32 = 0;

    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "width" => {
                    if let Ok(n) = v.trim().parse::<f64>() {
                        width = Some(n);
                    }
                }
                "height" => {
                    if let Ok(n) = v.trim().parse::<f64>() {
                        height = Some(n);
                    }
                }
                "TAG:rotate" | "rotation" => {
                    if let Ok(r) = v.trim().parse::<f64>() {
                        rotation = r.round() as i32;
                    }
                }
                _ => {}
            }
        }
    }

    let (w, h) = (width?, height?);
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let rot_mod = rotation.rem_euclid(180);
    if rot_mod == 90 {
        Some((h, w))
    } else {
        Some((w, h))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_png_header() {
        let mut png = vec![0u8; 24];
        png[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        png[16..20].copy_from_slice(&1920u32.to_be_bytes());
        png[20..24].copy_from_slice(&1080u32.to_be_bytes());
        assert_eq!(probe_png(&png), Some((1920.0, 1080.0)));
    }

    #[test]
    fn probes_gif_header() {
        let mut gif = vec![0u8; 10];
        gif[..6].copy_from_slice(b"GIF89a");
        gif[6..8].copy_from_slice(&640u16.to_le_bytes());
        gif[8..10].copy_from_slice(&480u16.to_le_bytes());
        assert_eq!(probe_gif(&gif), Some((640.0, 480.0)));
    }

    #[test]
    fn probes_jpeg_sof0() {
        // Minimal SOI + SOF0 segment with 800x600.
        let jpeg = [
            0xFF, 0xD8, // SOI
            0xFF, 0xC0, // SOF0
            0x00, 0x0B, // length = 11
            0x08, // precision
            0x02, 0x58, // height = 600
            0x03, 0x20, // width = 800
            0x03, 0x01, 0x11, 0x00, // components padding
        ];
        assert_eq!(probe_jpeg(&jpeg), Some((800.0, 600.0)));
    }
}
