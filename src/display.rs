//! Screen resolution switching with xrandr, so the remote desktop can match the
//! viewer's window, and phone mode (rotation and GNOME scale). What the desktop looked like
//! is remembered and restored when the last viewer leaves, when the server stops, and after a
//! crash (it is saved to ~/.config/spark-monitor/restore.json).

use std::{path::PathBuf, process::Command, sync::Mutex};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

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

/// Phone-friendly desktop: rotation plus GNOME interface scale.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phone {
    Off,
    /// Upright 1080×1920 desktop at 2× scale (540×960 to apps).
    Portrait,
    /// Landscape at 2× scale (960×540 to apps).
    Landscape,
    /// Landscape, normal scale, 1.35× text.
    Tablet,
}

impl Phone {
    fn rotation(self) -> &'static str {
        if self == Phone::Portrait { "left" } else { "normal" }
    }
    /// (GNOME scaling-factor, text-scaling-factor)
    fn scale(self) -> (u32, f64) {
        match self {
            Phone::Portrait | Phone::Landscape => (2, 1.0),
            Phone::Tablet => (1, 1.35),
            Phone::Off => (0, 1.0),
        }
    }
}

/// What the desktop looked like before our first change. Saved to disk too, so a crash
/// or a kill -9 is undone the next time the server starts.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
struct Saved {
    output: Option<String>,
    mode: Option<String>,
    rotation: Option<String>,
    scaling: Option<u32>,
    text_scaling: Option<f64>,
}

impl Saved {
    fn is_empty(&self) -> bool {
        *self == Saved::default()
    }
}

#[derive(Default)]
pub struct Display {
    saved: Mutex<Saved>,
    phone: Mutex<Option<Phone>>,
    /// Serializes xrandr/gsettings mutations so concurrent phone/resolution requests cannot race.
    op: Mutex<()>,
}

fn saved_path() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("HOME")?).join(".config/spark-monitor/restore.json"))
}

fn persist(s: &Saved) {
    let Some(p) = saved_path() else { return };
    if s.is_empty() {
        let _ = std::fs::remove_file(&p);
    } else if let Ok(json) = serde_json::to_vec(s) {
        let _ = crate::persist::atomic_write(&p, &json, 0o644);
    }
}

