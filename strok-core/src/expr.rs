//! Arithmetic scalar expressions (C13 + Strøk Motion).
//!
//! A recursive-descent evaluator for **space-free** scalar expressions that
//! may appear anywhere a plain number is accepted on a scene-node or shape-op
//! line: coordinates, dimensions, `rotation=`, `gap=`, `round-corners`,
//! `opacity`, `blur`, `stroke-width`, `addpoint … at=`.
//!
//! Grammar (standard precedence, left-associative):
//!
//! ```text
//! expr   := term (('+' | '-') term)*
//! term   := factor (('*' | '/' | '%') factor)*
//! factor := '-' factor | '+' factor | '(' expr ')' | number | '$' name
//!         | ident '(' expr (',' expr)* ')' | 'pi' | 'tau'
//! ```
//!
//! Built-in time variables (`$t`, `$p`, `$frame`, `$fps`, `$duration`) resolve
//! from the active [`TimeContext`] (defaulting to `t = 0` for static parses)
//! without shadowing user `let` or `repeat` variables.

use crate::animate::{Easing, TimeContext};
use crate::diagnostics::suggest;
use crate::error::{Result, StrokError};
use std::collections::HashMap;

/// The evaluation environment: `$name → f64`. Holds user `let` bindings,
/// active `repeat` loop variables, and the frame's [`TimeContext`] builtins.
#[derive(Debug, Clone, Default)]
pub struct Env {
    vars: HashMap<String, f64>,
    time: TimeContext,
}

impl Env {
    pub fn new() -> Self {
        Env {
            vars: HashMap::new(),
            time: TimeContext::default(),
        }
    }

    /// Create an environment seeded with a [`TimeContext`] for animated frame evaluation.
    pub fn with_time(time: TimeContext) -> Self {
        Env {
            vars: HashMap::new(),
            time,
        }
    }

    /// Update the active [`TimeContext`] (e.g., after discovering `timeline` duration/fps).
    pub fn set_time(&mut self, time: TimeContext) {
        self.time = time;
    }

    /// Current [`TimeContext`].
    pub fn time(&self) -> &TimeContext {
        &self.time
    }

    /// Bind (or rebind) `name` to `value`.
    pub fn set(&mut self, name: impl Into<String>, value: f64) {
        self.vars.insert(name.into(), value);
    }

    /// Look up `name`, preferring explicit user bindings and falling back to
    /// built-in time (`t`, `p`, `frame`, `fps`, `duration`) and musical/audio
    /// variables (`bpm`, `beat`, `bar`, `beat_phase`, `audio_rms`, `audio_peak`,
    /// `audio_bass`, `audio_mid`, `audio_high`, `audio_onset`, `stem_<name>`).
    pub fn get(&self, name: &str) -> Option<f64> {
        if let Some(&v) = self.vars.get(name) {
            return Some(v);
        }
        let audio = self.time.audio.as_deref();
        match name {
            "t" => Some(self.time.t),
            "p" => Some(self.time.progress()),
            "frame" => Some(self.time.frame as f64),
            "fps" => Some(self.time.fps),
            "duration" => Some(self.time.duration),
            "bpm" => Some(audio.map(|a| a.bpm).unwrap_or(120.0)),
            "beat" => Some(audio.map(|a| a.beat).unwrap_or(self.time.t * 2.0)),
            "bar" => Some(audio.map(|a| a.bar).unwrap_or(self.time.t * 0.5)),
            "beat_phase" => Some(
                audio
                    .map(|a| a.beat_phase)
                    .unwrap_or_else(|| (self.time.t * 2.0).rem_euclid(1.0)),
            ),
            "audio_rms" => Some(audio.map(|a| a.rms).unwrap_or(0.0)),
            "audio_peak" => Some(audio.map(|a| a.peak).unwrap_or(0.0)),
            "audio_bass" => Some(audio.map(|a| a.bass).unwrap_or(0.0)),
            "audio_mid" => Some(audio.map(|a| a.mid).unwrap_or(0.0)),
            "audio_high" => Some(audio.map(|a| a.high).unwrap_or(0.0)),
            "audio_onset" => Some(audio.map(|a| a.onset).unwrap_or(0.0)),
            _ => name.strip_prefix("stem_").map(|stem| {
                audio
                    .and_then(|a| a.stems.get(stem).copied())
                    .unwrap_or(0.0)
            }),
        }
    }

