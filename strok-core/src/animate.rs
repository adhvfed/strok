//! Declarative animation timelines, easing curves, Oklab color morphing, and
//! time-evaluated scenes for Strøk Motion.
//!
//! Every animated `.strok` document stays a valid static document at `t = 0`:
//!
//! - **Procedural motion** evaluates `$t` (seconds), `$p` (0–1 progress),
//!   `$frame`, `$fps`, and `$duration` alongside math/easing functions in
//!   [`crate::expr`].
//! - **Choreographed motion** uses an optional `timeline` block with keyframed
//!   tracks on named nodes/groups (`at`, `offset`, `size`, `scale`, `rotation`,
//!   `opacity`, `blur`, `fill`, `stroke`), individual palette tokens (`token`),
//!   and whole-document colorscheme morphing (`scheme base -> dawn`) in Oklab.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::sync::Arc;

use crate::diagnostics::suggest;
use crate::error::{Result, StrokError};
use crate::resolve;
use crate::scene::{Palette, PlacePosition, Scene, SceneNode};
use crate::shape::Operation;
use crate::types::{fmt_num, Color, Dimension, NormalizedAmount, Rotation};

/// Audio-reactive and musical clock signals injected into a [`TimeContext`]
/// when rendering with a Lovelace `.lace` score or `.wav` soundtrack.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioFrameSignals {
    /// Current tempo in beats per minute.
    pub bpm: f64,
    /// Continuous beat counter from the start of the soundtrack.
    pub beat: f64,
    /// Continuous bar (measure) counter from the start of the soundtrack.
    pub bar: f64,
    /// Sawtooth phase `0.0..1.0` inside the current beat.
    pub beat_phase: f64,
    /// Normalized overall loudness `0.0..1.0`.
    pub rms: f64,
    /// Normalized peak amplitude `0.0..1.0`.
    pub peak: f64,
    /// Low-frequency band energy (20–250 Hz), normalized `0.0..1.0`.
    pub bass: f64,
    /// Mid-frequency band energy (250–2500 Hz), normalized `0.0..1.0`.
    pub mid: f64,
    /// High-frequency band energy (2500–14000 Hz), normalized `0.0..1.0`.
    pub high: f64,
    /// Positive spectral-flux onset punch, normalized `0.0..1.0`.
    pub onset: f64,
    /// Per-named-track post-FX envelopes from Lovelace, normalized `0.0..1.0`.
    pub stems: BTreeMap<String, f64>,
}

impl Default for AudioFrameSignals {
    fn default() -> Self {
        Self {
            bpm: 120.0,
            beat: 0.0,
            bar: 0.0,
            beat_phase: 0.0,
            rms: 0.0,
            peak: 0.0,
            bass: 0.0,
            mid: 0.0,
            high: 0.0,
            onset: 0.0,
            stems: BTreeMap::new(),
        }
    }
}

/// Time state for evaluating an animated frame.
#[derive(Debug, Clone, PartialEq)]
pub struct TimeContext {
    /// Elapsed time in seconds.
    pub t: f64,
    /// Total animation duration in seconds (0 for static scenes).
    pub duration: f64,
    /// Frames per second (default 30).
    pub fps: f64,
    /// Zero-based frame index.
    pub frame: u32,
    /// Optional musical/audio-reactive signals for this frame (O(1) cloned via `Arc`).
    pub audio: Option<Arc<AudioFrameSignals>>,
}

impl Default for TimeContext {
    fn default() -> Self {
        Self {
            t: 0.0,
            duration: 0.0,
            fps: 30.0,
            frame: 0,
            audio: None,
        }
    }
}

impl TimeContext {
    /// Construct a time context at an explicit timestamp in seconds.
    pub fn at_seconds(t: f64, duration: f64, fps: f64) -> Self {
        let safe_fps = if fps > 0.0 && fps.is_finite() {
            fps
        } else {
            30.0
        };
        let safe_t = if t.is_finite() { t.max(0.0) } else { 0.0 };
        let frame = (safe_t * safe_fps).round().max(0.0) as u32;
        Self {
            t: safe_t,
            duration: duration.max(0.0),
            fps: safe_fps,
            frame,
            audio: None,
        }
    }

    /// Construct a time context for frame `frame` at `fps` over `duration`.
    pub fn at_frame(frame: u32, duration: f64, fps: f64) -> Self {
        let safe_fps = if fps > 0.0 && fps.is_finite() {
            fps
        } else {
            30.0
        };
        Self {
            t: frame as f64 / safe_fps,
            duration: duration.max(0.0),
            fps: safe_fps,
            frame,
            audio: None,
        }
    }

    /// Attach audio-reactive / musical signals for this frame.
    pub fn with_audio(mut self, audio: Option<Arc<AudioFrameSignals>>) -> Self {
        self.audio = audio;
        self
    }

    /// Normalized progress `0.0..=1.0` across `duration` (`0.0` when static).
    pub fn progress(&self) -> f64 {
        if self.duration > 0.0 {
            (self.t / self.duration).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

/// A duration or timestamp specified in wall-clock seconds or musical units (`beats`, `bars`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TimeValue {
    Seconds(f64),
    Beats(f64),
    Bars(f64),
}

impl TimeValue {
    /// Parse `"4s"`, `"500ms"`, `"2beats"`, `"1beat"`, `"4bars"`, `"1bar"`, or bare `"4"`.
    pub fn parse(raw: &str) -> Result<Self> {
        let s = raw.trim();
        let (num_str, kind) = if let Some(v) = s.strip_suffix("ms") {
            (v, 0u8)
        } else if let Some(v) = s.strip_suffix("beats") {
            (v, 2u8)
        } else if let Some(v) = s.strip_suffix("beat") {
            (v, 2u8)
        } else if let Some(v) = s.strip_suffix("bars") {
            (v, 3u8)
        } else if let Some(v) = s.strip_suffix("bar") {
            (v, 3u8)
        } else if let Some(v) = s.strip_suffix('s') {
            (v, 1u8)
        } else {
            (s, 1u8)
        };
        let v: f64 = num_str.parse().map_err(|_| {
            StrokError::ParseError(format!(
                "invalid time '{}' (expected e.g. 2.5s, 500ms, 2beats, or 4bars)",
                raw
            ))
        })?;
        if !v.is_finite() || v < 0.0 {
            return Err(StrokError::ParseError(format!(
                "time must be a finite non-negative number, got '{}'",
                raw
            )));
        }
        match kind {
            0 => Ok(Self::Seconds(v * 0.001)),
            2 => Ok(Self::Beats(v)),
            3 => Ok(Self::Bars(v)),
            _ => Ok(Self::Seconds(v)),
        }
    }

    /// Resolve to wall-clock seconds given a tempo (`bpm`) and meter (`beats_per_bar`).
    pub fn to_seconds(self, bpm: f64, beats_per_bar: f64) -> f64 {
        let safe_bpm = if bpm.is_finite() && bpm > 0.0 {
            bpm
        } else {
            120.0
        };
        let safe_bpb = if beats_per_bar.is_finite() && beats_per_bar > 0.0 {
            beats_per_bar
        } else {
            4.0
        };
        match self {
            Self::Seconds(s) => s,
            Self::Beats(b) => b * 60.0 / safe_bpm,
            Self::Bars(bars) => bars * safe_bpb * 60.0 / safe_bpm,
        }
    }

    /// Whether the underlying numeric value is strictly positive.
    pub fn is_positive(self) -> bool {
        match self {
            Self::Seconds(v) | Self::Beats(v) | Self::Bars(v) => v > 0.0 && v.is_finite(),
        }
    }
}

impl fmt::Display for TimeValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Seconds(s) => write!(f, "{}s", fmt_num(s)),
            Self::Beats(b) => {
                if (b - 1.0).abs() < 1e-9 {
                    write!(f, "1beat")
                } else {
                    write!(f, "{}beats", fmt_num(b))
                }
            }
            Self::Bars(bars) => {
                if (bars - 1.0).abs() < 1e-9 {
                    write!(f, "1bar")
                } else {
                    write!(f, "{}bars", fmt_num(bars))
                }
            }
        }
    }
}

