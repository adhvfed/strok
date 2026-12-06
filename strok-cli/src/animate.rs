//! Parallel multi-frame rendering, multi-shot sequences with transitions & audio,
//! timestamped filmstrips, and video encoding (`mp4`, `webm`, `gif`, `mov`, or
//! PNG sequence) for Strøk Motion.

use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use lovelace::video::{analyze_wav_for_video, render_file_for_video, VideoAudioBundle};
use strok_core::animate::{
    evaluate_source_at, AudioFrameSignals, Sequence, TimeContext, Transition,
};
use strok_core::{dsl_parse, resolve};
use strok_render::{
    contact_sheet, encode_rgba_png, stamp_timestamp_badge, target_dimensions, RenderContext,
    RenderOptions, SheetOptions, SheetTile,
};

use crate::media::VideoMediaCache;

#[derive(Debug, Clone, Default)]
pub struct AnimateOptions {
    pub duration: Option<f64>,
    pub fps: Option<f64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub background: Option<String>,
    pub color: Option<String>,
    pub scheme: Option<String>,
    pub crf: Option<u8>,
    pub workers: Option<usize>,
    pub audio: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct VideoReport {
    pub out_path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub frames: u32,
    pub fps: f64,
    pub duration: f64,
    pub elapsed_secs: f64,
}

#[derive(Debug, Clone, Copy)]
enum VideoFormat {
    Mp4,
    Webm,
    Gif,
}

impl VideoFormat {
    fn from_path(path: &Path) -> Result<Self> {
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase());
        match ext.as_deref() {
            Some("mp4") | Some("mov") | Some("m4v") => Ok(Self::Mp4),
            Some("webm") => Ok(Self::Webm),
            Some("gif") => Ok(Self::Gif),
            Some(other) => bail!(
                "unsupported video extension '.{}' (supported: .mp4, .mov, .webm, .gif; \
                 use --filmstrip for a contact-sheet PNG or --frames-dir for a PNG sequence)",
                other
            ),
            None => bail!(
                "output path '{}' needs a file extension (.mp4, .mov, .webm, or .gif)",
                path.display()
            ),
        }
    }
}

/// True when `path` is a Lovelace score (`.lace` or `.lovelace`).
fn is_lovelace_path(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("lace" | "lovelace")
    )
}

/// True when `path` is a `.wav` audio file.
fn is_wav_path(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("wav")
    )
}

/// Render a `.lace` score in-process (or analyze a `.wav` file) into a shared
/// [`VideoAudioBundle`] with tempo map, sections, and per-frame reactive envelopes.
fn load_audio_bundle(
    path: &Path,
    fps: f64,
    bpm_hint: Option<f64>,
) -> Result<Option<Arc<VideoAudioBundle>>> {
    if !path.exists() {
        bail!("audio file '{}' not found", path.display());
    }
    if is_lovelace_path(path) {
        let bundle = render_file_for_video(path, fps, None).map_err(|e| {
            anyhow::anyhow!("failed to render Lovelace score '{}': {e}", path.display())
        })?;
        return Ok(Some(Arc::new(bundle)));
    }
    if is_wav_path(path) {
        let bundle = analyze_wav_for_video(path, fps, bpm_hint).map_err(|e| {
            anyhow::anyhow!("failed to analyze WAV audio '{}': {e}", path.display())
        })?;
        return Ok(Some(Arc::new(bundle)));
    }
    Ok(None)
}

/// Sample a single frame's audio-reactive signals for `strok-core`.
fn signals_at(bundle: Option<&VideoAudioBundle>, t: f64) -> Option<Arc<AudioFrameSignals>> {
    let f = bundle?.sample_at(t)?;
    Some(Arc::new(AudioFrameSignals {
        bpm: f.bpm,
        beat: f.beat,
        bar: f.bar,
        beat_phase: f.beat_phase,
        rms: f.rms,
        peak: f.peak,
        bass: f.bass,
        mid: f.mid,
        high: f.high,
        onset: f.onset,
        stems: f.stems,
    }))
}

/// Sample audio-reactive signals for a single standalone `strok render --at` call.
pub fn sample_audio_signals_at(
    audio_path: &Path,
    fps: f64,
    bpm_hint: Option<f64>,
    t: f64,
) -> Result<Option<Arc<AudioFrameSignals>>> {
    let bundle = load_audio_bundle(audio_path, fps, bpm_hint)?;
    Ok(signals_at(bundle.as_deref(), t))
}

/// Removes temporary materialized `.wav` files (rendered from `.lace`) on drop.
struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Materialize an ffmpeg-readable audio path. For `.lace` scores, writes the
/// already-rendered in-process PCM samples to a temporary WAV cleaned up on drop.
fn prepare_ffmpeg_audio_input(
    audio_path: &Path,
    bundle: Option<&VideoAudioBundle>,
) -> Result<(PathBuf, Option<TempFileGuard>)> {
    if is_lovelace_path(audio_path) {
        let b = bundle.ok_or_else(|| {
            anyhow::anyhow!("Lovelace score '{}' was not rendered", audio_path.display())
        })?;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = std::env::temp_dir().join(format!(
            "strok-lovelace-{}-{}.wav",
            std::process::id(),
            nanos
        ));
        lovelace::write_wav(&tmp, &b.samples, b.sample_rate, b.channels as u16)
            .map_err(|e| anyhow::anyhow!("failed to write temporary Lovelace WAV: {e}"))?;
        return Ok((tmp.clone(), Some(TempFileGuard(tmp))));
    }
    if !audio_path.exists() {
        bail!("audio file '{}' not found", audio_path.display());
    }
    Ok((audio_path.to_path_buf(), None))
}