    /// Whether `name` is explicitly bound by a user `let` or enclosing `repeat`.
    /// Intentionally ignores built-in time variables so existing files with
    /// `repeat t 4` or `let p 10` never collide.
    pub fn contains(&self, name: &str) -> bool {
        self.vars.contains_key(name)
    }

    /// Return a cloned child environment with `name` bound to `value` (preserving `time`).
    pub fn child(&self, name: impl Into<String>, value: f64) -> Self {
        let mut c = self.clone();
        c.set(name, value);
        c
    }

    /// The known user-defined names, sorted (for stable "did you mean" output).
    pub fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.vars.keys().cloned().collect();
        v.sort();
        v
    }
}

/// Evaluate a scalar expression against `env`.
///
/// **Fast path:** a bare number (anything `f64::from_str` accepts) is returned
/// as-is, so plain numbers parse exactly as they did before expressions existed
/// (and re-emit byte-identically). Only non-numeric input runs the parser.
pub fn eval_scalar(s: &str, env: &Env) -> Result<f64> {
    let trimmed = s.trim();
    // Fast path: preserve pre-expression behavior for plain numbers exactly.
    if let Ok(n) = trimmed.parse::<f64>() {
        return Ok(n);
    }
    if trimmed.is_empty() {
        return Err(StrokError::ParseError(
            "empty scalar expression".to_string(),
        ));
    }
    let mut parser = ExprParser {
        chars: trimmed.chars().collect(),
        pos: 0,
        env,
    };
    let v = parser.expr()?;
    parser.skip_ws();
    if parser.pos != parser.chars.len() {
        return Err(StrokError::ParseError(format!(
            "unexpected trailing input in expression '{}'",
            trimmed
        )));
    }
    if !v.is_finite() {
        return Err(StrokError::ParseError(format!(
            "expression '{}' evaluated to a non-finite value",
            trimmed
        )));
    }
    Ok(v)
}

const KNOWN_FUNCS: &[&str] = &[
    "sin",
    "cos",
    "tan",
    "atan2",
    "deg",
    "rad",
    "sind",
    "cosd",
    "abs",
    "sqrt",
    "floor",
    "ceil",
    "round",
    "fract",
    "min",
    "max",
    "pow",
    "clamp",
    "lerp",
    "mix",
    "smoothstep",
    "step",
    "pingpong",
    "wave",
    "ease",
    "ease_in",
    "ease_out",
    "ease_in_out",
    "ease_in_quad",
    "ease_out_quad",
    "ease_in_out_quad",
    "ease_in_cubic",
    "ease_out_cubic",
    "ease_in_out_cubic",
    "ease_in_sine",
    "ease_out_sine",
    "ease_in_out_sine",
    "ease_out_back",
    "ease_in_out_back",
    "ease_out_bounce",
    "ease_out_elastic",
    "spring",
];

struct ExprParser<'a> {
    chars: Vec<char>,
    pos: usize,
    env: &'a Env,
}