/// Top-level `timeline` block stored on a [`Scene`].
#[derive(Debug, Clone, PartialEq)]
pub struct Timeline {
    pub duration: f64,
    pub fps: f64,
    pub bpm: Option<f64>,
    pub audio: Option<String>,
    pub tracks: Vec<Track>,
}

/// One timed interpolation span inside a [`Timeline`].
#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    pub start: f64,
    pub end: f64,
    pub kind: TrackKind,
    pub easing: Easing,
}

/// What a [`Track`] animates.
#[derive(Debug, Clone, PartialEq)]
pub enum TrackKind {
    /// Morph every `$token` smoothly between two colorschemes (`base`/`default`
    /// selects the base palette).
    Scheme { from: String, to: String },
    /// Morph a single palette token between two concrete hex colors.
    TokenColor {
        token: String,
        from: String,
        to: String,
    },
    /// Animate a property on a named `place`, `group`, or `frame`.
    NodeProp {
        target: String,
        prop: AnimProp,
        from: AnimValue,
        to: AnimValue,
    },
    /// Animate the virtual camera (`view`, `zoom`, or `pan`), emitted as SVG `viewBox`.
    Camera {
        prop: CameraProp,
        from: CameraValue,
        to: CameraValue,
    },
}

/// Active camera framing in document coordinates (emitted as SVG `viewBox`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraView {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// Animatable camera channels inside a `timeline`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CameraProp {
    /// Explicit viewBox rectangle `x,y,w,h`.
    View,
    /// Zoom factor centered on the canvas (`1` = full frame, `2` = 2× zoom-in).
    Zoom,
    /// Pan offset `dx,dy` in document coordinates (composes with `zoom`).
    Pan,
}

impl CameraProp {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "view" | "viewbox" => Ok(Self::View),
            "zoom" => Ok(Self::Zoom),
            "pan" => Ok(Self::Pan),
            _ => Err(StrokError::ParseError(format!(
                "unknown camera property '{}' (expected: view, zoom, pan)",
                s
            ))),
        }
    }
}

impl fmt::Display for CameraProp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::View => "view",
            Self::Zoom => "zoom",
            Self::Pan => "pan",
        };
        write!(f, "{name}")
    }
}

/// Endpoint value for a [`TrackKind::Camera`] track.
#[derive(Debug, Clone, PartialEq)]
pub enum CameraValue {
    Rect(f64, f64, f64, f64),
    Scalar(f64),
    Pair(f64, f64),
}

impl CameraValue {
    pub fn parse_for(prop: CameraProp, raw: &str) -> Result<Self> {
        match prop {
            CameraProp::View => {
                let parts: Vec<&str> = raw.split(',').collect();
                if parts.len() != 4 {
                    return Err(StrokError::ParseError(format!(
                        "camera view expects x,y,w,h, got '{}'",
                        raw
                    )));
                }
                let parse_f = |s: &str| {
                    s.trim()
                        .parse::<f64>()
                        .map_err(|_| StrokError::ParseError(format!("invalid number in '{}'", raw)))
                };
                Ok(Self::Rect(
                    parse_f(parts[0])?,
                    parse_f(parts[1])?,
                    parse_f(parts[2])?,
                    parse_f(parts[3])?,
                ))
            }
            CameraProp::Zoom => {
                let z: f64 = raw.parse().map_err(|_| {
                    StrokError::ParseError(format!("invalid camera zoom '{}'", raw))
                })?;
                if z <= 0.0 || !z.is_finite() {
                    return Err(StrokError::ParseError(
                        "camera zoom must be greater than 0".to_string(),
                    ));
                }
                Ok(Self::Scalar(z))
            }
            CameraProp::Pan => {
                let (dx, dy) = parse_pair(raw, ',')?;
                Ok(Self::Pair(dx, dy))
            }
        }
    }

    pub fn format_for(&self) -> String {
        match self {
            Self::Rect(x, y, w, h) => format!(
                "{},{},{},{}",
                fmt_num(*x),
                fmt_num(*y),
                fmt_num(*w),
                fmt_num(*h)
            ),
            Self::Scalar(v) => fmt_num(*v),
            Self::Pair(x, y) => format!("{},{}", fmt_num(*x), fmt_num(*y)),
        }
    }

    fn lerp(&self, other: &Self, u: f64) -> Self {
        match (self, other) {
            (Self::Rect(x1, y1, w1, h1), Self::Rect(x2, y2, w2, h2)) => Self::Rect(
                x1 + (x2 - x1) * u,
                y1 + (y2 - y1) * u,
                w1 + (w2 - w1) * u,
                h1 + (h2 - h1) * u,
            ),
            (Self::Scalar(a), Self::Scalar(b)) => Self::Scalar(a + (b - a) * u),
            (Self::Pair(ax, ay), Self::Pair(bx, by)) => {
                Self::Pair(ax + (bx - ax) * u, ay + (by - ay) * u)
            }
            _ => {
                if u < 0.5 {
                    self.clone()
                } else {
                    other.clone()
                }
            }
        }
    }
}

/// Top-level multi-shot movie `sequence` block stored on a [`Scene`].
#[derive(Debug, Clone, PartialEq)]
pub struct Sequence {
    pub fps: f64,
    pub bpm: Option<f64>,
    pub audio: Option<String>,
    pub shots: Vec<Shot>,
}

/// One shot inside a [`Sequence`].
#[derive(Debug, Clone, PartialEq)]
pub struct Shot {
    pub path: String,
    pub duration: Option<TimeValue>,
    pub section: Option<String>,
    pub transition: Transition,
    pub scheme: Option<String>,
}

/// Transition entering a [`Shot`].
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Transition {
    #[default]
    Cut,
    Fade {
        duration: TimeValue,
        color: String,
    },
    Crossfade {
        duration: TimeValue,
    },
    WipeLeft {
        duration: TimeValue,
    },
    WipeRight {
        duration: TimeValue,
    },
}

impl Transition {
    pub fn parse(raw: &str) -> Result<Self> {
        if raw == "cut" {
            return Ok(Self::Cut);
        }
        let (kind, args): (&str, Vec<&str>) = if let Some(open) = raw.find('(') {
            if !raw.ends_with(')') {
                return Err(StrokError::ParseError(format!(
                    "unclosed '(' in transition '{}'",
                    raw
                )));
            }
            let k = raw[..open].trim();
            let inner = raw[open + 1..raw.len() - 1].trim();
            let a = if inner.is_empty() {
                Vec::new()
            } else {
                inner.split(',').map(str::trim).collect()
            };
            (k, a)
        } else {
            let mut parts = raw.split(':');
            let k = parts.next().unwrap_or("");
            (k, parts.collect())
        };
        let dur_str = args.first().copied().ok_or_else(|| {
            StrokError::ParseError(format!(
                "transition '{}' needs a duration (e.g. fade(0.8s), crossfade(1beat), fade:0.8s)",
                raw
            ))
        })?;
        let duration = TimeValue::parse(dur_str)?;
        if !duration.is_positive() {
            return Err(StrokError::ParseError(
                "transition duration must be greater than 0".to_string(),
            ));
        }
        match kind {
            "fade" => {
                let color = match args.get(1).copied() {
                    Some(c) => match Color::parse(c)? {
                        Color::Hex(h) => h,
                        _ => {
                            return Err(StrokError::ParseError(format!(
                                "fade transition color '{}' must be a hex color",
                                c
                            )))
                        }
                    },
                    None => "#000000".to_string(),
                };
                Ok(Self::Fade { duration, color })
            }
            "crossfade" | "dissolve" => Ok(Self::Crossfade { duration }),
            "wipe-left" => Ok(Self::WipeLeft { duration }),
            "wipe-right" => Ok(Self::WipeRight { duration }),
            _ => Err(StrokError::ParseError(format!(
                "unknown transition '{}' (expected: cut, fade(...), crossfade(...), wipe-left(...), wipe-right(...))",
                raw
            ))),
        }
    }

