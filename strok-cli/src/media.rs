//! Raster image cropping and video frame extraction for `template=image` and
//! `template=video` shapes.
//!
//! Works via a two-tier cache:
//! - For multi-frame video export (`strok animate`), `prewarm_from_svgs`
//!   inspects sampled shot SVGs and runs **one streaming `ffmpeg` MJPEG pass
//!   per clip** into RAM — zero temporary files and O(1) frame lookups across
//!   all worker threads.
//! - For single-frame inspection (`strok render --at`, `--filmstrip`) or
//!   dynamically varying crops, falls back transparently to a cached
//!   single-frame `ffmpeg` extraction.

use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use strok_render::{MediaFormat, MediaImage, MediaResolver};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ClipKey {
    path: String,
    crop: Option<String>,
}

struct PrewarmedClip {
    start_t: f64,
    sample_fps: f64,
    frames: Vec<Arc<Vec<u8>>>,
}

#[derive(Debug, Clone)]
struct VideoUri {
    path: String,
    t_secs: f64,
    crop: Option<(f64, f64, f64, f64)>,
    crop_key: Option<String>,
    loop_clip: bool,
}

#[derive(Debug, Clone)]
struct ImageUri {
    path: String,
    crop: (f64, f64, f64, f64),
}

/// Thread-safe cache and resolver for `strok-video://` and `strok-image://` URIs.
#[derive(Default)]
pub struct VideoMediaCache {
    durations: Mutex<HashMap<String, Option<f64>>>,
    prewarmed: Mutex<HashMap<ClipKey, PrewarmedClip>>,
    single_frames: Mutex<HashMap<String, Option<MediaImage>>>,
}

impl VideoMediaCache {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Build a [`MediaResolver`] closure backed by this shared cache.
    pub fn resolver(self: &Arc<Self>) -> MediaResolver {
        let cache = Arc::clone(self);
        Arc::new(move |href: &str| cache.resolve(href))
    }

    /// Scan sampled SVGs (e.g. shot start, middle, and end frames) for
    /// `strok-video://` references and pre-decode each clip's active range in a
    /// single streaming `ffmpeg` pass into RAM.
    pub fn prewarm_from_svgs(&self, svgs: &[String], sample_fps: f64) {
        let fps = sample_fps.clamp(1.0, 60.0);
        struct ClipRange {
            min_t: f64,
            max_t: f64,
            crop: Option<(f64, f64, f64, f64)>,
            loop_clip: bool,
        }

        let mut ranges: HashMap<ClipKey, ClipRange> = HashMap::new();

        for svg in svgs {
            for href in extract_media_hrefs(svg) {
                if let Some(uri) = parse_video_uri(&href) {
                    let key = ClipKey {
                        path: uri.path.clone(),
                        crop: uri.crop_key.clone(),
                    };
                    ranges
                        .entry(key)
                        .and_modify(|r| {
                            r.min_t = r.min_t.min(uri.t_secs);
                            r.max_t = r.max_t.max(uri.t_secs);
                            r.loop_clip = r.loop_clip || uri.loop_clip;
                        })
                        .or_insert(ClipRange {
                            min_t: uri.t_secs,
                            max_t: uri.t_secs,
                            crop: uri.crop,
                            loop_clip: uri.loop_clip,
                        });
                }
            }
        }

        for (key, r) in ranges {
            let (mut min_t, mut max_t, crop, loop_clip) = (r.min_t, r.max_t, r.crop, r.loop_clip);
            if !std::path::Path::new(&key.path).exists() {
                continue;
            }
            let dur = self.probe_duration(&key.path);
            if loop_clip {
                if let Some(d) = dur {
                    if d > 0.05 && max_t >= d {
                        min_t = 0.0;
                        max_t = d;
                    }
                }
            } else if let Some(d) = dur {
                min_t = min_t.min((d - 0.05).max(0.0));
                max_t = max_t.min(d);
            }

            let span = (max_t - min_t).max(0.0);
            // Cap single pre-warm buffer to 45s (~1350 MJPEG frames) to stay memory-safe.
            if span > 45.0 {
                continue;
            }

            if let Some(frames) = decode_clip_stream(&key.path, min_t, span, fps, crop) {
                if !frames.is_empty() {
                    if let Ok(mut map) = self.prewarmed.lock() {
                        map.insert(
                            key,
                            PrewarmedClip {
                                start_t: min_t,
                                sample_fps: fps,
                                frames,
                            },
                        );
                    }
                }
            }
        }
    }