/// Format a concise musical bar.beat tag (1-indexed, e.g. `B2.3`) when audio is active.
fn musical_tag(bundle: Option<&VideoAudioBundle>, t: f64) -> Option<String> {
    let f = bundle?.sample_at(t)?;
    let bpb = bundle?.beats_per_bar.max(1.0);
    let bar_num = f.bar.floor().max(0.0) as u32 + 1;
    let beat_in_bar = (f.beat.rem_euclid(bpb)).floor().max(0.0) as u32 + 1;
    Some(format!("B{bar_num}.{beat_in_bar}"))
}

/// Preloaded shot inside a compiled [`SequencePlan`].
struct LoadedShot {
    index: usize,
    path: PathBuf,
    source: String,
    start: f64,
    end: f64,
    duration: f64,
    section: Option<String>,
    transition_in: Transition,
    scheme: Option<String>,
}

/// Either a single animated `.strok` scene or a multi-shot `sequence` movie.
enum RenderPlan<'a> {
    Single {
        source: &'a str,
        file_path: Option<&'a Path>,
        duration: f64,
        fps: f64,
        doc_w: f64,
        doc_h: f64,
        audio: Option<PathBuf>,
        audio_bundle: Option<Arc<VideoAudioBundle>>,
    },
    Sequence {
        shots: Vec<LoadedShot>,
        duration: f64,
        fps: f64,
        bpm: f64,
        beats_per_bar: f64,
        doc_w: f64,
        doc_h: f64,
        audio: Option<PathBuf>,
        audio_bundle: Option<Arc<VideoAudioBundle>>,
    },
}