    /// How many seconds this transition overlaps the preceding shot at `bpm` / `beats_per_bar`.
    pub fn overlap_secs_at(&self, bpm: f64, beats_per_bar: f64) -> f64 {
        match *self {
            Self::Cut | Self::Fade { .. } => 0.0,
            Self::Crossfade { duration }
            | Self::WipeLeft { duration }
            | Self::WipeRight { duration } => duration.to_seconds(bpm, beats_per_bar),
        }
    }

    /// How many seconds this transition overlaps the preceding shot (assuming 120 BPM, 4/4).
    pub fn overlap_secs(&self) -> f64 {
        self.overlap_secs_at(120.0, 4.0)
    }
}

impl fmt::Display for Transition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cut => write!(f, "cut"),
            Self::Fade { duration, color } => {
                if color == "#000000" {
                    write!(f, "fade:{}", duration)
                } else {
                    write!(f, "fade:{}:{}", duration, color)
                }
            }
            Self::Crossfade { duration } => {
                write!(f, "crossfade:{}", duration)
            }
            Self::WipeLeft { duration } => {
                write!(f, "wipe-left:{}", duration)
            }
            Self::WipeRight { duration } => {
                write!(f, "wipe-right:{}", duration)
            }
        }
    }
}

/// Animatable properties on placed nodes / groups / frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AnimProp {
    At,
    Offset,
    Size,
    Scale,
    Rotation,
    Opacity,
    Blur,
    Fill,
    Stroke,
}

impl AnimProp {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "at" => Ok(Self::At),
            "offset" => Ok(Self::Offset),
            "size" => Ok(Self::Size),
            "scale" => Ok(Self::Scale),
            "rotation" => Ok(Self::Rotation),
            "opacity" => Ok(Self::Opacity),
            "blur" => Ok(Self::Blur),
            "fill" => Ok(Self::Fill),
            "stroke" => Ok(Self::Stroke),
            _ => Err(StrokError::ParseError(format!(
                "unknown timeline property '{}' (expected: at, offset, size, scale, rotation, opacity, blur, fill, stroke)",
                s
            ))),
        }
    }
}

impl fmt::Display for AnimProp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::At => "at",
            Self::Offset => "offset",
            Self::Size => "size",
            Self::Scale => "scale",
            Self::Rotation => "rotation",
            Self::Opacity => "opacity",
            Self::Blur => "blur",
            Self::Fill => "fill",
            Self::Stroke => "stroke",
        };
        write!(f, "{name}")
    }
}

/// Endpoint value for a [`TrackKind::NodeProp`] track.
#[derive(Debug, Clone, PartialEq)]
pub enum AnimValue {
    Scalar(f64),
    Pair(f64, f64),
    Color(String),
}

impl AnimValue {
    /// Parse an endpoint value appropriate for `prop`.
    pub fn parse_for(prop: AnimProp, raw: &str) -> Result<Self> {
        match prop {
            AnimProp::At | AnimProp::Offset => {
                let (a, b) = parse_pair(raw, ',')?;
                Ok(Self::Pair(a, b))
            }
            AnimProp::Size => {
                let d = Dimension::parse(raw)?;
                Ok(Self::Pair(d.w, d.h))
            }
            AnimProp::Scale => {
                if raw.contains(',') {
                    let (a, b) = parse_pair(raw, ',')?;
                    Ok(Self::Pair(a, b))
                } else {
                    let s: f64 = raw.parse().map_err(|_| {
                        StrokError::ParseError(format!("invalid scale value '{}'", raw))
                    })?;
                    Ok(Self::Scalar(s))
                }
            }
            AnimProp::Rotation => {
                let r = Rotation::parse(raw)?;
                Ok(Self::Scalar(r.0))
            }
            AnimProp::Opacity | AnimProp::Blur => {
                let v: f64 = raw.parse().map_err(|_| {
                    StrokError::ParseError(format!("invalid numeric value '{}' for {}", raw, prop))
                })?;
                Ok(Self::Scalar(v))
            }
            AnimProp::Fill | AnimProp::Stroke => match Color::parse(raw)? {
                Color::Hex(hex) => Ok(Self::Color(hex)),
                _ => Err(StrokError::ParseError(format!(
                    "timeline {} endpoint '{}' must be a hex color (#rrggbb or #rrggbbaa)",
                    prop, raw
                ))),
            },
        }
    }

    /// Format this value cleanly for DSL emission.
    pub fn format_for(&self, prop: AnimProp) -> String {
        match (self, prop) {
            (Self::Pair(w, h), AnimProp::Size) => format!("{}x{}", fmt_num(*w), fmt_num(*h)),
            (Self::Pair(a, b), _) => format!("{},{}", fmt_num(*a), fmt_num(*b)),
            (Self::Scalar(v), _) => fmt_num(*v),
            (Self::Color(c), _) => c.clone(),
        }
    }

    fn lerp(&self, other: &Self, u: f64) -> Self {
        match (self, other) {
            (Self::Scalar(a), Self::Scalar(b)) => Self::Scalar(a + (b - a) * u),
            (Self::Pair(ax, ay), Self::Pair(bx, by)) => {
                Self::Pair(ax + (bx - ax) * u, ay + (by - ay) * u)
            }
            (Self::Scalar(a), Self::Pair(bx, by)) => Self::Pair(a + (bx - a) * u, a + (by - a) * u),
            (Self::Pair(ax, ay), Self::Scalar(b)) => {
                Self::Pair(ax + (b - ax) * u, ay + (b - ay) * u)
            }
            (Self::Color(a), Self::Color(b)) => Self::Color(lerp_hex_oklab(a, b, u)),
            _ => {
                if u < 0.5 {
                    self.clone()
                } else {
                    other.clone()
                }
            }
        }
    }
}

fn parse_pair(raw: &str, sep: char) -> Result<(f64, f64)> {
    let Some((a, b)) = raw.split_once(sep) else {
        return Err(StrokError::ParseError(format!(
            "expected pair separated by '{}', got '{}'",
            sep, raw
        )));
    };
    let x: f64 = a
        .trim()
        .parse()
        .map_err(|_| StrokError::ParseError(format!("invalid number in '{}'", raw)))?;
    let y: f64 = b
        .trim()
        .parse()
        .map_err(|_| StrokError::ParseError(format!("invalid number in '{}'", raw)))?;
    Ok((x, y))
}

/// Easing curves for timeline tracks and scalar expressions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Easing {
    #[default]
    Linear,
    In,
    Out,
    InOut,
    InQuad,
    OutQuad,
    InOutQuad,
    InCubic,
    OutCubic,
    InOutCubic,
    InSine,
    OutSine,
    InOutSine,
    OutBack,
    InOutBack,
    OutBounce,
    OutElastic,
    Spring,
}