    /// Resolve a `strok-video://` or `strok-image://` URI to raster bytes.
    /// Returns `None` for regular file paths so `usvg` handles them normally.
    pub fn resolve(&self, href: &str) -> Option<MediaImage> {
        if href.starts_with("strok-video://") {
            return self.resolve_video(href);
        }
        if href.starts_with("strok-image://") {
            return self.resolve_cropped_image(href);
        }
        None
    }

    fn resolve_video(&self, href: &str) -> Option<MediaImage> {
        let uri = parse_video_uri(href)?;
        let mut t = uri.t_secs.max(0.0);

        if uri.loop_clip {
            if let Some(dur) = self.probe_duration(&uri.path) {
                if dur > 0.05 {
                    t %= dur;
                }
            }
        }

        // Fast path: O(1) lookup in pre-warmed MJPEG buffer.
        let key = ClipKey {
            path: uri.path.clone(),
            crop: uri.crop_key.clone(),
        };
        if let Ok(map) = self.prewarmed.lock() {
            if let Some(clip) = map.get(&key) {
                let end_t =
                    clip.start_t + (clip.frames.len().saturating_sub(1) as f64) / clip.sample_fps;
                if t >= clip.start_t - 0.2 && t <= end_t + 0.5 {
                    let idx = ((t - clip.start_t) * clip.sample_fps)
                        .round()
                        .clamp(0.0, clip.frames.len().saturating_sub(1) as f64)
                        as usize;
                    if let Some(frame) = clip.frames.get(idx) {
                        return Some(MediaImage {
                            bytes: Arc::clone(frame),
                            format: MediaFormat::Jpeg,
                        });
                    }
                }
            }
        }

        // Fallback: cached single-frame ffmpeg extraction (used by --filmstrip and render --at).
        if let Ok(map) = self.single_frames.lock() {
            if let Some(cached) = map.get(href) {
                return cached.clone();
            }
        }

        let mut frame = decode_single_video_frame(&uri.path, t, uri.crop);
        // If requested timestamp is past EOF, gracefully hold the last frame.
        if frame.is_none() {
            if let Some(dur) = self.probe_duration(&uri.path) {
                if dur > 0.05 && t >= dur - 0.1 {
                    frame = decode_single_video_frame(&uri.path, (dur - 0.08).max(0.0), uri.crop);
                }
            }
        }

        if let Ok(mut map) = self.single_frames.lock() {
            map.insert(href.to_string(), frame.clone());
        }
        frame
    }

    fn resolve_cropped_image(&self, href: &str) -> Option<MediaImage> {
        if let Ok(map) = self.single_frames.lock() {
            if let Some(cached) = map.get(href) {
                return cached.clone();
            }
        }
        let uri = parse_image_uri(href)?;
        let img = decode_cropped_image(&uri.path, uri.crop);
        if let Ok(mut map) = self.single_frames.lock() {
            map.insert(href.to_string(), img.clone());
        }
        img
    }

    fn probe_duration(&self, path: &str) -> Option<f64> {
        if let Ok(map) = self.durations.lock() {
            if let Some(&dur) = map.get(path) {
                return dur;
            }
        }
        let out = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "default=noprint_wrappers=1:nokey=1",
                path,
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let dur = if out.status.success() {
            String::from_utf8_lossy(&out.stdout)
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v > 0.0)
        } else {
            None
        };
        if let Ok(mut map) = self.durations.lock() {
            map.insert(path.to_string(), dur);
        }
        dur
    }
}

