//! Switch the monitor's input from the page, over DDC/CI (`ddcutil`), so a monitor shared
//! with a PC or a Mac can be handed over without its buttons and without pulling the cable.
//!
//! Inputs come from the monitor's own capabilities; you give them names ("Spark", "PC") in
//! ~/.config/spark-monitor/monitor.json. DDC/CI needs the cable plugged in and DDC/CI turned on
//! in the monitor's menu. With ./headless-display.sh on, the Spark's desktop stays up while the
//! monitor shows another computer.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    process::Command,
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Capabilities take a second or two to read: keep them this long.
const CACHE_FOR: Duration = Duration::from_secs(600);

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Input {
    pub code: u8,
    pub name: String,
    pub label: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
pub struct Info {
    pub model: String,
    pub bus: u32,
    pub inputs: Vec<Input>,
    /// The input the monitor says it shows, when it reports one of its own codes.
    pub current: Option<u8>,
    /// Current brightness 0..=100 (VCP 0x10), when supported by the monitor.
    pub brightness: Option<u8>,
}

#[derive(Serialize, Deserialize, Default)]
struct Saved {
    /// Input code (decimal) → your name for it.
    labels: BTreeMap<String, String>,
}

fn path() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/tmp".into());
    home.join(".config/spark-monitor/monitor.json")
}

fn load() -> Saved {
    crate::persist::load_json_or_default(&path())
}

/// Your names for the monitor's inputs: (input code, name).
pub fn labels() -> Vec<(u8, String)> {
    load().labels.into_iter().filter_map(|(k, v)| Some((k.parse().ok()?, v))).collect()
}

fn ddcutil(args: &[&str]) -> Result<String> {
    let out = Command::new("ddcutil").args(args).output().context("ddcutil is not installed (sudo apt install ddcutil)")?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("ddcutil {}: {}", args.join(" "), err.trim().lines().last().unwrap_or("failed"));
    }
    Ok(text)
}

/// The first display `ddcutil detect` finds: (I2C bus, model).
fn parse_detect(text: &str) -> Option<(u32, String)> {
    let mut bus = None;
    let mut model = String::new();
    for line in text.lines() {
        let l = line.trim();
        if let Some(v) = l.strip_prefix("I2C bus:") {
            if bus.is_some() {
                break; // the next display
            }
            bus = v.trim().strip_prefix("/dev/i2c-").and_then(|n| n.parse().ok());
        } else if let Some(v) = l.strip_prefix("Monitor:") {
            // MFG:model:serial
            model = v.trim().split(':').nth(1).unwrap_or(v.trim()).trim().to_string();
        }
    }
    bus.map(|b| (b, model))
}

/// Input source values (feature 60) from `ddcutil capabilities`.
fn parse_inputs(text: &str) -> Vec<(u8, String)> {
    let mut out = Vec::new();
    let mut in_60 = false;
    for line in text.lines() {
        let l = line.trim();
        if l.starts_with("Feature:") {
            in_60 = l.trim_start_matches("Feature:").trim().to_ascii_lowercase().starts_with("60");
            continue;
        }
        if !in_60 || l.eq_ignore_ascii_case("Values:") {
            continue;
        }
        if let Some((code, name)) = l.split_once(':')
            && let Ok(c) = u8::from_str_radix(code.trim().trim_start_matches("0x"), 16)
        {
            out.push((c, name.trim().to_string()));
        }
    }
    out
}

/// `ddcutil getvcp 60 --terse`: "VCP 60 SNC x11".
fn parse_current(text: &str) -> Option<u8> {
    let v = text.split_whitespace().last()?;
    u8::from_str_radix(v.trim_start_matches('x').trim_start_matches("0x"), 16).ok()
}

/// `ddcutil getvcp 10 --terse`: "VCP 10 C 75 100" -> percentage 0..=100.
fn parse_brightness(text: &str) -> Option<u8> {
    let f: Vec<&str> = text.split_whitespace().collect();
    if f.len() >= 5 && f[0] == "VCP" {
        let cur: f64 = f[3].parse().ok()?;
        let max: f64 = f[4].parse().ok()?;
        if max > 0.0 {
            return Some(((cur / max) * 100.0).round().clamp(0.0, 100.0) as u8);
        }
    }
    None
}

pub struct Monitor {
    cache: Mutex<Option<(Instant, Info)>>,
}

impl Default for Monitor {
    fn default() -> Self {
        Self { cache: Mutex::new(None) }
    }
}