impl Easing {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "linear" => Ok(Self::Linear),
            "in" | "ease-in" => Ok(Self::In),
            "out" | "ease-out" => Ok(Self::Out),
            "in-out" | "ease-in-out" | "ease" => Ok(Self::InOut),
            "in-quad" | "ease-in-quad" => Ok(Self::InQuad),
            "out-quad" | "ease-out-quad" => Ok(Self::OutQuad),
            "in-out-quad" | "ease-in-out-quad" => Ok(Self::InOutQuad),
            "in-cubic" | "ease-in-cubic" => Ok(Self::InCubic),
            "out-cubic" | "ease-out-cubic" => Ok(Self::OutCubic),
            "in-out-cubic" | "ease-in-out-cubic" => Ok(Self::InOutCubic),
            "in-sine" | "ease-in-sine" => Ok(Self::InSine),
            "out-sine" | "ease-out-sine" => Ok(Self::OutSine),
            "in-out-sine" | "ease-in-out-sine" => Ok(Self::InOutSine),
            "out-back" | "ease-out-back" => Ok(Self::OutBack),
            "in-out-back" | "ease-in-out-back" => Ok(Self::InOutBack),
            "out-bounce" | "ease-out-bounce" => Ok(Self::OutBounce),
            "out-elastic" | "ease-out-elastic" => Ok(Self::OutElastic),
            "spring" => Ok(Self::Spring),
            _ => Err(StrokError::ParseError(format!(
                "unknown easing '{}' (expected: linear, in, out, in-out, in-quad, out-quad, in-out-quad, in-cubic, out-cubic, in-out-cubic, in-sine, out-sine, in-out-sine, out-back, in-out-back, out-bounce, out-elastic, spring)",
                s
            ))),
        }
    }

    /// Evaluate the easing curve at normalized `u` (`0.0..=1.0`).
    pub fn eval(self, u: f64) -> f64 {
        let t = u.clamp(0.0, 1.0);
        match self {
            Self::Linear => t,
            Self::In | Self::InCubic => t * t * t,
            Self::Out | Self::OutCubic => {
                let k = 1.0 - t;
                1.0 - k * k * k
            }
            Self::InOut | Self::InOutCubic => {
                if t < 0.5 {
                    4.0 * t * t * t
                } else {
                    1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
                }
            }
            Self::InQuad => t * t,
            Self::OutQuad => 1.0 - (1.0 - t) * (1.0 - t),
            Self::InOutQuad => {
                if t < 0.5 {
                    2.0 * t * t
                } else {
                    1.0 - (-2.0 * t + 2.0).powi(2) / 2.0
                }
            }
            Self::InSine => 1.0 - (t * std::f64::consts::FRAC_PI_2).cos(),
            Self::OutSine => (t * std::f64::consts::FRAC_PI_2).sin(),
            Self::InOutSine => -((std::f64::consts::PI * t).cos() - 1.0) / 2.0,
            Self::OutBack => {
                const C1: f64 = 1.70158;
                const C3: f64 = C1 + 1.0;
                1.0 + C3 * (t - 1.0).powi(3) + C1 * (t - 1.0).powi(2)
            }
            Self::InOutBack => {
                const C1: f64 = 1.70158;
                const C2: f64 = C1 * 1.525;
                if t < 0.5 {
                    ((2.0 * t).powi(2) * ((C2 + 1.0) * 2.0 * t - C2)) / 2.0
                } else {
                    ((2.0 * t - 2.0).powi(2) * ((C2 + 1.0) * (t * 2.0 - 2.0) + C2) + 2.0) / 2.0
                }
            }
            Self::OutBounce => bounce_out(t),
            Self::OutElastic => {
                if t <= 0.0 {
                    0.0
                } else if t >= 1.0 {
                    1.0
                } else {
                    const C4: f64 = std::f64::consts::TAU / 3.0;
                    2.0_f64.powf(-10.0 * t) * ((t * 10.0 - 0.75) * C4).sin() + 1.0
                }
            }
            Self::Spring => {
                if t <= 0.0 {
                    0.0
                } else if t >= 1.0 {
                    1.0
                } else {
                    // Underdamped harmonic spring normalized to hit 1.0 cleanly at t=1.
                    let decay = (-6.0 * t).exp();
                    let raw = 1.0 - decay * (12.0 * t).cos();
                    let end_val = 1.0 - (-6.0_f64).exp() * (12.0_f64).cos();
                    raw / end_val
                }
            }
        }
    }
}

fn bounce_out(mut t: f64) -> f64 {
    const N1: f64 = 7.5625;
    const D1: f64 = 2.75;
    if t < 1.0 / D1 {
        N1 * t * t
    } else if t < 2.0 / D1 {
        t -= 1.5 / D1;
        N1 * t * t + 0.75
    } else if t < 2.5 / D1 {
        t -= 2.25 / D1;
        N1 * t * t + 0.9375
    } else {
        t -= 2.625 / D1;
        N1 * t * t + 0.984375
    }
}

impl fmt::Display for Easing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Linear => "linear",
            Self::In => "in",
            Self::Out => "out",
            Self::InOut => "in-out",
            Self::InQuad => "in-quad",
            Self::OutQuad => "out-quad",
            Self::InOutQuad => "in-out-quad",
            Self::InCubic => "in-cubic",
            Self::OutCubic => "out-cubic",
            Self::InOutCubic => "in-out-cubic",
            Self::InSine => "in-sine",
            Self::OutSine => "out-sine",
            Self::InOutSine => "in-out-sine",
            Self::OutBack => "out-back",
            Self::InOutBack => "in-out-back",
            Self::OutBounce => "out-bounce",
            Self::OutElastic => "out-elastic",
            Self::Spring => "spring",
        };
        write!(f, "{name}")
    }
}

/// Parse a time duration string in seconds (`"4s"`, `"2.5s"`, `"500ms"`, or bare `"4"`).
pub fn parse_time_secs(raw: &str) -> Result<f64> {
    let s = raw.trim();
    let (num_str, scale) = if let Some(ms) = s.strip_suffix("ms") {
        (ms, 0.001)
    } else if let Some(secs) = s.strip_suffix('s') {
        (secs, 1.0)
    } else {
        (s, 1.0)
    };
    let v: f64 = num_str.parse().map_err(|_| {
        StrokError::ParseError(format!(
            "invalid time '{}' (expected e.g. 2.5s, 500ms, or 2.5)",
            raw
        ))
    })?;
    if !v.is_finite() || v < 0.0 {
        return Err(StrokError::ParseError(format!(
            "time must be a finite non-negative number, got '{}'",
            raw
        )));
    }
    Ok(v * scale)
}

/// Format a time in seconds cleanly with `s` suffix (e.g. `2.5s`, `0s`).
pub fn format_time_secs(secs: f64) -> String {
    format!("{}s", fmt_num(secs))
}

/// Parse and evaluate an animated `.strok` source at `time`, applying both
/// procedural `$t`/`$p` expressions and any `timeline` tracks, then resolving
/// `$token` colors (including Oklab-morphed schemes).
pub fn evaluate_source_at(
    source: &str,
    file_path: Option<&Path>,
    time: TimeContext,
    scheme: Option<&str>,
) -> Result<Scene> {
    let t = time.t;
    let parsed = match file_path {
        Some(path) => crate::dsl_parse::parse_file_with_path_at(source, path, time)?,
        None => crate::dsl_parse::parse_file_at(source, time)?,
    };
    apply_timeline_and_scheme(&parsed, t, scheme)
}

