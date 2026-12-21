//! Route one existing playback stream through a dedicated monitor. The lease
//! lives with the viewer, independently of encoder changes and retries.
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::process::Command;

async fn pactl(args: &[&str]) -> Result<String> {
    let out = tokio::time::timeout(
        Duration::from_secs(3),
        Command::new("pactl").args(args).kill_on_drop(true).output(),
    )
    .await
    .context("Audio server timed out")??;
    if !out.status.success() {
        bail!(
            "Audio routing failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_string())
}

async fn list(kind: &str) -> Result<Vec<Value>> {
    Ok(serde_json::from_str(
        &pactl(&["-f", "json", "list", kind]).await?,
    )?)
}

pub async fn sources() -> Result<Vec<Value>> {
    let mut result = Vec::new();
    for input in list("sink-inputs").await? {
        let p = &input["properties"];
        let app = p["application.name"].as_str().unwrap_or("Application");
        let title = p["media.name"].as_str().unwrap_or("");
        if title.starts_with("Loopback from ") || p["media.role"] == "filter" {
            continue;
        }
        result.push(json!({"id":input["index"],"name":format!("{app} · {title}").chars().take(100).collect::<String>()}));
    }
    Ok(result)
}

pub struct Route {
    pub stream: u32,
    pub private: bool,
    pub hub: crate::audio::AudioHub,
    original: String,
    sink: String,
    modules: Vec<String>,
}

impl Route {
    pub async fn create(stream: u32, private: bool) -> Result<Self> {
        let inputs = list("sink-inputs").await?;
        let input = inputs
            .iter()
            .find(|v| v["index"] == stream)
            .context("Application stopped playing. Refresh sources.")?;
        let sinks = list("sinks").await?;
        let original = sinks
            .iter()
            .find(|v| v["index"] == input["sink"])
            .and_then(|v| v["name"].as_str())
            .context("Missing playback output")?
            .to_string();
        if original.starts_with("spark_app_") {
            bail!("This stream is already being listened to");
        }
        let sink = format!("spark_app_{stream}");
        let mut route = Self {
            stream,
            private,
            original,
            hub: crate::audio::AudioHub::for_monitor(format!("{sink}.monitor")),
            sink,
            modules: vec![],
        };
        let module = pactl(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={}", route.sink),
            "rate=48000",
            "channels=2",
        ])
        .await?;
        route.modules.push(module);
        if !private {
            let module = pactl(&[
                "load-module",
                "module-loopback",
                &format!("source={}.monitor", route.sink),
                &format!("sink={}", route.original),
                "latency_msec=30",
            ])
            .await?;
            route.modules.push(module);
        }
        pactl(&["move-sink-input", &stream.to_string(), &route.sink]).await?;
        Ok(route)
    }

    pub async fn restore(&mut self) {
        if self.modules.is_empty() {
            return;
        }
        // Respect a manual output change while listening.
        if let (Ok(inputs), Ok(sinks)) = (list("sink-inputs").await, list("sinks").await) {
            if inputs.iter().any(|i| {
                i["index"] == self.stream
                    && sinks
                        .iter()
                        .any(|s| s["index"] == i["sink"] && s["name"] == self.sink)
            }) {
                let _ = pactl(&["move-sink-input", &self.stream.to_string(), &self.original]).await;
            }
        }
        unload(std::mem::take(&mut self.modules)).await;
    }
}
async fn unload(modules: Vec<String>) {
    for id in modules.iter().rev() {
        if let Err(e) = pactl(&["unload-module", id]).await {
            eprintln!("audio cleanup: {e}");
        }
    }
}
impl Drop for Route {
    fn drop(&mut self) {
        if !self.modules.is_empty() {
            tokio::spawn(unload(std::mem::take(&mut self.modules)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires a live PulseAudio session, pactl and ffmpeg"]
    async fn roundtrip_isolated_tone() -> Result<()> {
        let name = format!("sm_test_{}", std::process::id());
        let id = pactl(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={name}"),
        ])
        .await?;
        let result = verify_tone(&name).await;
        unload(vec![id]).await;
        result
    }

    async fn verify_tone(name: &str) -> Result<()> {
        let _tone = Command::new("ffmpeg")
            .args([
                "-loglevel",
                "error",
                "-re",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=30",
                "-f",
                "pulse",
                "-device",
                name,
                name,
            ])
            .kill_on_drop(true)
            .spawn()?;
        tokio::time::sleep(Duration::from_millis(900)).await;
        let streams = list("sink-inputs").await?;
        let input = streams
            .iter()
            .find(|v| v["properties"]["media.name"] == name)
            .context("test stream missing")?;
        let stream = input["index"].as_u64().context("no index")? as u32;
        for private in [false, true] {
            let mut route = Route::create(stream, private).await?;
            tokio::time::sleep(Duration::from_millis(400)).await;
            let result = inspect(&route).await;
            route.restore().await;
            result?;
            if !list("sink-inputs")
                .await?
                .iter()
                .any(|v| v["index"] == stream && v["sink"] == input["sink"])
            {
                bail!("output was not restored");
            }
        }
        Ok(())
    }

    async fn inspect(route: &Route) -> Result<()> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        let task = route.hub.subscribe(false, 0, tx.clone(), tx);
        let heard = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(m) = rx.recv().await {
                if let axum::extract::ws::Message::Binary(bytes) = m
                    && bytes[1..].iter().any(|b| *b != 0)
                {
                    return true;
                }
            }
            false
        })
        .await;
        task.abort();
        if !matches!(heard, Ok(true)) {
            bail!("silent app capture");
        }
        let original = Command::new("ffmpeg")
            .args([
                "-loglevel",
                "error",
                "-f",
                "pulse",
                "-i",
                &format!("{}.monitor", route.original),
                "-t",
                "0.3",
                "-f",
                "s16le",
                "pipe:1",
            ])
            .kill_on_drop(true)
            .output();
        let samples = tokio::time::timeout(Duration::from_secs(5), original).await??;
        if samples.stdout.is_empty()
            || samples
                .stdout
                .chunks_exact(2)
                .any(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs() > 32)
                == route.private
        {
            bail!("unexpected original sink level, private={}", route.private);
        }
        Ok(())
    }
}
