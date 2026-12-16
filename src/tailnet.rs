//! Access from outside the home through Tailscale.
//!
//! `tailscale serve` publishes this server at https://<machine>.<tailnet>.ts.net:<port>, with a
//! real certificate, to devices on the tailnet only. It forwards each request from loopback and
//! adds the Tailscale identity of the device's user (`Tailscale-User-Login`), which tailscaled
//! sets itself and never takes from the client. Requests that came that way are only accepted
//! from the Spark owner's own Tailscale account, on top of the access token.

use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use tokio::{process::Command, sync::Mutex};

#[derive(Default)]
pub struct Tailnet {
    /// The Spark owner's Tailscale login, and when it was looked up.
    owner: Mutex<Option<(Instant, Option<String>)>>,
}

async fn tailscale_json(args: &[&str]) -> Option<serde_json::Value> {
    let run = Command::new("tailscale").args(args).kill_on_drop(true).output();
    let out = tokio::time::timeout(Duration::from_secs(4), run).await.ok()?.ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

/// Whether a request came in through a proxy such as `tailscale serve`.
pub fn proxied(headers: &HeaderMap) -> bool {
    headers.contains_key("tailscale-user-login") || headers.contains_key("x-forwarded-for")
}

impl Tailnet {
    async fn owner(&self) -> Option<String> {
        let mut cached = self.owner.lock().await;
        if let Some((at, v)) = &*cached {
            // Retry a failed lookup (tailscaled not up yet) sooner than a good one.
            let ttl = if v.is_some() { 600 } else { 20 };
            if at.elapsed() < Duration::from_secs(ttl) {
                return v.clone();
            }
        }
        let v = tailscale_json(&["status", "--json"]).await.and_then(|d| {
            let uid = d["Self"]["UserID"].as_u64()?;
            d["User"][uid.to_string()]["LoginName"].as_str().map(str::to_owned)
        });
        *cached = Some((Instant::now(), v.clone()));
        v
    }

    /// Direct and SSH-tunnelled requests pass. Proxied ones need the owner's Tailscale login:
    /// a device of another tailnet user, or a tagged device (no user), is refused.
    pub async fn allowed(&self, headers: &HeaderMap) -> bool {
        if !proxied(headers) {
            return true;
        }
        let Some(login) = headers.get("tailscale-user-login").and_then(|v| v.to_str().ok()) else {
            return false;
        };
        self.owner().await.is_some_and(|o| o.eq_ignore_ascii_case(login))
    }
}

/// The https address `tailscale serve` publishes `port` at, if it does.
pub async fn url(port: u16) -> Option<String> {
    let d = tailscale_json(&["serve", "status", "--json"]).await?;
    let ours = |p: &str| p.ends_with(&format!("127.0.0.1:{port}")) || p.ends_with(&format!("localhost:{port}"));
    for (host_port, cfg) in d["Web"].as_object()? {
        let Some(handlers) = cfg["Handlers"].as_object() else { continue };
        if handlers.values().any(|h| h["Proxy"].as_str().is_some_and(ours)) {
            return Some(match host_port.strip_suffix(":443") {
                Some(host) => format!("https://{host}"),
                None => format!("https://{host_port}"),
            });
        }
    }
    None
}
