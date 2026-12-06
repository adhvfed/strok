//! Parallel multi-frame rendering, timestamped filmstrips, and video encoding
//! (`mp4`, `webm`, `gif`, `mov`, or PNG sequence) for Strøk Motion.

use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use strok_core::animate::{evaluate_source_at, TimeContext};
use strok_core::{dsl_parse, resolve};
use strok_render::{
    contact_sheet, stamp_timestamp_badge, target_dimensions, RenderContext, RenderOptions,
    SheetOptions, SheetTile,
};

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

/// Resolve `(duration, fps, doc_w, doc_h)` from the document's `timeline` block
/// and CLI overrides.
pub fn resolve_timing(
    source: &str,
    file_path: Option<&Path>,
    opts: &AnimateOptions,
) -> Result<(f64, f64, f64, f64)> {
    let base_scene = match file_path {
        Some(p) => dsl_parse::parse_file_with_path(source, p),
        None => dsl_parse::parse_file(source),
    }
    .context("failed to parse .strok document")?;

    let tl = base_scene.timeline.as_ref();
    let duration = opts
        .duration
        .or_else(|| tl.map(|t| t.duration))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "animation duration is not set — add a `timeline duration=6s fps=30` block \
                 to the .strok file or pass --duration (e.g. --duration 4s)"
            )
        })?;
    if duration <= 0.0 || !duration.is_finite() {
        bail!("animation duration must be greater than 0");
    }

    let fps = opts.fps.or_else(|| tl.map(|t| t.fps)).unwrap_or(30.0);
    if fps <= 0.0 || !fps.is_finite() {
        bail!("animation fps must be greater than 0");
    }

    Ok((
        duration,
        fps,
        base_scene.document_size.w,
        base_scene.document_size.h,
    ))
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
    let scene = evaluate_source_at(source, file_path, time, scheme)
        .with_context(|| format!("failed to evaluate scene at t={:.3}s", time.t))?;
    let w = scene.document_size.w;
    let h = scene.document_size.h;
    let svg = resolve::resolve_scene(&scene);
    Ok((svg, w, h))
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
    let (duration, fps, doc_w, doc_h) = resolve_timing(source, file_path, opts)?;
    let n = frame_count.max(1);

    // Default tile width caps at 420px so an 8-frame strip stays fast and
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

    let render_opts = RenderOptions {
        width: Some(tile_w),
        height: Some(tile_h),
        background: opts.background.clone(),
        color: opts.color.clone(),
        region: None,
    };
    let ctx = RenderContext::new();
    let workers = worker_count(opts.workers).min(n);

    let mut tiles: Vec<Option<SheetTile>> = (0..n).map(|_| None).collect();
    let scheme = opts.scheme.as_deref();

    // Render tiles in parallel chunks.
    let chunk_size = n.div_ceil(workers);
    let results: Result<Vec<(usize, SheetTile)>> = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for (chunk_idx, chunk) in timestamps.chunks(chunk_size).enumerate() {
            let base_idx = chunk_idx * chunk_size;
            let ctx_ref = &ctx;
            let opts_ref = &render_opts;
            handles.push(scope.spawn(move || -> Result<Vec<(usize, SheetTile)>> {
                let mut local = Vec::with_capacity(chunk.len());
                for (offset, &t) in chunk.iter().enumerate() {
                    let idx = base_idx + offset;
                    let tc = TimeContext::at_seconds(t, duration, fps);
                    let (svg, dw, dh) = render_frame_svg(source, file_path, tc, scheme)?;
                    let label = format!("t={:.2}s", t);
                    let badged = stamp_timestamp_badge(&svg, dw, dh, &label);
                    let png = ctx_ref
                        .render_svg_to_png(&badged, tile_w, tile_h, dw, dh, opts_ref)
                        .with_context(|| format!("failed to rasterize filmstrip frame {idx}"))?;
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
    let (duration, fps, doc_w, doc_h) = resolve_timing(source, file_path, opts)?;
    let (w, h) = target_dimensions(doc_w, doc_h, opts.width, opts.height);
    let total_frames = (duration * fps).round().max(1.0) as u32;

    std::fs::create_dir_all(out_dir)
        .with_context(|| format!("failed to create frames directory '{}'", out_dir.display()))?;

    let render_opts = RenderOptions {
        width: Some(w),
        height: Some(h),
        background: opts.background.clone(),
        color: opts.color.clone(),
        region: None,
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
            handles.push(scope.spawn(move || -> Result<()> {
                for &frame_idx in chunk {
                    let tc = TimeContext::at_frame(frame_idx, duration, fps);
                    let (svg, dw, dh) = render_frame_svg(source, file_path, tc, scheme)?;
                    let png = ctx_ref
                        .render_svg_to_png(&svg, w, h, dw, dh, opts_ref)
                        .with_context(|| format!("failed to render frame {frame_idx}"))?;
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
/// directly into `ffmpeg` to produce `.mp4`, `.mov`, `.webm`, or `.gif`.
pub fn render_video(
    source: &str,
    file_path: Option<&Path>,
    opts: &AnimateOptions,
    out_path: &Path,
) -> Result<VideoReport> {
    let started = Instant::now();
    let format = VideoFormat::from_path(out_path)?;
    let (duration, fps, doc_w, doc_h) = resolve_timing(source, file_path, opts)?;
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
        "-an",
    ]);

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
        }
        VideoFormat::Gif => {
            cmd.args([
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

    let render_opts = RenderOptions {
        width: Some(w),
        height: Some(h),
        background: opts.background.clone(),
        color: opts.color.clone(),
        region: None,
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
                handles.push(scope.spawn(move || -> Result<Vec<(u32, Vec<u8>)>> {
                    let mut local = Vec::with_capacity(chunk.len());
                    for &frame_idx in chunk {
                        let tc = TimeContext::at_frame(frame_idx, duration, fps);
                        let (svg, dw, dh) = render_frame_svg(source, file_path, tc, scheme)?;
                        let rgba = ctx_ref
                            .render_svg_to_rgba(&svg, w, h, dw, dh, opts_ref)
                            .with_context(|| format!("failed to render frame {frame_idx}"))?;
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