impl<'a> RenderPlan<'a> {
    fn build(source: &'a str, file_path: Option<&'a Path>, opts: &AnimateOptions) -> Result<Self> {
        let base_scene = match file_path {
            Some(p) => dsl_parse::parse_file_with_path(source, p),
            None => dsl_parse::parse_file(source),
        }
        .context("failed to parse .strok document")?;

        if let Some(seq) = base_scene.sequence {
            return Self::build_sequence(
                seq,
                file_path,
                base_scene.document_size.w,
                base_scene.document_size.h,
                opts,
            );
        }

        let base_dir = file_path
            .and_then(|p| p.parent())
            .unwrap_or_else(|| Path::new("."));

        let tl = base_scene.timeline.as_ref();
        let fps = opts.fps.or_else(|| tl.map(|t| t.fps)).unwrap_or(30.0);
        if fps <= 0.0 || !fps.is_finite() {
            bail!("animation fps must be greater than 0");
        }

        let audio = opts
            .audio
            .clone()
            .or_else(|| tl.and_then(|t| t.audio.as_ref().map(|rel| base_dir.join(rel))));
        let audio_bundle = match audio.as_deref() {
            Some(ap) => load_audio_bundle(ap, fps, tl.and_then(|t| t.bpm))?,
            None => None,
        };

        let duration = opts
            .duration
            .or_else(|| tl.map(|t| t.duration))
            .or_else(|| audio_bundle.as_ref().map(|b| b.duration_s))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "animation duration is not set — add a `timeline duration=6s fps=30` block \
                     to the .strok file, attach a `.lace` soundtrack, or pass --duration"
                )
            })?;
        if duration <= 0.0 || !duration.is_finite() {
            bail!("animation duration must be greater than 0");
        }

        Ok(Self::Single {
            source,
            file_path,
            duration,
            fps,
            doc_w: base_scene.document_size.w,
            doc_h: base_scene.document_size.h,
            audio,
            audio_bundle,
        })
    }

    fn build_sequence(
        seq: Sequence,
        file_path: Option<&Path>,
        doc_w: f64,
        doc_h: f64,
        opts: &AnimateOptions,
    ) -> Result<Self> {
        let base_dir = file_path
            .and_then(|p| p.parent())
            .unwrap_or_else(|| Path::new("."));

        let fps = opts.fps.unwrap_or(seq.fps);
        if fps <= 0.0 || !fps.is_finite() {
            bail!("sequence fps must be greater than 0");
        }

        let audio = opts
            .audio
            .clone()
            .or_else(|| seq.audio.as_ref().map(|rel| base_dir.join(rel)));
        let audio_bundle = match audio.as_deref() {
            Some(ap) => load_audio_bundle(ap, fps, seq.bpm)?,
            None => None,
        };

        let bpm = seq
            .bpm
            .or_else(|| audio_bundle.as_ref().map(|b| b.base_bpm))
            .unwrap_or(120.0);
        let beats_per_bar = audio_bundle
            .as_ref()
            .map(|b| b.beats_per_bar)
            .unwrap_or(4.0);

        let sections = audio_bundle
            .as_ref()
            .map(|b| b.sections.as_slice())
            .unwrap_or(&[]);
        let mut used_sections = vec![false; sections.len()];

        let mut shots: Vec<LoadedShot> = Vec::with_capacity(seq.shots.len());
        let mut cursor = 0.0_f64;

        for (idx, shot) in seq.shots.into_iter().enumerate() {
            let shot_path = base_dir.join(&shot.path);
            let shot_source = std::fs::read_to_string(&shot_path).with_context(|| {
                format!(
                    "sequence shot {} failed to read '{}'",
                    idx + 1,
                    shot_path.display()
                )
            })?;
            let parsed_shot = dsl_parse::parse_file_with_path(&shot_source, &shot_path)
                .with_context(|| {
                    format!(
                        "sequence shot {} failed to parse '{}'",
                        idx + 1,
                        shot_path.display()
                    )
                })?;

            let (start, end, duration) = if let Some(ref sec_name) = shot.section {
                if sections.is_empty() {
                    bail!(
                        "shot {} ('{}') requests `section={}`, but no Lovelace `.lace` soundtrack with named sections is attached",
                        idx + 1,
                        shot.path,
                        sec_name
                    );
                }
                let matched_idx = sections
                    .iter()
                    .enumerate()
                    .find(|(i, s)| !used_sections[*i] && s.name == *sec_name)
                    .or_else(|| {
                        sections
                            .iter()
                            .enumerate()
                            .find(|(_, s)| s.name == *sec_name)
                    })
                    .map(|(i, _)| i);
                let Some(si) = matched_idx else {
                    let available: Vec<&str> = sections.iter().map(|s| s.name.as_str()).collect();
                    bail!(
                        "shot {} ('{}') references unknown Lovelace section '{}' (available sections: {})",
                        idx + 1,
                        shot.path,
                        sec_name,
                        available.join(", ")
                    );
                };
                used_sections[si] = true;
                let sec = &sections[si];
                let raw_start = sec.start_s;
                let raw_end = sec.end_s.max(raw_start + 1e-3);
                let raw_dur = raw_end - raw_start;

                // Center overlapping transitions across the exact musical barline
                // so subsequent sections never drift out of sync with the score.
                let overlap = shot.transition.overlap_secs_at(bpm, beats_per_bar);
                let mut start = raw_start;
                if idx > 0 && overlap > 0.0 {
                    let prev_dur = shots[idx - 1].duration;
                    let half = (overlap * 0.5).min(prev_dur * 0.4).min(raw_dur * 0.4);
                    shots[idx - 1].end += half;
                    shots[idx - 1].duration = shots[idx - 1].end - shots[idx - 1].start;
                    start = (raw_start - half).max(0.0);
                }
                let end = raw_end;
                cursor = cursor.max(end);
                (start, end, end - start)
            } else {
                let duration = shot
                    .duration
                    .map(|d| d.to_seconds(bpm, beats_per_bar))
                    .or_else(|| parsed_shot.timeline.as_ref().map(|tl| tl.duration))
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "shot {} ('{}') has no duration — set `duration=...`, `section=...`, or add a `timeline` block inside it",
                            idx + 1,
                            shot.path
                        )
                    })?;

                let start = if idx == 0 {
                    0.0
                } else {
                    let prev_dur = shots[idx - 1].duration;
                    let overlap = shot
                        .transition
                        .overlap_secs_at(bpm, beats_per_bar)
                        .min(prev_dur * 0.5)
                        .min(duration * 0.5);
                    (cursor - overlap).max(0.0)
                };
                let end = start + duration;
                cursor = end;
                (start, end, duration)
            };

            shots.push(LoadedShot {
                index: idx,
                path: shot_path,
                source: shot_source,
                start,
                end,
                duration,
                section: shot.section,
                transition_in: shot.transition,
                scheme: shot.scheme,
            });
        }

        let total_duration = opts.duration.unwrap_or(cursor);
        if total_duration <= 0.0 || !total_duration.is_finite() {
            bail!("sequence total duration must be greater than 0");
        }

        Ok(Self::Sequence {
            shots,
            duration: total_duration,
            fps,
            bpm,
            beats_per_bar,
            doc_w,
            doc_h,
            audio,
            audio_bundle,
        })
    }

    fn duration(&self) -> f64 {
        match self {
            Self::Single { duration, .. } | Self::Sequence { duration, .. } => *duration,
        }
    }

    fn fps(&self) -> f64 {
        match self {
            Self::Single { fps, .. } | Self::Sequence { fps, .. } => *fps,
        }
    }

    fn doc_size(&self) -> (f64, f64) {
        match self {
            Self::Single { doc_w, doc_h, .. } | Self::Sequence { doc_w, doc_h, .. } => {
                (*doc_w, *doc_h)
            }
        }
    }

    fn audio(&self) -> Option<&Path> {
        match self {
            Self::Single { audio, .. } | Self::Sequence { audio, .. } => audio.as_deref(),
        }
    }

    fn audio_bundle(&self) -> Option<&VideoAudioBundle> {
        match self {
            Self::Single { audio_bundle, .. } | Self::Sequence { audio_bundle, .. } => {
                audio_bundle.as_deref()
            }
        }
    }

    /// Sample start/mid/end SVGs across this plan and pre-decode any referenced
    /// `template=video` clips into RAM in one streaming `ffmpeg` pass per clip.
    fn prewarm_media(&self, cache: &VideoMediaCache, scheme_override: Option<&str>) {
        let mut svgs = Vec::new();
        match self {
            Self::Single {
                source,
                file_path,
                duration,
                fps,
                audio_bundle,
                ..
            } => {
                for frac in [0.0_f64, 0.5, 1.0] {
                    let t = duration * frac;
                    let tc = TimeContext::at_seconds(t, *duration, *fps)
                        .with_audio(signals_at(audio_bundle.as_deref(), t));
                    if let Ok((svg, _, _)) =
                        render_frame_svg(source, *file_path, tc, scheme_override)
                    {
                        svgs.push(svg);
                    }
                }
            }
            Self::Sequence {
                shots,
                fps,
                audio_bundle,
                ..
            } => {
                for shot in shots {
                    let sc = scheme_override.or(shot.scheme.as_deref());
                    for frac in [0.0_f64, 0.5, 1.0] {
                        let local_t = shot.duration * frac;
                        let global_t = shot.start + local_t;
                        let tc = TimeContext::at_seconds(local_t, shot.duration, *fps)
                            .with_audio(signals_at(audio_bundle.as_deref(), global_t));
                        if let Ok((svg, _, _)) =
                            render_frame_svg(&shot.source, Some(&shot.path), tc, sc)
                        {
                            svgs.push(svg);
                        }
                    }
                }
            }
        }
        if !svgs.is_empty() {
            cache.prewarm_from_svgs(&svgs, self.fps());
        }
    }

    /// Render a single frame at global timestamp `t` to straight-alpha RGBA8
    /// plus a concise badge label (e.g. `t=1.50s` or `S2·vigil B3.1`).
    fn render_rgba_at(
        &self,
        ctx: &RenderContext,
        t: f64,
        w: u32,
        h: u32,
        render_opts: &RenderOptions,
        scheme_override: Option<&str>,
    ) -> Result<(Vec<u8>, String)> {
        match self {
            Self::Single {
                source,
                file_path,
                duration,
                fps,
                audio_bundle,
                ..
            } => {
                let tc = TimeContext::at_seconds(t, *duration, *fps)
                    .with_audio(signals_at(audio_bundle.as_deref(), t));
                let (svg, dw, dh) = render_frame_svg(source, *file_path, tc, scheme_override)?;
                let rgba = ctx.render_svg_to_rgba(&svg, w, h, dw, dh, render_opts)?;
                let label = match musical_tag(audio_bundle.as_deref(), t) {
                    Some(tag) => format!("{tag} {t:.2}s"),
                    None => format!("t={t:.2}s"),
                };
                Ok((rgba, label))
            }
            Self::Sequence {
                shots,
                fps,
                bpm,
                beats_per_bar,
                audio_bundle,
                ..
            } => render_sequence_rgba(
                ctx,
                shots,
                t,
                *fps,
                *bpm,
                *beats_per_bar,
                audio_bundle.as_deref(),
                w,
                h,
                render_opts,
                scheme_override,
            ),
        }
    }

    /// Render a single frame at global timestamp `t` to PNG bytes (used by
    /// `strok render --at` on sequence files and by `--filmstrip`).
    #[allow(clippy::too_many_arguments)]
    fn render_png_at(
        &self,
        ctx: &RenderContext,
        t: f64,
        w: u32,
        h: u32,
        render_opts: &RenderOptions,
        scheme_override: Option<&str>,
        with_badge: bool,
    ) -> Result<(Vec<u8>, String)> {
        match self {
            Self::Single {
                source,
                file_path,
                duration,
                fps,
                audio_bundle,
                ..
            } => {
                let tc = TimeContext::at_seconds(t, *duration, *fps)
                    .with_audio(signals_at(audio_bundle.as_deref(), t));
                let (svg, dw, dh) = render_frame_svg(source, *file_path, tc, scheme_override)?;
                let label = match musical_tag(audio_bundle.as_deref(), t) {
                    Some(tag) => format!("{tag} {t:.2}s"),
                    None => format!("t={t:.2}s"),
                };
                let final_svg = if with_badge {
                    stamp_timestamp_badge(&svg, dw, dh, &label)
                } else {
                    svg
                };
                let png = ctx.render_svg_to_png(&final_svg, w, h, dw, dh, render_opts)?;
                Ok((png, label))
            }
            Self::Sequence { .. } => {
                let (mut rgba, label) =
                    self.render_rgba_at(ctx, t, w, h, render_opts, scheme_override)?;
                if with_badge {
                    composite_badge_overlay(ctx, &mut rgba, w, h, &label)?;
                }
                let png = encode_rgba_png(w, h, rgba).context("failed to encode PNG frame")?;
                Ok((png, label))
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_sequence_rgba(
    ctx: &RenderContext,
    shots: &[LoadedShot],
    t: f64,
    fps: f64,
    bpm: f64,
    beats_per_bar: f64,
    audio_bundle: Option<&VideoAudioBundle>,
    w: u32,
    h: u32,
    render_opts: &RenderOptions,
    scheme_override: Option<&str>,
) -> Result<(Vec<u8>, String)> {
    let clamped_t = t.max(0.0);
    // Find shots overlapping `clamped_t`.
    let mut active: Vec<&LoadedShot> = shots
        .iter()
        .filter(|s| clamped_t >= s.start && clamped_t < s.end)
        .collect();
    if active.is_empty() {
        if let Some(last) = shots.last() {
            active.push(last);
        } else {
            bail!("sequence has no shots");
        }
    }

    let audio_frame = signals_at(audio_bundle, clamped_t);
    let render_shot = |shot: &LoadedShot| -> Result<Vec<u8>> {
        let local_t = (clamped_t - shot.start).clamp(0.0, shot.duration);
        let tc =
            TimeContext::at_seconds(local_t, shot.duration, fps).with_audio(audio_frame.clone());
        let sc = scheme_override.or(shot.scheme.as_deref());
        let (svg, dw, dh) = render_frame_svg(&shot.source, Some(&shot.path), tc, sc)?;
        let mut shot_opts = render_opts.clone();
        shot_opts.resources_dir = shot.path.parent().map(|p| p.to_path_buf());
        ctx.render_svg_to_rgba(&svg, w, h, dw, dh, &shot_opts)
            .with_context(|| format!("failed to rasterize shot {}", shot.index + 1))
    };

    if active.len() >= 2 {
        let a = active[0];
        let b = active[1];
        let rgba_a = render_shot(a)?;
        let rgba_b = render_shot(b)?;
        let span = (a.end - b.start).max(1e-6);
        let raw_u = ((clamped_t - b.start) / span).clamp(0.0, 1.0);
        let u = raw_u * raw_u * (3.0 - 2.0 * raw_u);
        let blended = match &b.transition_in {
            Transition::Crossfade { .. } => blend_crossfade(&rgba_a, &rgba_b, u),
            Transition::WipeLeft { .. } => blend_wipe(&rgba_a, &rgba_b, w, u, true),
            Transition::WipeRight { .. } => blend_wipe(&rgba_a, &rgba_b, w, u, false),
            _ => rgba_b,
        };
        let label = match musical_tag(audio_bundle, clamped_t) {
            Some(tag) => format!("S{}/S{} {tag}", a.index + 1, b.index + 1),
            None => format!("S{}/S{} {:.2}s", a.index + 1, b.index + 1, clamped_t),
        };
        return Ok((blended, label));
    }

    let shot = active[0];
    let mut rgba = render_shot(shot)?;

    // Apply Fade-in on head of this shot if it enters with `Transition::Fade`.
    if let Transition::Fade { duration, color } = &shot.transition_in {
        let dur_s = duration.to_seconds(bpm, beats_per_bar);
        let half = if shot.index == 0 { dur_s } else { dur_s * 0.5 };
        let into = clamped_t - shot.start;
        if half > 0.0 && into < half {
            let u = (into / half).clamp(0.0, 1.0);
            let smooth = u * u * (3.0 - 2.0 * u);
            let (fr, fg, fb) = parse_hex_rgb(color);
            apply_fade_color(&mut rgba, fr, fg, fb, 1.0 - smooth);
        }
    }

    // Apply Fade-out on tail of this shot if the NEXT shot enters with `Transition::Fade`.
    if let Some(next_shot) = shots.get(shot.index + 1) {
        if let Transition::Fade { duration, color } = &next_shot.transition_in {
            let half = duration.to_seconds(bpm, beats_per_bar) * 0.5;
            let remaining = shot.end - clamped_t;
            if half > 0.0 && remaining < half {
                let u = (1.0 - remaining / half).clamp(0.0, 1.0);
                let smooth = u * u * (3.0 - 2.0 * u);
                let (fr, fg, fb) = parse_hex_rgb(color);
                apply_fade_color(&mut rgba, fr, fg, fb, smooth);
            }
        }
    }

    let label = match (
        shot.section.as_deref(),
        musical_tag(audio_bundle, clamped_t),
    ) {
        (Some(sec), Some(tag)) => format!("S{}·{sec} {tag}", shot.index + 1),
        (Some(sec), None) => format!("S{}·{sec} {:.2}s", shot.index + 1, clamped_t),
        (None, Some(tag)) => format!("S{} {tag}", shot.index + 1),
        (None, None) => format!("S{} {:.2}s", shot.index + 1, clamped_t),
    };
    Ok((rgba, label))
}

fn composite_badge_overlay(
    ctx: &RenderContext,
    base_rgba: &mut [u8],
    w: u32,
    h: u32,
    label: &str,
) -> Result<()> {
    let empty_svg = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{w}\" height=\"{h}\" viewBox=\"0 0 {w} {h}\"></svg>"
    );
    let badge_svg = stamp_timestamp_badge(&empty_svg, w as f64, h as f64, label);
    let overlay = ctx.render_svg_to_rgba(
        &badge_svg,
        w,
        h,
        w as f64,
        h as f64,
        &RenderOptions::default(),
    )?;
    for (dst, src) in base_rgba
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(overlay.as_chunks::<4>().0.iter())
    {
        let sa = src[3] as u32;
        if sa == 0 {
            continue;
        }
        if sa == 255 {
            *dst = *src;
        } else {
            let inv = 255 - sa;
            dst[0] = ((src[0] as u32 * sa + dst[0] as u32 * inv + 127) / 255) as u8;
            dst[1] = ((src[1] as u32 * sa + dst[1] as u32 * inv + 127) / 255) as u8;
            dst[2] = ((src[2] as u32 * sa + dst[2] as u32 * inv + 127) / 255) as u8;
            dst[3] = (sa + (dst[3] as u32 * inv + 127) / 255).min(255) as u8;
        }
    }
    Ok(())
}

fn blend_crossfade(a: &[u8], b: &[u8], u: f64) -> Vec<u8> {
    let w_b = (u.clamp(0.0, 1.0) * 256.0).round() as u32;
    let w_a = 256 - w_b;
    let mut out = Vec::with_capacity(a.len());
    for (&pa, &pb) in a.iter().zip(b.iter()) {
        out.push(((pa as u32 * w_a + pb as u32 * w_b + 128) >> 8) as u8);
    }
    out
}

fn blend_wipe(a: &[u8], b: &[u8], width: u32, u: f64, left_to_right: bool) -> Vec<u8> {
    let w = width.max(1) as f64;
    let feather = (w * 0.04).max(2.0);
    let edge = if left_to_right {
        u * (w + feather * 2.0) - feather
    } else {
        (1.0 - u) * (w + feather * 2.0) - feather
    };
    let mut out = Vec::with_capacity(a.len());
    let row_bytes = width as usize * 4;
    for (row_a, row_b) in a.chunks_exact(row_bytes).zip(b.chunks_exact(row_bytes)) {
        for x in 0..(width as usize) {
            let xf = x as f64;
            let raw_t = if left_to_right {
                (edge - xf) / feather + 0.5
            } else {
                (xf - edge) / feather + 0.5
            };
            let t = raw_t.clamp(0.0, 1.0);
            let wb = (t * 256.0).round() as u32;
            let wa = 256 - wb;
            let off = x * 4;
            for c in 0..4 {
                out.push(
                    ((row_a[off + c] as u32 * wa + row_b[off + c] as u32 * wb + 128) >> 8) as u8,
                );
            }
        }
    }
    out
}

fn parse_hex_rgb(hex: &str) -> (u8, u8, u8) {
    let s = hex.trim_start_matches('#');
    if s.len() >= 6 {
        let r = u8::from_str_radix(&s[0..2], 16).unwrap_or(0);
        let g = u8::from_str_radix(&s[2..4], 16).unwrap_or(0);
        let b = u8::from_str_radix(&s[4..6], 16).unwrap_or(0);
        (r, g, b)
    } else {
        (0, 0, 0)
    }
}

fn apply_fade_color(rgba: &mut [u8], fr: u8, fg: u8, fb: u8, amount: f64) {
    let wf = (amount.clamp(0.0, 1.0) * 256.0).round() as u32;
    let wi = 256 - wf;
    for px in rgba.as_chunks_mut::<4>().0 {
        px[0] = ((px[0] as u32 * wi + fr as u32 * wf + 128) >> 8) as u8;
        px[1] = ((px[1] as u32 * wi + fg as u32 * wf + 128) >> 8) as u8;
        px[2] = ((px[2] as u32 * wi + fb as u32 * wf + 128) >> 8) as u8;
    }
}

fn worker_count(requested: Option<usize>) -> usize {
    requested
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
        })
        .max(1)
}