impl Monitor {
    /// The monitor and its inputs (blocking: run off the async threads). `fresh` reads it again.
    pub fn info(&self, fresh: bool) -> Result<Info> {
        let cached = self.cache.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut info = match cached {
            Some((t, i)) if !fresh && t.elapsed() < CACHE_FOR => i,
            _ => {
                let (bus, model) = parse_detect(&ddcutil(&["detect", "--terse"])?)
                    .context("no monitor answered over DDC/CI: is the HDMI cable plugged in, and DDC/CI on in the monitor's menu?")?;
                let b = bus.to_string();
                let mut inputs: Vec<Input> = parse_inputs(&ddcutil(&["--bus", &b, "capabilities"]).unwrap_or_default())
                    .into_iter()
                    .map(|(code, name)| Input { code, name, label: None })
                    .collect();
                if inputs.is_empty() {
                    // The monitor didn't list them: the usual two HDMI inputs.
                    inputs = vec![Input { code: 0x11, name: "HDMI-1".into(), label: None }, Input { code: 0x12, name: "HDMI-2".into(), label: None }];
                }
                Info { model, bus, inputs, current: None, brightness: None }
            }
        };
        let labels = load().labels;
        for i in &mut info.inputs {
            i.label = labels.get(&i.code.to_string()).cloned();
        }
        // Some monitors report a code of their own here; only trust one of the listed inputs.
        info.current = ddcutil(&["--bus", &info.bus.to_string(), "getvcp", "60", "--terse"])
            .ok()
            .and_then(|t| parse_current(&t))
            .filter(|c| info.inputs.iter().any(|i| i.code == *c));
        // Best-effort brightness (VCP 0x10); ignored if unsupported by monitor or stand-in.
        info.brightness = ddcutil(&["--bus", &info.bus.to_string(), "getvcp", "10", "--terse"]).ok().and_then(|t| parse_brightness(&t));
        *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), info.clone()));
        Ok(info)
    }

    /// Set monitor brightness 0..=100 over DDC/CI (VCP 0x10).
    pub fn set_brightness(&self, pct: u8) -> Result<u8> {
        let pct = pct.min(100);
        let mut info = self.info(false)?;
        ddcutil(&["--bus", &info.bus.to_string(), "setvcp", "10", &pct.to_string()]).context("could not set monitor brightness")?;
        info.brightness = Some(pct);
        *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), info));
        Ok(pct)
    }

    /// Put the physical monitor into standby (false -> VCP 0xD6 = 0x04) or wake it (true -> 0x01).
    pub fn set_power(&self, on: bool) -> Result<()> {
        let info = self.info(false)?;
        let code = if on { "0x01" } else { "0x04" };
        ddcutil(&["--bus", &info.bus.to_string(), "setvcp", "D6", code])
            .with_context(|| if on { "could not wake monitor" } else { "could not put monitor in standby" })?;
        Ok(())
    }

    /// Show another input (blocking).
    pub fn switch(&self, code: u8) -> Result<Info> {
        let info = self.info(false)?;
        let input = info.inputs.iter().find(|i| i.code == code).context("the monitor has no such input")?;
        let name = input.label.clone().unwrap_or_else(|| input.name.clone());
        ddcutil(&["--bus", &info.bus.to_string(), "setvcp", "60", &format!("0x{code:02x}")])
            .with_context(|| format!("could not switch to {name}"))?;
        let mut info = info;
        info.current = Some(code);
        *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), info.clone()));
        Ok(info)
    }

    /// Name the inputs: code → label (an empty label removes it).
    pub fn set_labels(&self, labels: BTreeMap<String, String>) -> Result<()> {
        let mut saved = load();
        for (code, label) in labels {
            let code: u8 = code.parse().context("bad input code")?;
            let label: String = label.trim().chars().take(24).collect();
            if label.is_empty() {
                saved.labels.remove(&code.to_string());
            } else {
                saved.labels.insert(code.to_string(), label);
            }
        }
        crate::persist::atomic_write(&path(), &serde_json::to_vec_pretty(&saved)?, 0o644)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ddcutil() {
        let detect = "Display 1\n   I2C bus:  /dev/i2c-3\n   DRM connector: card1-HDMI-A-1\n   Monitor:  GSM:LG FHD:\n\nDisplay 2\n   I2C bus:  /dev/i2c-5\n";
        assert_eq!(parse_detect(detect), Some((3, "LG FHD".into())));
        assert_eq!(parse_detect("No displays found."), None);
        let caps = "Model: LG FHD\nVCP Features:\n   Feature: 14 (Select color preset)\n      Values:\n         05: 6500 K\n   Feature: 60 (Input Source)\n      Values:\n         11: HDMI-1\n         12: HDMI-2\n         0f: DisplayPort-1\n   Feature: 62 (Audio speaker volume)\n";
        assert_eq!(parse_inputs(caps), vec![(0x11, "HDMI-1".into()), (0x12, "HDMI-2".into()), (0x0f, "DisplayPort-1".into())]);
        assert_eq!(parse_current("VCP 60 SNC x12\n"), Some(0x12));
        assert_eq!(parse_current(""), None);
        assert_eq!(parse_brightness("VCP 10 C 75 100\n"), Some(75));
        assert_eq!(parse_brightness("VCP 10 C 50 200\n"), Some(25));
        assert_eq!(parse_brightness(""), None);
    }
}
