//! Access from outside the home through Tailscale.
//!
//! `tailscale serve` publishes this server at https://<machine>.<tailnet>.ts.net:<port>, with a
//! real certificate, to devices on the tailnet only. It forwards each request from loopback and
//! adds the Tailscale identity of the device's user (`Tailscale-User-Login`), which tailscaled
//! sets itself and never takes from the client. Requests that came that way are only accepted
//! from the Spark owner's own Tailscale account, on top of the access token.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use tokio::{process::Command, sync::Mutex};

#[derive(Default)]
pub struct Tailnet {
    /// The Spark owner's Tailscale login, and when it was looked up.
    owner: Mutex<Option<(Instant, Option<String>)>>,
}

type StatusCache = Mutex<Option<(Instant, Option<serde_json::Value>)>>;

/// Shared 15-second cache for `tailscale status --json`, avoiding redundant subprocess
/// invocations when multiple clients check relay status or peers concurrently.
async fn cached_status_json() -> Option<serde_json::Value> {
    static CACHE: OnceLock<StatusCache> = OnceLock::new();
    let lock = CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = lock.lock().await;
    if let Some((at, v)) = &*guard
        && at.elapsed() < Duration::from_secs(15)
    {
        return v.clone();
    }
    let v = tailscale_json(&["status", "--json"]).await;
    *guard = Some((Instant::now(), v.clone()));
    v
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
        let v = cached_status_json().await.and_then(|d| {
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
    // Set by the end-to-end tests (or a reverse proxy other than tailscale serve).
    if let Ok(u) = std::env::var("SPARK_MONITOR_URL")
        && !u.is_empty()
    {
        return Some(u.trim_end_matches('/').to_string());
    }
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

/// The client's tailnet address, from the header `tailscale serve` adds.
pub fn client_ip(headers: &HeaderMap) -> Option<String> {
    let v = headers.get("x-forwarded-for")?.to_str().ok()?;
    Some(v.split(',').next()?.trim().to_string())
}

/// A tailnet device: its name, and how it reaches the Spark.
#[derive(Clone, Debug, serde::Serialize, PartialEq)]
pub struct Peer {
    pub name: String,
    pub os: String,
    /// The DERP relay in use (e.g. "sin"), or None for a direct connection.
    pub relay: Option<String>,
}

/// Look a tailnet address up in `tailscale status` (cached across clients for 15s).
pub async fn peer(ip: &str) -> Option<Peer> {
    let d = cached_status_json().await?;
    d["Peer"].as_object()?.values().find_map(|p| {
        let ips = p["TailscaleIPs"].as_array()?;
        if !ips.iter().any(|a| a.as_str() == Some(ip)) {
            return None;
        }
        let direct = p["CurAddr"].as_str().is_some_and(|a| !a.is_empty());
        let relay = p["Relay"].as_str().filter(|r| !r.is_empty() && !direct).map(str::to_owned);
        Some(Peer {
            name: p["HostName"].as_str().unwrap_or("tailnet device").replace('\u{2019}', "'"),
            os: p["OS"].as_str().unwrap_or_default().to_string(),
            relay,
        })
    })
}