fn extract_media_hrefs(svg: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = svg;
    while let Some(pos) = rest.find("href=\"") {
        let after = &rest[pos + 6..];
        let Some(end) = after.find('"') else {
            break;
        };
        let raw = &after[..end];
        if raw.starts_with("strok-video://") || raw.starts_with("strok-image://") {
            out.push(raw.replace("&amp;", "&"));
        }
        rest = &after[end + 1..];
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_crop_str(s: &str) -> Option<(f64, f64, f64, f64)> {
    let parts: Vec<f64> = s
        .split(',')
        .map(|p| p.trim().parse::<f64>().ok())
        .collect::<Option<Vec<_>>>()?;
    if parts.len() == 4 && parts[2] > 0.0 && parts[3] > 0.0 {
        Some((parts[0], parts[1], parts[2], parts[3]))
    } else {
        None
    }
}

fn parse_video_uri(href: &str) -> Option<VideoUri> {
    let rest = href.strip_prefix("strok-video://")?;
    let (raw_path, query) = match rest.split_once('?') {
        Some((p, q)) => (p, q),
        None => (rest, ""),
    };
    let path = percent_decode(raw_path);
    let mut t_secs = 0.0;
    let mut crop = None;
    let mut crop_key = None;
    let mut loop_clip = false;

    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        match k {
            "t" => {
                if let Ok(ms) = v.parse::<f64>() {
                    t_secs = (ms / 1000.0).max(0.0);
                }
            }
            "crop" => {
                if let Some(c) = parse_crop_str(v) {
                    crop = Some(c);
                    crop_key = Some(v.to_string());
                }
            }
            "loop" => {
                loop_clip = v == "1" || v == "true";
            }
            _ => {}
        }
    }

    Some(VideoUri {
        path,
        t_secs,
        crop,
        crop_key,
        loop_clip,
    })
}

fn parse_image_uri(href: &str) -> Option<ImageUri> {
    let rest = href.strip_prefix("strok-image://")?;
    let (raw_path, query) = rest.split_once('?')?;
    let path = percent_decode(raw_path);
    let mut crop = None;
    for pair in query.split('&') {
        if let Some(("crop", v)) = pair.split_once('=') {
            crop = parse_crop_str(v);
        }
    }
    Some(ImageUri { path, crop: crop? })
}

/// Build an ffmpeg `crop=` filter expression.
/// Values all `<= 1.0` are treated as normalized fractions of `(iw, ih)`;
/// any value `> 1.0` is treated as pixels.
fn build_crop_filter((x, y, w, h): (f64, f64, f64, f64)) -> String {
    if x <= 1.0 && y <= 1.0 && w <= 1.0 && h <= 1.0 {
        format!(
            "crop=w=min(iw\\,max(1\\,iw*{w:.6})):h=min(ih\\,max(1\\,ih*{h:.6})):x=min(iw-1\\,max(0\\,iw*{x:.6})):y=min(ih-1\\,max(0\\,ih*{y:.6}))"
        )
    } else {
        format!(
            "crop=w=min(iw\\,max(1\\,{w:.3})):h=min(ih\\,max(1\\,{h:.3})):x=min(iw-1\\,max(0\\,{x:.3})):y=min(ih-1\\,max(0\\,{y:.3}))"
        )
    }
}

fn decode_clip_stream(
    path: &str,
    start_t: f64,
    span_secs: f64,
    fps: f64,
    crop: Option<(f64, f64, f64, f64)>,
) -> Option<Vec<Arc<Vec<u8>>>> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-v", "error", "-nostdin"]);
    // Hybrid fast+accurate seek: coarse input seek 1s before target, then exact output seek.
    if start_t > 1.5 {
        cmd.args(["-ss", &format!("{:.4}", start_t - 1.0), "-i", path]);
        cmd.args(["-ss", "1.0"]);
    } else {
        cmd.args(["-ss", &format!("{:.4}", start_t), "-i", path]);
    }

    if span_secs < 0.001 {
        if let Some(c) = crop {
            cmd.args(["-vf", &build_crop_filter(c)]);
        }
        cmd.args(["-frames:v", "1"]);
    } else {
        let mut vf = Vec::new();
        if let Some(c) = crop {
            vf.push(build_crop_filter(c));
        }
        vf.push(format!("fps={fps:.4}"));
        cmd.args(["-t", &format!("{:.4}", span_secs + 0.15)]);
        cmd.args(["-vf", &vf.join(",")]);
    }

    cmd.args([
        "-an",
        "-sn",
        "-f",
        "image2pipe",
        "-vcodec",
        "mjpeg",
        "-q:v",
        "3",
        "pipe:1",
    ]);
    cmd.stdout(Stdio::piped()).stderr(Stdio::null());

    let out = cmd.output().ok()?;
    if !out.status.success() || out.stdout.is_empty() {
        return None;
    }
    let frames = split_mjpeg_frames(&out.stdout);
    if frames.is_empty() {
        None
    } else {
        Some(frames)
    }
}

fn decode_single_video_frame(
    path: &str,
    t_secs: f64,
    crop: Option<(f64, f64, f64, f64)>,
) -> Option<MediaImage> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-v", "error", "-nostdin"]);
    if t_secs > 1.5 {
        cmd.args(["-ss", &format!("{:.4}", t_secs - 1.0), "-i", path]);
        cmd.args(["-ss", "1.0"]);
    } else {
        cmd.args(["-ss", &format!("{:.4}", t_secs), "-i", path]);
    }
    if let Some(c) = crop {
        cmd.args(["-vf", &build_crop_filter(c)]);
    }
    cmd.args([
        "-frames:v",
        "1",
        "-an",
        "-sn",
        "-f",
        "image2pipe",
        "-vcodec",
        "mjpeg",
        "-q:v",
        "3",
        "pipe:1",
    ]);
    cmd.stdout(Stdio::piped()).stderr(Stdio::null());

    let out = cmd.output().ok()?;
    if !out.status.success() || out.stdout.is_empty() {
        return None;
    }
    let frames = split_mjpeg_frames(&out.stdout);
    let first = frames.into_iter().next()?;
    Some(MediaImage {
        bytes: first,
        format: MediaFormat::Jpeg,
    })
}