/// Apply `scene.timeline` (if present) at timestamp `t` seconds and resolve
/// color tokens against `scheme` (or any active `scheme` morph track).
pub fn apply_timeline_and_scheme(scene: &Scene, t: f64, scheme: Option<&str>) -> Result<Scene> {
    let Some(timeline) = scene.timeline.as_ref() else {
        return resolve::apply_scheme(scene, scheme);
    };

    let mut out = scene.clone();

    // 1. Validate all scheme names referenced by scheme tracks and compute
    //    the effective palette (possibly Oklab-morphed between two schemes).
    let mut scheme_tracks: Vec<&Track> = Vec::new();
    let mut token_tracks: BTreeMap<&str, Vec<&Track>> = BTreeMap::new();
    let mut node_tracks: BTreeMap<(&str, AnimProp), Vec<&Track>> = BTreeMap::new();
    let mut camera_tracks: BTreeMap<CameraProp, Vec<&Track>> = BTreeMap::new();

    for track in &timeline.tracks {
        match &track.kind {
            TrackKind::Scheme { from, to } => {
                validate_scheme_ref(scene, from)?;
                validate_scheme_ref(scene, to)?;
                scheme_tracks.push(track);
            }
            TrackKind::TokenColor { token, .. } => {
                token_tracks.entry(token.as_str()).or_default().push(track);
            }
            TrackKind::NodeProp { target, prop, .. } => {
                node_tracks
                    .entry((target.as_str(), *prop))
                    .or_default()
                    .push(track);
            }
            TrackKind::Camera { prop, .. } => {
                camera_tracks.entry(*prop).or_default().push(track);
            }
        }
    }

    // Apply scheme morphing (if a scheme track exists and the user didn't force
    // a specific static scheme override).
    let active_scheme = if scheme.is_none() && !scheme_tracks.is_empty() {
        let morphed = evaluate_scheme_tracks(&scene.palette, &scheme_tracks, t);
        out.palette = morphed;
        None
    } else {
        scheme
    };

    // Apply per-token color tracks onto the active palette.
    if !token_tracks.is_empty() {
        let mut base = if let Some(sc_name) = active_scheme {
            flatten_palette_for_scheme(&out.palette, Some(sc_name))
        } else {
            out.palette.clone()
        };
        for (token, tracks) in &token_tracks {
            if let Some(hex) = evaluate_token_tracks(tracks, t) {
                set_palette_token(&mut base, token, hex);
            }
        }
        out.palette = base;
    }

    // Apply node/group/frame property tracks.
    if !node_tracks.is_empty() {
        let existing_names = collect_all_node_names(&out.nodes);
        let name_refs: Vec<&str> = existing_names.iter().map(String::as_str).collect();
        for ((target, prop), tracks) in &node_tracks {
            if !existing_names.iter().any(|n| n == target) {
                let mut msg = format!("timeline references unknown node '{}'", target);
                if let Some(s) = suggest(target, &name_refs) {
                    msg.push_str(&format!(" (did you mean '{}' ? )", s).replace(" ? ", "?"));
                }
                return Err(StrokError::ParseError(msg));
            }
            if let Some(val) = evaluate_node_tracks(tracks, t) {
                apply_node_prop(&mut out.nodes, target, *prop, &val);
            }
        }
    }

    // Apply virtual camera tracks (`view`, `zoom`, `pan`).
    if !camera_tracks.is_empty() {
        let doc_w = out.document_size.w;
        let doc_h = out.document_size.h;
        let mut cam = CameraView {
            x: 0.0,
            y: 0.0,
            w: doc_w,
            h: doc_h,
        };
        if let Some(tracks) = camera_tracks.get(&CameraProp::View) {
            if let Some(CameraValue::Rect(x, y, w, h)) = evaluate_camera_tracks(tracks, t) {
                cam = CameraView {
                    x,
                    y,
                    w: w.max(1e-3),
                    h: h.max(1e-3),
                };
            }
        }
        if let Some(tracks) = camera_tracks.get(&CameraProp::Zoom) {
            if let Some(CameraValue::Scalar(z)) = evaluate_camera_tracks(tracks, t) {
                let safe_z = z.max(1e-3);
                let cx = cam.x + cam.w * 0.5;
                let cy = cam.y + cam.h * 0.5;
                cam.w /= safe_z;
                cam.h /= safe_z;
                cam.x = cx - cam.w * 0.5;
                cam.y = cy - cam.h * 0.5;
            }
        }
        if let Some(tracks) = camera_tracks.get(&CameraProp::Pan) {
            if let Some(CameraValue::Pair(dx, dy)) = evaluate_camera_tracks(tracks, t) {
                cam.x += dx;
                cam.y += dy;
            }
        }
        out.camera = Some(cam);
    }

    let final_scheme =
        if !token_tracks.is_empty() || (scheme.is_none() && !scheme_tracks.is_empty()) {
            None
        } else {
            active_scheme
        };
    resolve::apply_scheme(&out, final_scheme)
}

fn evaluate_camera_tracks(tracks: &[&Track], t: f64) -> Option<CameraValue> {
    let mut chosen: Option<&Track> = None;
    for &track in tracks {
        if t >= track.start {
            chosen = Some(track);
        }
    }
    let track = chosen.or_else(|| tracks.first().copied())?;
    let TrackKind::Camera { from, to, .. } = &track.kind else {
        return None;
    };
    let u = track_progress(track, t);
    Some(from.lerp(to, u))
}

fn validate_scheme_ref(scene: &Scene, name: &str) -> Result<()> {
    if name == "base" || name == "default" || scene.palette.has_scheme(name) {
        Ok(())
    } else {
        let defined = if scene.palette.schemes.is_empty() {
            "(none)".to_string()
        } else {
            scene
                .palette
                .schemes
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        Err(StrokError::ParseError(format!(
            "timeline references unknown scheme '{}' — defined schemes: {} (use 'base' or 'default' for the base palette)",
            name, defined
        )))
    }
}

fn scheme_opt<'a>(palette: &Palette, name: &'a str) -> Option<&'a str> {
    if palette.has_scheme(name) {
        Some(name)
    } else {
        // "base" / "default"
        None
    }
}

fn track_progress(track: &Track, t: f64) -> f64 {
    let span = track.end - track.start;
    if span <= 0.0 {
        if t >= track.start {
            1.0
        } else {
            0.0
        }
    } else {
        track
            .easing
            .eval(((t - track.start) / span).clamp(0.0, 1.0))
    }
}