impl ExprParser<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(c) if c.is_whitespace()) {
            self.pos += 1;
        }
    }

    fn expr(&mut self) -> Result<f64> {
        let mut acc = self.term()?;
        loop {
            self.skip_ws();
            match self.peek() {
                Some('+') => {
                    self.pos += 1;
                    acc += self.term()?;
                }
                Some('-') => {
                    self.pos += 1;
                    acc -= self.term()?;
                }
                _ => break,
            }
        }
        Ok(acc)
    }

    fn term(&mut self) -> Result<f64> {
        let mut acc = self.factor()?;
        loop {
            self.skip_ws();
            match self.peek() {
                Some('*') => {
                    self.pos += 1;
                    acc *= self.factor()?;
                }
                Some('/') => {
                    self.pos += 1;
                    let rhs = self.factor()?;
                    if rhs == 0.0 {
                        return Err(StrokError::ParseError(
                            "division by zero in expression".to_string(),
                        ));
                    }
                    acc /= rhs;
                }
                Some('%') => {
                    self.pos += 1;
                    let rhs = self.factor()?;
                    if rhs == 0.0 {
                        return Err(StrokError::ParseError(
                            "modulo by zero in expression".to_string(),
                        ));
                    }
                    acc %= rhs;
                }
                _ => break,
            }
        }
        Ok(acc)
    }

    fn factor(&mut self) -> Result<f64> {
        self.skip_ws();
        match self.peek() {
            Some('-') => {
                self.pos += 1;
                Ok(-self.factor()?)
            }
            Some('+') => {
                self.pos += 1;
                self.factor()
            }
            Some('(') => {
                self.pos += 1;
                let v = self.expr()?;
                self.skip_ws();
                if self.peek() == Some(')') {
                    self.pos += 1;
                    Ok(v)
                } else {
                    Err(StrokError::ParseError(
                        "unbalanced parenthesis in expression".to_string(),
                    ))
                }
            }
            Some('$') => self.name_ref(),
            Some(c) if c.is_ascii_digit() || c == '.' => self.number(),
            Some(c) if c.is_ascii_alphabetic() => self.ident_or_call(),
            Some(c) => Err(StrokError::ParseError(format!(
                "unexpected character '{}' in expression",
                c
            ))),
            None => Err(StrokError::ParseError(
                "unexpected end of expression".to_string(),
            )),
        }
    }

    fn number(&mut self) -> Result<f64> {
        let start = self.pos;
        while matches!(self.peek(), Some(c) if c.is_ascii_digit() || c == '.') {
            self.pos += 1;
        }
        let s: String = self.chars[start..self.pos].iter().collect();
        s.parse::<f64>()
            .map_err(|_| StrokError::ParseError(format!("invalid number '{}' in expression", s)))
    }

    fn ident_or_call(&mut self) -> Result<f64> {
        let start = self.pos;
        while matches!(self.peek(), Some(c) if c.is_ascii_alphanumeric() || c == '_') {
            self.pos += 1;
        }
        let ident: String = self.chars[start..self.pos].iter().collect();
        self.skip_ws();
        if self.peek() == Some('(') {
            self.pos += 1; // consume '('
            let mut args = Vec::new();
            self.skip_ws();
            if self.peek() != Some(')') {
                loop {
                    args.push(self.expr()?);
                    self.skip_ws();
                    match self.peek() {
                        Some(',') => {
                            self.pos += 1;
                        }
                        Some(')') => break,
                        _ => {
                            return Err(StrokError::ParseError(format!(
                                "expected ',' or ')' in call to '{}()'",
                                ident
                            )));
                        }
                    }
                }
            }
            if self.peek() != Some(')') {
                return Err(StrokError::ParseError(format!(
                    "unclosed call to '{}()'",
                    ident
                )));
            }
            self.pos += 1; // consume ')'
            return eval_func(&ident, &args);
        }

        match ident.as_str() {
            "pi" | "PI" => Ok(std::f64::consts::PI),
            "tau" | "TAU" => Ok(std::f64::consts::TAU),
            _ => {
                // Preserve clean error if someone writes a bare variable without `$`.
                if self.env.get(&ident).is_some() {
                    Err(StrokError::ParseError(format!(
                        "unexpected identifier '{}' in expression (prefix variables with '${}')",
                        ident, ident
                    )))
                } else {
                    Err(StrokError::ParseError(format!(
                        "unexpected character '{}' in expression",
                        ident.chars().next().unwrap_or('?')
                    )))
                }
            }
        }
    }

    fn name_ref(&mut self) -> Result<f64> {
        // Consume '$'
        self.pos += 1;
        let start = self.pos;

        // Scan maximal kebab-case identifier, stopping before '-' unless
        // immediately followed by an ASCII letter (so `$t-1.1`, `$moon_y-7`,
        // `$a-$b`, and `$x-(1+2)` always parse '-' as subtraction).
        let mut scan = start;
        let mut boundaries: Vec<usize> = Vec::new();
        while scan < self.chars.len() {
            let c = self.chars[scan];
            if c.is_ascii_alphanumeric() || c == '_' {
                scan += 1;
            } else if c == '-' {
                boundaries.push(scan);
                let next_is_letter = self
                    .chars
                    .get(scan + 1)
                    .is_some_and(|nc| nc.is_ascii_alphabetic());
                if next_is_letter {
                    scan += 1;
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        boundaries.push(scan);

        // Prefer the longest hyphen-delimited prefix that resolves in `env`, so
        // both kebab-case vars (`$card-width-5` -> `card-width - 5`) and compact
        // subtractions (`$t-sin($p)` -> `t - sin(p)`) work without parens.
        for &end in boundaries.iter().rev() {
            if end == start {
                continue;
            }
            let cand: String = self.chars[start..end].iter().collect();
            if let Some(v) = self.env.get(&cand) {
                self.pos = end;
                return Ok(v);
            }
        }

        self.pos = scan;
        let name: String = self.chars[start..self.pos].iter().collect();
        if name.is_empty() {
            return Err(StrokError::ParseError(
                "expected a name after '$' in expression".to_string(),
            ));
        }
        let known = self.env.names();
        let known_refs: Vec<&str> = known.iter().map(|s| s.as_str()).collect();
        let mut msg = format!("unknown name '${}' in expression", name);
        if let Some(s) = suggest(&name, &known_refs) {
            msg.push_str(&format!(" (did you mean `${}`?)", s));
        } else if known_refs.is_empty() {
            msg.push_str(" (no names are in scope)");
        } else {
            msg.push_str(&format!(" (known: {})", known.join(", ")));
        }
        Err(StrokError::ParseError(msg))
    }
}

fn eval_func(name: &str, args: &[f64]) -> Result<f64> {
    let arity = |expected: usize| -> Result<()> {
        if args.len() != expected {
            Err(StrokError::ParseError(format!(
                "{}() expects {} argument(s), got {}",
                name,
                expected,
                args.len()
            )))
        } else {
            Ok(())
        }
    };

    match name {
        "sin" => {
            arity(1)?;
            Ok(args[0].sin())
        }
        "cos" => {
            arity(1)?;
            Ok(args[0].cos())
        }
        "tan" => {
            arity(1)?;
            Ok(args[0].tan())
        }
        "atan2" => {
            arity(2)?;
            Ok(args[0].atan2(args[1]))
        }
        "deg" => {
            arity(1)?;
            Ok(args[0].to_degrees())
        }
        "rad" => {
            arity(1)?;
            Ok(args[0].to_radians())
        }
        "sind" => {
            arity(1)?;
            Ok(args[0].to_radians().sin())
        }
        "cosd" => {
            arity(1)?;
            Ok(args[0].to_radians().cos())
        }
        "abs" => {
            arity(1)?;
            Ok(args[0].abs())
        }
        "sqrt" => {
            arity(1)?;
            if args[0] < 0.0 {
                return Err(StrokError::ParseError(
                    "sqrt() of negative number".to_string(),
                ));
            }
            Ok(args[0].sqrt())
        }
        "floor" => {
            arity(1)?;
            Ok(args[0].floor())
        }
        "ceil" => {
            arity(1)?;
            Ok(args[0].ceil())
        }
        "round" => {
            arity(1)?;
            Ok(args[0].round())
        }
        "fract" => {
            arity(1)?;
            Ok(args[0].rem_euclid(1.0))
        }
        "min" => {
            arity(2)?;
            Ok(args[0].min(args[1]))
        }
        "max" => {
            arity(2)?;
            Ok(args[0].max(args[1]))
        }
        "pow" => {
            arity(2)?;
            Ok(args[0].powf(args[1]))
        }
        "clamp" => {
            arity(3)?;
            let (lo, hi) = if args[1] <= args[2] {
                (args[1], args[2])
            } else {
                (args[2], args[1])
            };
            Ok(args[0].clamp(lo, hi))
        }
        "lerp" | "mix" => {
            arity(3)?;
            Ok(args[0] + (args[1] - args[0]) * args[2])
        }
        "smoothstep" => {
            arity(3)?;
            let (e0, e1, x) = (args[0], args[1], args[2]);
            let t = if (e1 - e0).abs() < 1e-12 {
                if x >= e1 {
                    1.0
                } else {
                    0.0
                }
            } else {
                ((x - e0) / (e1 - e0)).clamp(0.0, 1.0)
            };
            Ok(t * t * (3.0 - 2.0 * t))
        }
        "step" => {
            arity(2)?;
            Ok(if args[1] >= args[0] { 1.0 } else { 0.0 })
        }
        "pingpong" => {
            arity(1)?;
            let f = args[0].rem_euclid(1.0);
            Ok(1.0 - (2.0 * f - 1.0).abs())
        }
        "wave" => {
            arity(1)?;
            // Smooth seamless loop: 0 at 0, 1 at 0.5, 0 at 1.0.
            Ok(0.5 - 0.5 * (args[0] * std::f64::consts::TAU).cos())
        }
        "ease" | "ease_in_out" => {
            arity(1)?;
            Ok(Easing::InOut.eval(args[0]))
        }
        "ease_in" => {
            arity(1)?;
            Ok(Easing::In.eval(args[0]))
        }
        "ease_out" => {
            arity(1)?;
            Ok(Easing::Out.eval(args[0]))
        }
        "ease_in_quad" => {
            arity(1)?;
            Ok(Easing::InQuad.eval(args[0]))
        }
        "ease_out_quad" => {
            arity(1)?;
            Ok(Easing::OutQuad.eval(args[0]))
        }
        "ease_in_out_quad" => {
            arity(1)?;
            Ok(Easing::InOutQuad.eval(args[0]))
        }
        "ease_in_cubic" => {
            arity(1)?;
            Ok(Easing::InCubic.eval(args[0]))
        }
        "ease_out_cubic" => {
            arity(1)?;
            Ok(Easing::OutCubic.eval(args[0]))
        }
        "ease_in_out_cubic" => {
            arity(1)?;
            Ok(Easing::InOutCubic.eval(args[0]))
        }
        "ease_in_sine" => {
            arity(1)?;
            Ok(Easing::InSine.eval(args[0]))
        }
        "ease_out_sine" => {
            arity(1)?;
            Ok(Easing::OutSine.eval(args[0]))
        }
        "ease_in_out_sine" => {
            arity(1)?;
            Ok(Easing::InOutSine.eval(args[0]))
        }
        "ease_out_back" => {
            arity(1)?;
            Ok(Easing::OutBack.eval(args[0]))
        }
        "ease_in_out_back" => {
            arity(1)?;
            Ok(Easing::InOutBack.eval(args[0]))
        }
        "ease_out_bounce" => {
            arity(1)?;
            Ok(Easing::OutBounce.eval(args[0]))
        }
        "ease_out_elastic" => {
            arity(1)?;
            Ok(Easing::OutElastic.eval(args[0]))
        }
        "spring" => {
            arity(1)?;
            Ok(Easing::Spring.eval(args[0]))
        }
        _ => {
            let mut msg = format!("unknown function '{}()' in expression", name);
            if let Some(s) = suggest(name, KNOWN_FUNCS) {
                msg.push_str(&format!(" (did you mean `{}()`?)", s));
            }
            Err(StrokError::ParseError(msg))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(s: &str) -> f64 {
        eval_scalar(s, &Env::new()).unwrap()
    }

    #[test]
    fn plain_numbers_fast_path() {
        assert_eq!(ev("40"), 40.0);
        assert_eq!(ev("-5"), -5.0);
        assert_eq!(ev("3.5"), 3.5);
        assert_eq!(ev("0"), 0.0);
    }

    #[test]
    fn precedence_and_parens() {
        assert_eq!(ev("40+2*60"), 160.0);
        assert_eq!(ev("(40+2)*60"), 2520.0);
        assert_eq!(ev("100-10-5"), 85.0);
        assert_eq!(ev("10/2/5"), 1.0);
        assert_eq!(ev("7%3"), 1.0);
    }

    #[test]
    fn unary_minus() {
        assert_eq!(ev("-5*2"), -10.0);
        assert_eq!(ev("-(3+2)"), -5.0);
        assert_eq!(ev("10*-2"), -20.0);
    }

    #[test]
    fn let_refs() {
        let mut env = Env::new();
        env.set("col", 310.0);
        env.set("i", 2.0);
        assert_eq!(eval_scalar("$col", &env).unwrap(), 310.0);
        assert_eq!(eval_scalar("$col+$i*60", &env).unwrap(), 430.0);
        assert_eq!(eval_scalar("40+$i*60", &env).unwrap(), 160.0);
    }

    #[test]
    fn time_builtins_and_user_override() {
        let env = Env::with_time(TimeContext::at_seconds(1.5, 6.0, 30.0));
        assert_eq!(eval_scalar("$t", &env).unwrap(), 1.5);
        assert_eq!(eval_scalar("$p", &env).unwrap(), 0.25);
        assert_eq!(eval_scalar("$fps", &env).unwrap(), 30.0);
        assert_eq!(eval_scalar("$duration", &env).unwrap(), 6.0);
        assert_eq!(eval_scalar("$frame", &env).unwrap(), 45.0);
        // Built-ins do not trigger repeat-shadowing via `contains`.
        assert!(!env.contains("t"));
        assert!(!env.contains("p"));
        // Explicit user variable takes precedence over built-in.
        let child = env.child("t", 99.0);
        assert_eq!(eval_scalar("$t", &child).unwrap(), 99.0);
    }

    #[test]
    fn math_and_easing_functions() {
        assert!((ev("sin(pi/2)") - 1.0).abs() < 1e-9);
        assert!((ev("cos(tau)") - 1.0).abs() < 1e-9);
        assert_eq!(ev("lerp(10,50,0.5)"), 30.0);
        assert_eq!(ev("clamp(120,0,100)"), 100.0);
        assert_eq!(ev("min(8,3)+max(2,7)"), 10.0);
        assert!((ev("wave(0)") - 0.0).abs() < 1e-9);
        assert!((ev("wave(0.5)") - 1.0).abs() < 1e-9);
        assert!((ev("wave(1)") - 0.0).abs() < 1e-9);
        assert!((ev("pingpong(0.5)") - 1.0).abs() < 1e-9);
        assert!((ev("ease_in_out(0.5)") - 0.5).abs() < 1e-9);
        assert!((ev("smoothstep(0,1,0.5)") - 0.5).abs() < 1e-9);
        assert!((ev("spring(1)") - 1.0).abs() < 1e-9);
    }

    #[test]
    fn undefined_name_suggests() {
        let mut env = Env::new();
        env.set("col", 1.0);
        let err = eval_scalar("$cel", &env).unwrap_err().to_string();
        assert!(err.contains("unknown name '$cel'"), "{err}");
        assert!(err.contains("did you mean `$col`?"), "{err}");
    }

    #[test]
    fn division_by_zero() {
        let err = eval_scalar("5/0", &Env::new()).unwrap_err().to_string();
        assert!(err.contains("division by zero"), "{err}");
        let err = eval_scalar("5%0", &Env::new()).unwrap_err().to_string();
        assert!(err.contains("modulo by zero"), "{err}");
    }

    #[test]
    fn trailing_garbage_errors() {
        assert!(eval_scalar("40+", &Env::new()).is_err());
        assert!(eval_scalar("(40", &Env::new()).is_err());
        assert!(eval_scalar("40)", &Env::new()).is_err());
    }

    #[test]
    fn subtraction_after_var_works_with_and_without_kebab_names() {
        let mut env = Env::with_time(TimeContext::at_seconds(2.5, 5.0, 30.0));
        env.set("moon_y", 92.0);
        env.set("a", 10.0);
        env.set("b", 3.0);
        env.set("card-width", 40.0);

        assert!((eval_scalar("$t-1.1", &env).unwrap() - 1.4).abs() < 1e-9);
        assert!((eval_scalar("$moon_y-7", &env).unwrap() - 85.0).abs() < 1e-9);
        assert!((eval_scalar("$a-$b", &env).unwrap() - 7.0).abs() < 1e-9);
        assert!((eval_scalar("$card-width-5", &env).unwrap() - 35.0).abs() < 1e-9);
        assert!((eval_scalar("$t-sin(0)", &env).unwrap() - 2.5).abs() < 1e-9);
        assert!((eval_scalar("$card-width-sin(0)", &env).unwrap() - 40.0).abs() < 1e-9);
    }
}
