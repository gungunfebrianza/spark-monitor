//! Screen resolution switching with xrandr, so the remote desktop can match the
//! viewer's window. The original mode is remembered and restored when the last
//! viewer leaves and when the server stops.

use std::{process::Command, sync::Mutex};

use anyhow::{Context, Result, bail};
use serde::Serialize;

#[derive(Serialize, Clone, Debug)]
pub struct Modes {
    pub output: String,
    pub current: String,
    pub preferred: Option<String>,
    /// Distinct "WxH" modes, largest first as xrandr lists them.
    pub list: Vec<String>,
    /// Mode to go back to, if we changed it.
    pub original: Option<String>,
}

#[derive(Default)]
pub struct Display {
    /// (output, mode) before our first change.
    original: Mutex<Option<(String, String)>>,
}

fn xrandr(args: &[&str]) -> Result<String> {
    let out = Command::new("xrandr").args(args).output().context("cannot run xrandr")?;
    if !out.status.success() {
        bail!("xrandr failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Parse `xrandr --query`: the primary connected output (else the first) and its modes.
fn parse(text: &str) -> Option<Modes> {
    let mut outputs: Vec<(bool, Modes)> = Vec::new();
    let mut cur: Option<(bool, Modes)> = None;
    for line in text.lines() {
        if !line.starts_with(' ') {
            if let Some(c) = cur.take() {
                outputs.push(c);
            }
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() >= 2 && f[1] == "connected" {
                let m = Modes { output: f[0].into(), current: String::new(), preferred: None, list: Vec::new(), original: None };
                cur = Some((f.contains(&"primary"), m));
            }
            continue;
        }
        let Some((_, m)) = cur.as_mut() else { continue };
        let mut f = line.split_whitespace();
        let Some(mode) = f.next() else { continue };
        if !mode.contains('x') || !mode.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            continue;
        }
        let mode = mode.trim_end_matches('i').to_string();
        let rest: String = f.collect();
        if rest.contains('*') {
            m.current = mode.clone();
        }
        if rest.contains('+') && m.preferred.is_none() {
            m.preferred = Some(mode.clone());
        }
        if !m.list.contains(&mode) {
            m.list.push(mode);
        }
    }
    if let Some(c) = cur.take() {
        outputs.push(c);
    }
    let i = outputs.iter().position(|o| o.0).unwrap_or(0);
    (i < outputs.len()).then(|| outputs.swap_remove(i).1)
}

fn dims(mode: &str) -> Option<(f64, f64)> {
    let (w, h) = mode.split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

/// The mode that fills a `w`x`h` (device pixels) window best without being
/// scaled down much: the largest one that fits, allowing 8% shrink.
pub fn best_fit(modes: &[String], w: f64, h: f64) -> Option<String> {
    let scored = modes.iter().filter_map(|m| {
        let (mw, mh) = dims(m)?;
        Some((m, (w / mw).min(h / mh), mw * mh))
    });
    let fits = scored.clone().filter(|(_, s, _)| *s >= 0.92).max_by(|a, b| a.2.total_cmp(&b.2));
    fits.or_else(|| scored.max_by(|a, b| a.1.total_cmp(&b.1))).map(|(m, _, _)| m.clone())
}

impl Display {
    pub fn modes(&self) -> Result<Modes> {
        let mut m = parse(&xrandr(&["--query"])?).context("no connected display output")?;
        m.original = self.original.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|o| o.1.clone());
        Ok(m)
    }

    /// Switch the main output to `mode` ("WxH"). Returns true if it changed.
    pub fn set(&self, mode: &str) -> Result<bool> {
        let m = self.modes()?;
        if !m.list.iter().any(|x| x == mode) {
            bail!("unsupported mode {mode}");
        }
        if m.current == mode {
            return Ok(false);
        }
        {
            let mut orig = self.original.lock().unwrap_or_else(|e| e.into_inner());
            if orig.is_none() {
                *orig = Some((m.output.clone(), m.current.clone()));
            }
        }
        xrandr(&["--output", &m.output, "--mode", mode])?;
        Ok(true)
    }

    /// Go back to the resolution from before our first change.
    pub fn restore(&self) -> Result<bool> {
        let Some((output, mode)) = self.original.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return Ok(false);
        };
        xrandr(&["--output", &output, "--mode", &mode])?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "Screen 0: minimum 8 x 8, current 1920 x 1080, maximum 32767 x 32767
HDMI-0 connected primary 1920x1080+0+0 (normal left inverted right x axis y axis) 480mm x 260mm
   1920x1080    100.00*+  74.97    60.00
   1680x1050     59.95
   1280x720      60.00    59.94
   1024x768      75.03    60.00
USB-C-0 disconnected (normal left inverted right x axis y axis)
";

    #[test]
    fn parses_xrandr() {
        let m = parse(SAMPLE).unwrap();
        assert_eq!(m.output, "HDMI-0");
        assert_eq!(m.current, "1920x1080");
        assert_eq!(m.preferred.as_deref(), Some("1920x1080"));
        assert_eq!(m.list, ["1920x1080", "1680x1050", "1280x720", "1024x768"]);
    }

    #[test]
    fn picks_fitting_mode() {
        let m = parse(SAMPLE).unwrap().list;
        assert_eq!(best_fit(&m, 3024.0, 1890.0).as_deref(), Some("1920x1080"));
        assert_eq!(best_fit(&m, 1280.0, 700.0).as_deref(), Some("1280x720"));
        assert_eq!(best_fit(&m, 1700.0, 1060.0).as_deref(), Some("1680x1050"));
        assert_eq!(best_fit(&m, 500.0, 400.0).as_deref(), Some("1024x768"));
    }
}