/// Pick the active (or held) track at time `t` from a slice of tracks on the
/// same channel, sorted by `(start, end)`.
fn select_track<'a>(tracks: &[&'a Track], t: f64) -> Option<(&'a Track, f64)> {
    let mut ordered: Vec<&Track> = tracks.to_vec();
    ordered.sort_by(|a, b| {
        a.start
            .partial_cmp(&b.start)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                a.end
                    .partial_cmp(&b.end)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
    let first = *ordered.first()?;
    if t < first.start {
        return Some((first, 0.0));
    }
    let mut best = first;
    for tr in &ordered {
        if t >= tr.start {
            best = tr;
        }
    }
    Some((best, track_progress(best, t)))
}

fn evaluate_scheme_tracks(palette: &Palette, tracks: &[&Track], t: f64) -> Palette {
    let Some((track, u)) = select_track(tracks, t) else {
        return palette.clone();
    };
    let TrackKind::Scheme { from, to } = &track.kind else {
        return palette.clone();
    };
    let from_sc = scheme_opt(palette, from);
    let to_sc = scheme_opt(palette, to);

    // Collect every unique token name across base palette and both schemes.
    let mut all_names: Vec<String> = Vec::new();
    let mut push_unique = |name: &str| {
        if !all_names.iter().any(|n| n == name) {
            all_names.push(name.to_string());
        }
    };
    for (name, _) in &palette.tokens {
        push_unique(name);
    }
    for sc in &palette.schemes {
        for (name, _) in &sc.tokens {
            push_unique(name);
        }
    }

    let mut morphed_tokens = Vec::with_capacity(all_names.len());
    for name in &all_names {
        let a = palette.resolve(name, from_sc);
        let b = palette.resolve(name, to_sc);
        let val = match (a, b) {
            (Some(ca), Some(cb)) if ca.starts_with('#') && cb.starts_with('#') => {
                lerp_hex_oklab(ca, cb, u)
            }
            (Some(ca), Some(cb)) => {
                if u < 0.5 {
                    ca.to_string()
                } else {
                    cb.to_string()
                }
            }
            (Some(ca), None) => ca.to_string(),
            (None, Some(cb)) => cb.to_string(),
            (None, None) => continue,
        };
        morphed_tokens.push((name.clone(), val));
    }

    Palette {
        tokens: morphed_tokens,
        schemes: palette.schemes.clone(),
    }
}

fn flatten_palette_for_scheme(palette: &Palette, scheme: Option<&str>) -> Palette {
    let mut out = Palette {
        tokens: Vec::new(),
        schemes: palette.schemes.clone(),
    };
    for (name, _) in &palette.tokens {
        if let Some(val) = palette.resolve(name, scheme) {
            out.tokens.push((name.clone(), val.to_string()));
        }
    }
    if let Some(sc_name) = scheme {
        if let Some(sc) = palette.schemes.iter().find(|s| s.name == sc_name) {
            for (name, val) in &sc.tokens {
                if !out.tokens.iter().any(|(n, _)| n == name) {
                    out.tokens.push((name.clone(), val.clone()));
                }
            }
        }
    }
    out
}

fn set_palette_token(palette: &mut Palette, name: &str, value: String) {
    if let Some((_, existing)) = palette.tokens.iter_mut().find(|(n, _)| n == name) {
        *existing = value;
    } else {
        palette.tokens.push((name.to_string(), value));
    }
}

fn evaluate_token_tracks(tracks: &[&Track], t: f64) -> Option<String> {
    let (track, u) = select_track(tracks, t)?;
    let TrackKind::TokenColor { from, to, .. } = &track.kind else {
        return None;
    };
    Some(lerp_hex_oklab(from, to, u))
}

fn evaluate_node_tracks(tracks: &[&Track], t: f64) -> Option<AnimValue> {
    let (track, u) = select_track(tracks, t)?;
    let TrackKind::NodeProp { from, to, .. } = &track.kind else {
        return None;
    };
    Some(from.lerp(to, u))
}

fn collect_all_node_names(nodes: &[SceneNode]) -> Vec<String> {
    let mut out = Vec::new();
    for node in nodes {
        match node {
            SceneNode::Place(p) => out.push(p.name.clone()),
            SceneNode::Group(g) => {
                out.push(g.name.clone());
                out.extend(collect_all_node_names(&g.children));
            }
            SceneNode::Boolean(b) => {
                out.push(b.name.clone());
                out.extend(collect_all_node_names(&b.children));
            }
            SceneNode::Frame(fr) => {
                out.push(fr.name.clone());
                out.extend(collect_all_node_names(&fr.children));
            }
            SceneNode::Link(l) => out.push(l.name.clone()),
            SceneNode::Instance(i) => out.push(i.name.clone()),
        }
    }
    out
}

fn apply_node_prop(nodes: &mut [SceneNode], target: &str, prop: AnimProp, val: &AnimValue) {
    for node in nodes {
        match node {
            SceneNode::Place(p) if p.name == target => match (prop, val) {
                (AnimProp::At, AnimValue::Pair(x, y)) => {
                    p.position = PlacePosition::At(*x, *y);
                }
                (AnimProp::Offset, AnimValue::Pair(dx, dy)) => {
                    let (ox, oy) = p.offset.unwrap_or((0.0, 0.0));
                    p.offset = Some((ox + *dx, oy + *dy));
                }
                (AnimProp::Size, AnimValue::Pair(w, h)) => {
                    p.size = Some(Dimension {
                        w: w.max(0.01),
                        h: h.max(0.01),
                    });
                }
                (AnimProp::Scale, AnimValue::Scalar(s)) => {
                    scale_place_centered(p, *s, *s);
                }
                (AnimProp::Scale, AnimValue::Pair(sx, sy)) => {
                    scale_place_centered(p, *sx, *sy);
                }
                (AnimProp::Rotation, AnimValue::Scalar(deg)) => {
                    p.rotation = Some(Rotation(*deg));
                }
                (AnimProp::Opacity, AnimValue::Scalar(a)) => {
                    set_override(
                        &mut p.overrides,
                        |op| matches!(op, Operation::Opacity(_)),
                        Operation::Opacity(NormalizedAmount(a.clamp(0.0, 1.0))),
                    );
                }
                (AnimProp::Blur, AnimValue::Scalar(r)) => {
                    set_override(
                        &mut p.overrides,
                        |op| matches!(op, Operation::Blur(_)),
                        Operation::Blur(r.max(0.0)),
                    );
                }
                (AnimProp::Fill, AnimValue::Color(hex)) => {
                    set_override(
                        &mut p.overrides,
                        |op| matches!(op, Operation::Fill(_)),
                        Operation::Fill(Color::Hex(hex.clone())),
                    );
                }
                (AnimProp::Stroke, AnimValue::Color(hex)) => {
                    set_override(
                        &mut p.overrides,
                        |op| matches!(op, Operation::Stroke(_)),
                        Operation::Stroke(Color::Hex(hex.clone())),
                    );
                }
                _ => {}
            },
            SceneNode::Group(g) => {
                if g.name == target {
                    match (prop, val) {
                        (AnimProp::At, AnimValue::Pair(x, y)) => {
                            g.position = Some((*x, *y));
                        }
                        (AnimProp::Offset, AnimValue::Pair(dx, dy)) => {
                            let (ox, oy) = g.position.unwrap_or((0.0, 0.0));
                            g.position = Some((ox + *dx, oy + *dy));
                        }
                        (AnimProp::Rotation, AnimValue::Scalar(deg)) => {
                            g.rotation = Some(Rotation(*deg));
                        }
                        (AnimProp::Opacity, AnimValue::Scalar(a)) => {
                            g.opacity = Some(a.clamp(0.0, 1.0));
                        }
                        _ => {}
                    }
                }
                apply_node_prop(&mut g.children, target, prop, val);
            }
            SceneNode::Frame(fr) => {
                if fr.name == target {
                    match (prop, val) {
                        (AnimProp::At, AnimValue::Pair(x, y)) => {
                            fr.position = Some((*x, *y));
                        }
                        (AnimProp::Offset, AnimValue::Pair(dx, dy)) => {
                            let (ox, oy) = fr.position.unwrap_or((0.0, 0.0));
                            fr.position = Some((ox + *dx, oy + *dy));
                        }
                        (AnimProp::Size, AnimValue::Pair(w, h)) => {
                            fr.size = Some(Dimension {
                                w: w.max(0.01),
                                h: h.max(0.01),
                            });
                        }
                        (AnimProp::Opacity, AnimValue::Scalar(a)) => {
                            fr.opacity = Some(a.clamp(0.0, 1.0));
                        }
                        (AnimProp::Fill, AnimValue::Color(hex)) => {
                            fr.fill = Some(Color::Hex(hex.clone()));
                        }
                        _ => {}
                    }
                }
                apply_node_prop(&mut fr.children, target, prop, val);
            }
            SceneNode::Boolean(b) => {
                if b.name == target {
                    match (prop, val) {
                        (AnimProp::Opacity, AnimValue::Scalar(a)) => {
                            set_override(
                                &mut b.operations,
                                |op| matches!(op, Operation::Opacity(_)),
                                Operation::Opacity(NormalizedAmount(a.clamp(0.0, 1.0))),
                            );
                        }
                        (AnimProp::Blur, AnimValue::Scalar(r)) => {
                            set_override(
                                &mut b.operations,
                                |op| matches!(op, Operation::Blur(_)),
                                Operation::Blur(r.max(0.0)),
                            );
                        }
                        (AnimProp::Fill, AnimValue::Color(hex)) => {
                            set_override(
                                &mut b.operations,
                                |op| matches!(op, Operation::Fill(_)),
                                Operation::Fill(Color::Hex(hex.clone())),
                            );
                        }
                        (AnimProp::Stroke, AnimValue::Color(hex)) => {
                            set_override(
                                &mut b.operations,
                                |op| matches!(op, Operation::Stroke(_)),
                                Operation::Stroke(Color::Hex(hex.clone())),
                            );
                        }
                        _ => {}
                    }
                }
                apply_node_prop(&mut b.children, target, prop, val);
            }
            _ => {}
        }
    }
}

fn scale_place_centered(p: &mut crate::scene::Place, sx: f64, sy: f64) {
    let Some(old) = p.size else {
        if let Some(auto) = p.auto_size {
            p.auto_size = Some(match auto {
                crate::scene::AutoSize::FitWidth(w) => {
                    crate::scene::AutoSize::FitWidth((w * sx).max(0.01))
                }
                crate::scene::AutoSize::FitHeight(h) => {
                    crate::scene::AutoSize::FitHeight((h * sy).max(0.01))
                }
                crate::scene::AutoSize::Native => crate::scene::AutoSize::Native,
            });
        }
        return;
    };
    let new_w = (old.w * sx).max(0.01);
    let new_h = (old.h * sy).max(0.01);
    p.size = Some(Dimension { w: new_w, h: new_h });
    // Keep visual center steady unless already center-aligned.
    if p.align != Some(crate::scene::BboxAnchor::Center) {
        let (ox, oy) = p.offset.unwrap_or((0.0, 0.0));
        p.offset = Some((ox - (new_w - old.w) * 0.5, oy - (new_h - old.h) * 0.5));
    }
}

fn set_override(ops: &mut Vec<Operation>, pred: impl Fn(&Operation) -> bool, value: Operation) {
    if let Some(slot) = ops.iter_mut().find(|op| pred(op)) {
        *slot = value;
    } else {
        ops.push(value);
    }
}

// ── Perceptually uniform Oklab hex color interpolation ────────────────────

/// Interpolate two `#rrggbb` or `#rrggbbaa` colors smoothly in Oklab space
/// (linear alpha), returning `#rrggbb` (or `#rrggbbaa` when either endpoint
/// carries non-opaque alpha).
pub fn lerp_hex_oklab(from: &str, to: &str, u: f64) -> String {
    let t = u.clamp(0.0, 1.0);
    let (Some((r1, g1, b1, a1, has_a1)), Some((r2, g2, b2, a2, has_a2))) =
        (parse_hex_rgba(from), parse_hex_rgba(to))
    else {
        return if t < 0.5 {
            from.to_string()
        } else {
            to.to_string()
        };
    };

    let (l1, oa1, ob1) = srgb_to_oklab(r1, g1, b1);
    let (l2, oa2, ob2) = srgb_to_oklab(r2, g2, b2);

    let l = l1 + (l2 - l1) * t;
    let oa = oa1 + (oa2 - oa1) * t;
    let ob = ob1 + (ob2 - ob1) * t;
    let a = a1 + (a2 - a1) * t;

    let (r, g, b) = oklab_to_srgb(l, oa, ob);
    let to_u8 = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    if has_a1 || has_a2 {
        format!(
            "#{:02x}{:02x}{:02x}{:02x}",
            to_u8(r),
            to_u8(g),
            to_u8(b),
            to_u8(a)
        )
    } else {
        format!("#{:02x}{:02x}{:02x}", to_u8(r), to_u8(g), to_u8(b))
    }
}

fn parse_hex_rgba(s: &str) -> Option<(f64, f64, f64, f64, bool)> {
    let hex = s.strip_prefix('#')?;
    let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    match hex.len() {
        6 => Some((
            byte(0)? as f64 / 255.0,
            byte(2)? as f64 / 255.0,
            byte(4)? as f64 / 255.0,
            1.0,
            false,
        )),
        8 => Some((
            byte(0)? as f64 / 255.0,
            byte(2)? as f64 / 255.0,
            byte(4)? as f64 / 255.0,
            byte(6)? as f64 / 255.0,
            true,
        )),
        _ => None,
    }
}

fn srgb_to_linear(c: f64) -> f64 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(c: f64) -> f64 {
    let c = c.clamp(0.0, 1.0);
    if c <= 0.0031308 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

fn srgb_to_oklab(r: f64, g: f64, b: f64) -> (f64, f64, f64) {
    let lr = srgb_to_linear(r);
    let lg = srgb_to_linear(g);
    let lb = srgb_to_linear(b);

    let l = (0.4122214708 * lr + 0.5363325363 * lg + 0.0514459929 * lb).cbrt();
    let m = (0.2119034982 * lr + 0.6806995451 * lg + 0.1073969566 * lb).cbrt();
    let s = (0.0883024619 * lr + 0.2817188376 * lg + 0.6299787005 * lb).cbrt();

    (
        0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s,
        1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s,
        0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s,
    )
}

fn oklab_to_srgb(l: f64, a: f64, b: f64) -> (f64, f64, f64) {
    let l_ = l + 0.3963377774 * a + 0.2158037573 * b;
    let m_ = l - 0.1055613458 * a - 0.0638541728 * b;
    let s_ = l - 0.0894841775 * a - 1.2914855480 * b;

    let l3 = l_ * l_ * l_;
    let m3 = m_ * m_ * m_;
    let s3 = s_ * s_ * s_;

    let lr = 4.0767416621 * l3 - 3.3077115913 * m3 + 0.2309699292 * s3;
    let lg = -1.2684380046 * l3 + 2.6097574011 * m3 - 0.3413193965 * s3;
    let lb = -0.0041960863 * l3 - 0.7034186147 * m3 + 1.7076147010 * s3;

    (linear_to_srgb(lr), linear_to_srgb(lg), linear_to_srgb(lb))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn easing_endpoints_hit_zero_and_one() {
        let all = [
            Easing::Linear,
            Easing::In,
            Easing::Out,
            Easing::InOut,
            Easing::InQuad,
            Easing::OutQuad,
            Easing::InOutQuad,
            Easing::InCubic,
            Easing::OutCubic,
            Easing::InOutCubic,
            Easing::InSine,
            Easing::OutSine,
            Easing::InOutSine,
            Easing::OutBack,
            Easing::InOutBack,
            Easing::OutBounce,
            Easing::OutElastic,
            Easing::Spring,
        ];
        for e in all {
            assert!(e.eval(0.0).abs() < 1e-6, "{e} at 0.0 was {}", e.eval(0.0));
            assert!(
                (e.eval(1.0) - 1.0).abs() < 1e-6,
                "{e} at 1.0 was {}",
                e.eval(1.0)
            );
            assert_eq!(Easing::parse(&e.to_string()).unwrap(), e);
        }
    }

    #[test]
    fn oklab_endpoints_and_midpoint() {
        assert_eq!(lerp_hex_oklab("#060b1c", "#eb8a64", 0.0), "#060b1c");
        assert_eq!(lerp_hex_oklab("#060b1c", "#eb8a64", 1.0), "#eb8a64");
        let mid = lerp_hex_oklab("#060b1c", "#eb8a64", 0.5);
        assert_eq!(mid.len(), 7);
        assert_ne!(mid, "#060b1c");
        assert_ne!(mid, "#eb8a64");

        // Alpha channel preserved when present.
        assert_eq!(lerp_hex_oklab("#ff000000", "#ff0000ff", 0.5), "#ff000080");
    }

    #[test]
    fn parse_time_secs_supports_units() {
        assert_eq!(parse_time_secs("4s").unwrap(), 4.0);
        assert_eq!(parse_time_secs("2.5s").unwrap(), 2.5);
        assert_eq!(parse_time_secs("500ms").unwrap(), 0.5);
        assert_eq!(parse_time_secs("1.25").unwrap(), 1.25);
        assert!(parse_time_secs("-1s").is_err());
        assert!(parse_time_secs("nope").is_err());
    }

    #[test]
    fn timeline_parses_and_roundtrips_cleanly() {
        let input = r#"documentsize 200x100

palette
  sky #060b1c
  glow #ffcc66

scheme dawn
  sky #eb8a64
  glow #fff2cc

shape box template=rectangle
  fill $sky

place card shape=box at=20,20 size=40x40

timeline duration=6s fps=30
  0s..6s scheme base -> dawn ease=in-out-sine
  0s..3s token glow #ffcc66 -> #ffffff ease=out
  0s..2s card at 20,20 -> 100,40 ease=in-out
  2s..4s card rotation 0deg -> 45deg ease=out-back
  0s..6s card opacity 0.2 -> 1
"#;
        let scene = crate::dsl_parse::parse_file(input).unwrap();
        let tl = scene.timeline.as_ref().expect("timeline parsed");
        assert_eq!(tl.duration, 6.0);
        assert_eq!(tl.fps, 30.0);
        assert_eq!(tl.tracks.len(), 5);

        let emitted = crate::dsl_emit::emit_scene(&scene);
        let reparsed = crate::dsl_parse::parse_file(&emitted).unwrap();
        assert_eq!(scene, reparsed);
    }

    #[test]
    fn procedural_time_exprs_and_prescan_timeline_work() {
        let input = r#"documentsize 200x100

shape dot template=ellipse
  fill #ffffff

place orb shape=dot at=lerp(10,110,$p),50 size=max(10,10+$t*5)x20
  opacity 0.25+0.75*wave($p)
  blur $p*4

timeline duration=4s fps=25
"#;
        // Timeline is at the bottom, yet $p and $duration must resolve above it.
        let s_mid =
            evaluate_source_at(input, None, TimeContext::at_seconds(2.0, 0.0, 30.0), None).unwrap();
        let SceneNode::Place(p) = &s_mid.nodes[0] else {
            panic!("expected Place");
        };
        assert_eq!(p.position, PlacePosition::At(60.0, 50.0));
        assert_eq!(p.size, Some(Dimension { w: 20.0, h: 20.0 }));
        let has_opacity = p
            .overrides
            .iter()
            .any(|op| matches!(op, Operation::Opacity(a) if (a.0 - 1.0).abs() < 1e-6));
        assert!(has_opacity, "expected wave(0.5) == 1.0 opacity override");
        let has_blur = p
            .overrides
            .iter()
            .any(|op| matches!(op, Operation::Blur(r) if (*r - 2.0).abs() < 1e-6));
        assert!(has_blur, "expected blur == 2.0 override");
    }

    #[test]
    fn scheme_morph_interpolates_gradient_tokens_in_oklab() {
        let input = r#"documentsize 200x100

palette
  sky-top #000000
  sky-bot #0000ff

scheme dawn
  sky-top #ffffff
  sky-bot #ff8800

shape bg template=rectangle
  fill linear(top, bottom, $sky-top, $sky-bot)

place backdrop shape=bg at=0,0 size=200x100

timeline duration=4s fps=30
  0s..4s scheme base -> dawn
"#;
        let s0 =
            evaluate_source_at(input, None, TimeContext::at_seconds(0.0, 4.0, 30.0), None).unwrap();
        let s_mid =
            evaluate_source_at(input, None, TimeContext::at_seconds(2.0, 4.0, 30.0), None).unwrap();
        let s1 =
            evaluate_source_at(input, None, TimeContext::at_seconds(4.0, 4.0, 30.0), None).unwrap();

        let svg0 = crate::resolve::resolve_scene(&s0);
        let svg_mid = crate::resolve::resolve_scene(&s_mid);
        let svg1 = crate::resolve::resolve_scene(&s1);

        assert!(svg0.contains("#000000") && svg0.contains("#0000ff"));
        assert!(svg1.contains("#ffffff") && svg1.contains("#ff8800"));
        assert!(!svg_mid.contains("#000000") && !svg_mid.contains("#ffffff"));
        assert!(!svg_mid.contains("$sky-top"));
    }

    #[test]
    fn camera_and_sequence_parse_evaluate_and_roundtrip() {
        let cam_src = r#"documentsize 640x360

shape box template=rectangle
  fill #38bdf8

place b shape=box at=100,80 size=120x80

timeline duration=4s fps=30
  0s..2s camera zoom 1 -> 2 ease=linear
  2s..4s camera pan 0,0 -> 40,-20 ease=linear
"#;
        let s0 = evaluate_source_at(cam_src, None, TimeContext::at_seconds(0.0, 4.0, 30.0), None)
            .unwrap();
        let s2 = evaluate_source_at(cam_src, None, TimeContext::at_seconds(2.0, 4.0, 30.0), None)
            .unwrap();
        let s4 = evaluate_source_at(cam_src, None, TimeContext::at_seconds(4.0, 4.0, 30.0), None)
            .unwrap();

        assert!(s0.camera.is_some());
        let c2 = s2.camera.unwrap();
        assert!((c2.w - 320.0).abs() < 1e-3 && (c2.h - 180.0).abs() < 1e-3);
        assert!((c2.x - 160.0).abs() < 1e-3 && (c2.y - 90.0).abs() < 1e-3);

        let c4 = s4.camera.unwrap();
        assert!((c4.x - 200.0).abs() < 1e-3 && (c4.y - 70.0).abs() < 1e-3);

        let svg2 = crate::resolve::resolve_scene(&s2);
        assert!(svg2.contains(r#"viewBox="160 90 320 180""#));

        let seq_src = r#"documentsize 1280x720

sequence fps=24 audio="./score.wav"
  shot "./a.strok" duration=3s transition=fade(0.6s,#020617)
  shot "./b.strok" duration=4s scheme=dawn transition=crossfade(0.8s)
"#;
        let parsed = crate::dsl_parse::parse_file(seq_src).unwrap();
        let seq = parsed.sequence.as_ref().expect("sequence parsed");
        assert!((seq.fps - 24.0).abs() < 1e-6);
        assert_eq!(seq.audio.as_deref(), Some("./score.wav"));
        assert_eq!(seq.shots.len(), 2);
        assert_eq!(seq.shots[1].scheme.as_deref(), Some("dawn"));

        let emitted = crate::dsl_emit::emit_scene(&parsed);
        let reparsed = crate::dsl_parse::parse_file(&emitted).unwrap();
        let rseq = reparsed.sequence.as_ref().expect("sequence roundtripped");
        assert_eq!(rseq.shots.len(), 2);
        assert_eq!(rseq.audio.as_deref(), Some("./score.wav"));
    }

    #[test]
    fn letter_spacing_dim_parens_and_atan2_work() {
        let src = r#"documentsize 400x200

shape label template=text
  content "NORTHERN SIGNAL"
  font-size 24
  letter-spacing 4.5
  text-anchor middle
  fill #ffffff

shape orb template=ellipse
  fill #38bdf8

let pulse 0.5
let ang deg(atan2(1,1))
place t shape=label at=200,100
place b shape=orb center=100,100 size=(20+10*$pulse)x(20+10*$pulse) rotation=$ang
place c shape=orb center=250,100 size=max(10,30)xmix(10,20,0.5)
"#;
        let scene = crate::dsl_parse::parse_file(src).unwrap();
        let svg = crate::resolve::resolve_scene(&scene);
        assert!(svg.contains(r#"letter-spacing="4.5""#));
        let emitted = crate::dsl_emit::emit_scene(&scene);
        assert!(emitted.contains("letter-spacing 4.5"));
        let reparsed = crate::dsl_parse::parse_file(&emitted).unwrap();
        assert_eq!(reparsed.shapes[0].letter_spacing(), Some(4.5));
    }

    #[test]
    fn musical_time_values_audio_signals_and_section_sequence_roundtrip() {
        assert_eq!(TimeValue::parse("4bars").unwrap(), TimeValue::Bars(4.0));
        assert_eq!(TimeValue::parse("1beat").unwrap(), TimeValue::Beats(1.0));
        assert!((TimeValue::Bars(2.0).to_seconds(120.0, 4.0) - 4.0).abs() < 1e-9);
        assert!((TimeValue::Beats(1.0).to_seconds(96.0, 4.0) - 0.625).abs() < 1e-9);

        let src = r#"documentsize 200x100

shape dot template=ellipse
  fill #ffffff

place orb shape=dot center=100,50 size=(20+40*$stem_chime)x(20+20*$audio_bass)
  opacity 0.25+0.75*$beat_phase

timeline duration=2bars fps=30 bpm=120 audio="./score.lace"
  0beats..4beats orb rotation 0deg -> 90deg
"#;
        // Static parse (no audio attached) succeeds with zero fallback for stems/audio.
        let static_scene = crate::dsl_parse::parse_file(src).unwrap();
        let tl = static_scene.timeline.as_ref().unwrap();
        assert!((tl.duration - 4.0).abs() < 1e-6);
        assert_eq!(tl.bpm, Some(120.0));
        assert_eq!(tl.audio.as_deref(), Some("./score.lace"));

        // Evaluated with live AudioFrameSignals, stems & spectral bands drive geometry.
        let mut stems = BTreeMap::new();
        stems.insert("chime".to_string(), 0.75);
        let sig = Arc::new(AudioFrameSignals {
            bpm: 120.0,
            beat: 3.5,
            bar: 0.875,
            beat_phase: 0.5,
            rms: 0.6,
            peak: 0.8,
            bass: 0.5,
            mid: 0.4,
            high: 0.7,
            onset: 0.9,
            stems,
        });
        let tc = TimeContext::at_seconds(1.75, 4.0, 30.0).with_audio(Some(sig));
        let live = evaluate_source_at(src, None, tc, None).unwrap();
        let SceneNode::Place(p) = &live.nodes[0] else {
            panic!("expected Place");
        };
        assert_eq!(p.size, Some(Dimension { w: 50.0, h: 30.0 }));

        // Sequence with section= and musical transitions roundtrips losslessly.
        let seq_src = r#"documentsize 1280x720

sequence fps=30 bpm=96 audio="./score.lace"
  shot "./a.strok" section=intro transition=fade(1beat,#040712)
  shot "./b.strok" section=signal duration=4bars transition=crossfade(2beats)
"#;
        let parsed = crate::dsl_parse::parse_file(seq_src).unwrap();
        let seq = parsed.sequence.as_ref().unwrap();
        assert_eq!(seq.bpm, Some(96.0));
        assert_eq!(seq.shots[0].section.as_deref(), Some("intro"));
        assert_eq!(seq.shots[1].duration, Some(TimeValue::Bars(4.0)));
        let emitted = crate::dsl_emit::emit_scene(&parsed);
        let reparsed = crate::dsl_parse::parse_file(&emitted).unwrap();
        assert_eq!(parsed.sequence, reparsed.sequence);
    }
}