fn render_frame_svg(
    source: &str,
    file_path: Option<&Path>,
    time: TimeContext,
    scheme: Option<&str>,
) -> Result<(String, f64, f64)> {
    let t = time.t;
    let scene = evaluate_source_at(source, file_path, time, scheme)
        .with_context(|| format!("failed to evaluate scene at t={:.3}s", t))?;
    let w = scene.document_size.w;
    let h = scene.document_size.h;
    let svg = resolve::resolve_scene(&scene);
    Ok((svg, w, h))
}

/// Render a single frame of a `sequence` movie at timestamp `t` seconds to PNG.
pub fn render_sequence_frame_at(
    source: &str,
    file_path: Option<&Path>,
    t: f64,
    opts: &AnimateOptions,
) -> Result<Vec<u8>> {
    let plan = RenderPlan::build(source, file_path, opts)?;
    let (doc_w, doc_h) = plan.doc_size();
    let (w, h) = target_dimensions(doc_w, doc_h, opts.width, opts.height);
    let media_cache = VideoMediaCache::new();
    let render_opts = RenderOptions {
        width: Some(w),
        height: Some(h),
        background: opts.background.clone(),
        color: opts.color.clone(),
        region: None,
        resources_dir: file_path.and_then(|p| p.parent().map(|d| d.to_path_buf())),
        media_resolver: Some(media_cache.resolver()),
    };
    let ctx = RenderContext::new();
    let (png, _) =
        plan.render_png_at(&ctx, t, w, h, &render_opts, opts.scheme.as_deref(), false)?;
    Ok(png)
}