fn decode_cropped_image(path: &str, crop: (f64, f64, f64, f64)) -> Option<MediaImage> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-v",
        "error",
        "-nostdin",
        "-i",
        path,
        "-vf",
        &build_crop_filter(crop),
        "-frames:v",
        "1",
        "-f",
        "image2pipe",
        "-vcodec",
        "png",
        "pipe:1",
    ]);
    cmd.stdout(Stdio::piped()).stderr(Stdio::null());
    let out = cmd.output().ok()?;
    if !out.status.success() || out.stdout.is_empty() {
        return None;
    }
    Some(MediaImage {
        bytes: Arc::new(out.stdout),
        format: MediaFormat::Png,
    })
}

/// Split a concatenated MJPEG byte stream into individual JPEG images by
/// walking JPEG markers properly (immune to APPn/EXIF thumbnails).
fn split_mjpeg_frames(data: &[u8]) -> Vec<Arc<Vec<u8>>> {
    let mut frames = Vec::new();
    let len = data.len();
    let mut i = 0;

    while i + 1 < len {
        // Seek SOI marker (0xFF 0xD8).
        if data[i] != 0xFF || data[i + 1] != 0xD8 {
            i += 1;
            continue;
        }
        let start = i;
        i += 2;
        let mut found_eoi = false;

        while i + 1 < len {
            if data[i] != 0xFF {
                i += 1;
                continue;
            }
            // Skip fill 0xFF bytes.
            while i < len && data[i] == 0xFF {
                i += 1;
            }
            if i >= len {
                break;
            }
            let marker = data[i];
            i += 1;

            if marker == 0xD9 {
                // EOI
                frames.push(Arc::new(data[start..i].to_vec()));
                found_eoi = true;
                break;
            } else if marker == 0x00 || (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
                // Byte-stuffed zero, RSTn, or TEM — no length field.
                continue;
            } else if marker == 0xDA {
                // SOS: skip header length, then scan entropy data until next non-stuffed marker.
                if i + 2 > len {
                    break;
                }
                let seg_len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
                if seg_len < 2 || i + seg_len > len {
                    break;
                }
                i += seg_len;
                while i + 1 < len {
                    if data[i] == 0xFF {
                        let next = data[i + 1];
                        if next == 0x00 || (0xD0..=0xD7).contains(&next) {
                            i += 2;
                        } else if next == 0xFF {
                            i += 1;
                        } else {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
            } else {
                // Length-prefixed segment (APPn, DQT, DHT, SOFn, DRI, COM, etc.).
                if i + 2 > len {
                    break;
                }
                let seg_len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
                if seg_len < 2 || i + seg_len > len {
                    break;
                }
                i += seg_len;
            }
        }

        if !found_eoi {
            break;
        }
    }

    frames
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_video_uri_roundtrips_params() {
        let uri = parse_video_uri(
            "strok-video:///tmp/demo%20clip.mp4?t=2500&crop=0.1,0.2,0.8,0.6&loop=1",
        )
        .expect("should parse");
        assert_eq!(uri.path, "/tmp/demo clip.mp4");
        assert!((uri.t_secs - 2.5).abs() < 1e-6);
        assert_eq!(uri.crop, Some((0.1, 0.2, 0.8, 0.6)));
        assert!(uri.loop_clip);
    }

    #[test]
    fn split_mjpeg_handles_two_synthetic_frames() {
        // Minimal valid SOI + APP0 (len 4) + SOS (len 4) + entropy + EOI repeated twice.
        let mut frame = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0xAA, 0xBB];
        frame.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x04, 0x00, 0x00, 0x12, 0xFF, 0x00, 0x34]);
        frame.extend_from_slice(&[0xFF, 0xD9]);
        let mut stream = frame.clone();
        stream.extend_from_slice(&frame);
        let parts = split_mjpeg_frames(&stream);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].as_slice(), frame.as_slice());
        assert_eq!(parts[1].as_slice(), frame.as_slice());
    }
}