fn gsettings(args: &[&str]) -> Result<String> {
    let out = Command::new("gsettings").args(args).output().context("cannot run gsettings")?;
    if !out.status.success() {
        bail!("gsettings failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

const IFACE: &str = "org.gnome.desktop.interface";

fn get_scaling() -> Result<(u32, f64)> {
    // "uint32 2" and "1.0"
    let s = gsettings(&["get", IFACE, "scaling-factor"])?;
    let f = s.rsplit(' ').next().and_then(|v| v.parse().ok()).context("bad scaling-factor")?;
    let t = gsettings(&["get", IFACE, "text-scaling-factor"])?.parse().context("bad text-scaling-factor")?;
    Ok((f, t))
}

fn set_scaling(f: u32, t: f64) -> Result<()> {
    gsettings(&["set", IFACE, "scaling-factor", &f.to_string()])?;
    gsettings(&["set", IFACE, "text-scaling-factor", &format!("{t}")])?;
    Ok(())
}

/// The rotation of the output in `xrandr --query`: "HDMI-0 connected primary 1080x1920+0+0 left (normal ...".
fn rotation_of(text: &str, output: &str) -> String {
    text.lines()
        .find(|l| l.starts_with(output) && l.contains(" connected"))
        .and_then(|l| l.split('(').next())
        .and_then(|l| l.split_whitespace().last())
        .filter(|w| ["left", "right", "inverted"].contains(w))
        .unwrap_or("normal")
        .to_string()
}

impl Display {
    fn saved(&self) -> std::sync::MutexGuard<'_, Saved> {
        self.saved.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn modes(&self) -> Result<Modes> {
        let mut m = parse(&xrandr(&["--query"])?).context("no connected display output")?;
        m.original = self.saved().mode.clone();
        Ok(m)
    }

    pub fn phone(&self) -> Phone {
        self.phone.lock().unwrap_or_else(|e| e.into_inner()).unwrap_or(Phone::Off)
    }

    /// Switch the main output to `mode` ("WxH"). Returns true if it changed.
    pub fn set(&self, mode: &str) -> Result<bool> {
        let _op = self.op.lock().unwrap_or_else(|e| e.into_inner());
        let m = self.modes()?;
        if !m.list.iter().any(|x| x == mode) {
            bail!("unsupported mode {mode}");
        }
        if m.current == mode {
            return Ok(false);
        }
        {
            let mut saved = self.saved();
            if saved.mode.is_none() {
                saved.output = Some(m.output.clone());
                saved.mode = Some(m.current.clone());
                persist(&saved);
            }
        }
        xrandr(&["--output", &m.output, "--mode", mode])?;
        Ok(true)
    }

    /// Apply a phone layout (or Off: put rotation and scale back). Returns true if anything changed.
    pub fn set_phone(&self, p: Phone) -> Result<bool> {
        let _op = self.op.lock().unwrap_or_else(|e| e.into_inner());
        if p == Phone::Off {
            let changed = self.restore_phone_locked()?;
            *self.phone.lock().unwrap_or_else(|e| e.into_inner()) = None;
            return Ok(changed);
        }
        let q = xrandr(&["--query"])?;
        let m = parse(&q).context("no connected display output")?;
        let rot = rotation_of(&q, &m.output);
        let (f, t) = get_scaling()?;
        {
            let mut saved = self.saved();
            saved.output.get_or_insert_with(|| m.output.clone());
            saved.rotation.get_or_insert_with(|| rot.clone());
            saved.scaling.get_or_insert(f);
            saved.text_scaling.get_or_insert(t);
            persist(&saved);
        }
        let (nf, nt) = p.scale();
        let mut changed = false;
        if rot != p.rotation() {
            xrandr(&["--output", &m.output, "--rotate", p.rotation()])?;
            changed = true;
        }
        if (f, t) != (nf, nt) {
            set_scaling(nf, nt)?;
            changed = true;
        }
        *self.phone.lock().unwrap_or_else(|e| e.into_inner()) = Some(p);
        Ok(changed)
    }

    fn restore_phone_locked(&self) -> Result<bool> {
        // Read first, apply xrandr/gsettings, and ONLY clear restore.json after both succeed.
        let (output, rotation, scaling, text) = {
            let s = self.saved();
            (s.output.clone(), s.rotation.clone(), s.scaling, s.text_scaling)
        };
        let mut changed = false;
        if let (Some(o), Some(r)) = (&output, &rotation) {
            xrandr(&["--output", o, "--rotate", r])?;
            changed = true;
        }
        if let (Some(f), Some(t)) = (scaling, text) {
            set_scaling(f, t)?;
            changed = true;
        }
        if changed || rotation.is_some() || scaling.is_some() {
            let mut s = self.saved();
            s.rotation = None;
            s.scaling = None;
            s.text_scaling = None;
            if s.mode.is_none() {
                s.output = None;
            }
            persist(&s);
        }
        Ok(changed)
    }

    /// Put back everything changed since the first change: resolution, rotation, scale.
    pub fn restore(&self) -> Result<bool> {
        let _op = self.op.lock().unwrap_or_else(|e| e.into_inner());
        let phone = self.restore_phone_locked()?;
        *self.phone.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let (output, mode_val) = {
            let s = self.saved();
            (s.output.clone(), s.mode.clone())
        };
        let mode = match (output, mode_val) {
            (Some(output), Some(mode)) => {
                xrandr(&["--output", &output, "--mode", &mode])?;
                let mut s = self.saved();
                s.output = None;
                s.mode = None;
                persist(&s);
                true
            }
            _ => false,
        };
        Ok(phone || mode)
    }

    /// After a crash: undo what the previous run left changed (see `Saved`).
    pub fn recover(&self) -> Result<bool> {
        let Some(p) = saved_path() else { return Ok(false) };
        let Ok(text) = std::fs::read(&p) else { return Ok(false) };
        let Ok(saved) = serde_json::from_slice::<Saved>(&text) else {
            let _ = std::fs::remove_file(&p);
            return Ok(false);
        };
        *self.saved() = saved;
        self.restore()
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
    fn reads_rotation() {
        assert_eq!(rotation_of(SAMPLE, "HDMI-0"), "normal");
        let rotated = SAMPLE.replace("1920x1080+0+0 (normal", "1080x1920+0+0 left (normal");
        assert_eq!(rotation_of(&rotated, "HDMI-0"), "left");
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