/// Render `frame_count` evenly-spaced timestamps across `0..=duration` with
/// top-left timestamp badges and composite them into a single contact-sheet PNG.
pub fn render_filmstrip_png(
    source: &str,
    file_path: Option<&Path>,
    opts: &AnimateOptions,
    frame_count: usize,
    columns: Option<u32>,
) -> Result<(Vec<u8>, f64, u32, u32)> {
    let plan = RenderPlan::build(source, file_path, opts)?;
    let duration = plan.duration();
    let (doc_w, doc_h) = plan.doc_size();
    let n = frame_count.max(1);

    // Default tile width caps at 420px so an 8–12 frame strip stays fast and
    // legible in multimodal agent review without producing huge PNGs.
    let default_w = if opts.width.is_none() && opts.height.is_none() {
        Some((doc_w.round().max(1.0) as u32).min(420))
    } else {
        opts.width
    };
    let (tile_w, tile_h) = target_dimensions(doc_w, doc_h, default_w, opts.height);

    let timestamps: Vec<f64> = if n == 1 {
        vec![0.0]
    } else {
        (0..n)
            .map(|i| duration * (i as f64) / ((n - 1) as f64))
            .collect()
    };

    let media_cache = VideoMediaCache::new();
    let render_opts = RenderOptions {
        width: Some(tile_w),
        height: Some(tile_h),
        background: opts.background.clone(),
        color: opts.color.clone(),
        region: None,
        resources_dir: file_path.and_then(|p| p.parent().map(|d| d.to_path_buf())),
        media_resolver: Some(media_cache.resolver()),
    };
    let ctx = RenderContext::new();
    let workers = worker_count(opts.workers).min(n);

    let mut tiles: Vec<Option<SheetTile>> = (0..n).map(|_| None).collect();
    let scheme = opts.scheme.as_deref();

    let chunk_size = n.div_ceil(workers);
    let results: Result<Vec<(usize, SheetTile)>> = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for (chunk_idx, chunk) in timestamps.chunks(chunk_size).enumerate() {
            let base_idx = chunk_idx * chunk_size;
            let ctx_ref = &ctx;
            let opts_ref = &render_opts;
            let plan_ref = &plan;
            handles.push(scope.spawn(move || -> Result<Vec<(usize, SheetTile)>> {
                let mut local = Vec::with_capacity(chunk.len());
                for (offset, &t) in chunk.iter().enumerate() {
                    let idx = base_idx + offset;
                    let (png, label) = plan_ref
                        .render_png_at(ctx_ref, t, tile_w, tile_h, opts_ref, scheme, true)?;
                    local.push((idx, SheetTile { name: label, png }));
                }
                Ok(local)
            }));
        }

        let mut all = Vec::with_capacity(n);
        for h in handles {
            let part = h
                .join()
                .map_err(|_| anyhow::anyhow!("filmstrip render worker panicked"))??;
            all.extend(part);
        }
        Ok(all)
    });

    for (idx, tile) in results? {
        tiles[idx] = Some(tile);
    }
    let ordered_tiles: Vec<SheetTile> = tiles.into_iter().flatten().collect();

    let cols = columns.unwrap_or_else(|| (n as u32).min(4)).max(1);
    let sheet_opts = SheetOptions {
        columns: cols,
        padding: 8,
        background: Some("#0d1117".to_string()),
    };
    let png = contact_sheet(&ordered_tiles, &sheet_opts)
        .context("failed to composite filmstrip contact sheet")?;

    Ok((png, duration, tile_w, tile_h))
}

/// Render every frame (`0..total_frames`) as numbered PNGs (`frame_0000.png`, …)
/// into `out_dir`.
pub fn render_frames_dir(
    source: &str,
    file_path: Option<&Path>,
    opts: &AnimateOptions,
    out_dir: &Path,
) -> Result<VideoReport> {
    let started = Instant::now();
    let plan = RenderPlan::build(source, file_path, opts)?;
    let duration = plan.duration();
    let fps = plan.fps();
    let (doc_w, doc_h) = plan.doc_size();
    let (w, h) = target_dimensions(doc_w, doc_h, opts.width, opts.height);
    let total_frames = (duration * fps).round().max(1.0) as u32;

    std::fs::create_dir_all(out_dir)
        .with_context(|| format!("failed to create frames directory '{}'", out_dir.display()))?;

    let media_cache = VideoMediaCache::new();
    plan.prewarm_media(&media_cache, opts.scheme.as_deref());
    let render_opts = RenderOptions {
        width: Some(w),
        height: Some(h),
        background: opts.background.clone(),
        color: opts.color.clone(),
        region: None,
        resources_dir: file_path.and_then(|p| p.parent().map(|d| d.to_path_buf())),
        media_resolver: Some(media_cache.resolver()),
    };
    let ctx = RenderContext::new();
    let workers = worker_count(opts.workers).min(total_frames as usize);
    let scheme = opts.scheme.as_deref();

    let indices: Vec<u32> = (0..total_frames).collect();
    let chunk_size = (total_frames as usize).div_ceil(workers);

    std::thread::scope(|scope| -> Result<()> {
        let mut handles = Vec::new();
        for chunk in indices.chunks(chunk_size) {
            let ctx_ref = &ctx;
            let opts_ref = &render_opts;
            let plan_ref = &plan;
            handles.push(scope.spawn(move || -> Result<()> {
                for &frame_idx in chunk {
                    let t = frame_idx as f64 / fps;
                    let (png, _) =
                        plan_ref.render_png_at(ctx_ref, t, w, h, opts_ref, scheme, false)?;
                    let frame_path = out_dir.join(format!("frame_{:04}.png", frame_idx));
                    std::fs::write(&frame_path, &png)
                        .with_context(|| format!("failed to write '{}'", frame_path.display()))?;
                }
                Ok(())
            }));
        }
        for h in handles {
            h.join()
                .map_err(|_| anyhow::anyhow!("frame render worker panicked"))??;
        }
        Ok(())
    })?;

    Ok(VideoReport {
        out_path: out_dir.to_path_buf(),
        width: w,
        height: h,
        frames: total_frames,
        fps,
        duration,
        elapsed_secs: started.elapsed().as_secs_f64(),
    })
}

/// Render every frame in parallel batches and pipe raw straight-alpha RGBA
/// directly into `ffmpeg` to produce `.mp4`, `.mov`, `.webm`, or `.gif`
/// (with optional muxed audio track).
pub fn render_video(
    source: &str,
    file_path: Option<&Path>,
    opts: &AnimateOptions,
    out_path: &Path,
) -> Result<VideoReport> {
    let started = Instant::now();
    let format = VideoFormat::from_path(out_path)?;
    let plan = RenderPlan::build(source, file_path, opts)?;
    let duration = plan.duration();
    let fps = plan.fps();
    let (doc_w, doc_h) = plan.doc_size();
    let (mut w, mut h) = target_dimensions(doc_w, doc_h, opts.width, opts.height);

    // H.264 with yuv420p requires even width and height.
    if matches!(format, VideoFormat::Mp4) {
        if w % 2 == 1 {
            w += 1;
        }
        if h % 2 == 1 {
            h += 1;
        }
    }

    let total_frames = (duration * fps).round().max(1.0) as u32;

    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("failed to create output directory '{}'", parent.display())
            })?;
        }
    }

    let audio_input = match plan.audio().filter(|_| !matches!(format, VideoFormat::Gif)) {
        Some(ap) => Some(prepare_ffmpeg_audio_input(ap, plan.audio_bundle())?),
        None => None,
    };
    let audio_path = audio_input.as_ref().map(|(p, _)| p.as_path());

    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-y",
        "-loglevel",
        "error",
        "-f",
        "rawvideo",
        "-vcodec",
        "rawvideo",
        "-pix_fmt",
        "rgba",
        "-s",
        &format!("{w}x{h}"),
        "-r",
        &format!("{fps}"),
        "-i",
        "pipe:0",
    ]);

    if let Some(ap) = audio_path {
        cmd.arg("-i").arg(ap);
    }

    match format {
        VideoFormat::Mp4 => {
            let crf = opts.crf.unwrap_or(18).to_string();
            cmd.args([
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-crf",
                &crf,
                "-preset",
                "medium",
                "-movflags",
                "+faststart",
            ]);
            if audio_path.is_some() {
                cmd.args(["-c:a", "aac", "-b:a", "192k", "-shortest"]);
            } else {
                cmd.arg("-an");
            }
        }
        VideoFormat::Webm => {
            let crf = opts.crf.unwrap_or(28).to_string();
            cmd.args([
                "-c:v",
                "libvpx-vp9",
                "-pix_fmt",
                "yuva420p",
                "-crf",
                &crf,
                "-b:v",
                "0",
            ]);
            if audio_path.is_some() {
                cmd.args(["-c:a", "libopus", "-b:a", "160k", "-shortest"]);
            } else {
                cmd.arg("-an");
            }
        }
        VideoFormat::Gif => {
            cmd.args([
                "-an",
                "-vf",
                "split[s0][s1];[s0]palettegen=stats_mode=diff[p];[s1][p]paletteuse=dither=bayer:bayer_scale=3",
                "-loop",
                "0",
            ]);
        }
    }
    cmd.arg(out_path);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            anyhow::anyhow!(
                "ffmpeg not found in PATH — install ffmpeg to encode video \
                 (macOS: `brew install ffmpeg`), or use `--frames-dir` / `--filmstrip`"
            )
        } else {
            anyhow::anyhow!("failed to launch ffmpeg: {e}")
        }
    })?;

    let mut stdin = BufWriter::new(
        child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("failed to open ffmpeg stdin"))?,
    );

    let media_cache = VideoMediaCache::new();
    plan.prewarm_media(&media_cache, opts.scheme.as_deref());
    let render_opts = RenderOptions {
        width: Some(w),
        height: Some(h),
        background: opts.background.clone(),
        color: opts.color.clone(),
        region: None,
        resources_dir: file_path.and_then(|p| p.parent().map(|d| d.to_path_buf())),
        media_resolver: Some(media_cache.resolver()),
    };
    let ctx = RenderContext::new();
    let workers = worker_count(opts.workers);
    let batch_size = (workers * 2).max(4);
    let scheme = opts.scheme.as_deref();

    let mut write_err: Option<anyhow::Error> = None;

    for batch_start in (0..total_frames).step_by(batch_size) {
        let batch_end = (batch_start + batch_size as u32).min(total_frames);
        let batch_len = (batch_end - batch_start) as usize;
        let frame_indices: Vec<u32> = (batch_start..batch_end).collect();
        let active_workers = workers.min(batch_len);
        let chunk_size = batch_len.div_ceil(active_workers);

        let batch_frames: Result<Vec<(u32, Vec<u8>)>> = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for chunk in frame_indices.chunks(chunk_size) {
                let ctx_ref = &ctx;
                let opts_ref = &render_opts;
                let plan_ref = &plan;
                handles.push(scope.spawn(move || -> Result<Vec<(u32, Vec<u8>)>> {
                    let mut local = Vec::with_capacity(chunk.len());
                    for &frame_idx in chunk {
                        let t = frame_idx as f64 / fps;
                        let (rgba, _) =
                            plan_ref.render_rgba_at(ctx_ref, t, w, h, opts_ref, scheme)?;
                        local.push((frame_idx, rgba));
                    }
                    Ok(local)
                }));
            }

            let mut collected = Vec::with_capacity(batch_len);
            for h in handles {
                let part = h
                    .join()
                    .map_err(|_| anyhow::anyhow!("video render worker panicked"))??;
                collected.extend(part);
            }
            collected.sort_by_key(|(idx, _)| *idx);
            Ok(collected)
        });

        let frames = match batch_frames {
            Ok(f) => f,
            Err(e) => {
                write_err = Some(e);
                break;
            }
        };

        for (_, rgba) in frames {
            if let Err(e) = stdin.write_all(&rgba) {
                write_err = Some(anyhow::anyhow!("failed writing frame to ffmpeg: {e}"));
                break;
            }
        }
        if write_err.is_some() {
            break;
        }
    }

    let _ = stdin.flush();
    drop(stdin);

    let mut stderr_buf = String::new();
    if let Some(mut err_pipe) = child.stderr.take() {
        let _ = err_pipe.read_to_string(&mut stderr_buf);
    }

    let status = child.wait().context("failed waiting for ffmpeg to exit")?;

    if let Some(err) = write_err {
        if !stderr_buf.trim().is_empty() {
            return Err(err.context(format!("ffmpeg stderr: {}", stderr_buf.trim())));
        }
        return Err(err);
    }

    if !status.success() {
        bail!(
            "ffmpeg exited with status {}: {}",
            status,
            stderr_buf.trim()
        );
    }

    Ok(VideoReport {
        out_path: out_path.to_path_buf(),
        width: w,
        height: h,
        frames: total_frames,
        fps,
        duration,
        elapsed_secs: started.elapsed().as_secs_f64(),
    })
}
