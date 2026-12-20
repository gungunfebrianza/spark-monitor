//! Seedreel's engine on this machine (`npx seedreel serve`: a video renderer's own HTTP server on
//! 127.0.0.1:7870): its page in the Seedreel tab, its jobs named in the process list and in
//! memory alerts, and 🔔 on its jobs when it sends no phone notices of its own.
//!
//! **The proxy.** `/seedreel/…` goes to `http://127.0.0.1:<port>/…` behind this server's own
//! sign-in: the X-Token header (or `?token=`) like every endpoint, or a cookie the page gets from
//! `GET /api/seedreel` (an iframe's own requests carry no header). The cookie is HttpOnly,
//! SameSite=Strict, scoped to `/seedreel/`, good for 12 hours and only while the device key it was
//! made with is. Only a short list of request headers goes on (never the token, cookies,
//! Authorization or Tailscale's identity headers), with `Host: 127.0.0.1:<port>`, so the engine
//! takes it for this machine, and `X-Forwarded-By: spark-monitor` for its audit log. Answers
//! stream (Server-Sent Events, downloads); request bodies may be up to 64 MB.
//!
//! **Jobs.** `/engine/jobs` is read at most every 10 s while a job runs (30 s otherwise), and only
//! while someone has the page open or phone alerts are on. A running job's pid leads its own
//! process group; a process belongs to the job when the job's pid is an ancestor or its group.
//! A snapshot of each job's processes is kept, so one the kernel has already killed can still be
//! named in the alert.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Json,
    body::Body,
    extract::{Query, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header, request::Parts},
    response::{IntoResponse, Redirect, Response},
};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    App,
    alerts::Alerts,
    auth::{self, Who},
    guard::Guard,
};

pub const DEFAULT_PORT: u16 = 7870;
const BODY_LIMIT: u64 = 64 << 20;
const POLL_RUNNING: Duration = Duration::from_secs(10);
const POLL_IDLE: Duration = Duration::from_secs(30);
const NOTIFY_TTL: Duration = Duration::from_secs(60);
/// How long the processes of a job are remembered after they end (for the OOM alert).
const GONE_KEEP: Duration = Duration::from_secs(300);
const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);
const COOKIE: &str = "sm_seedreel";
const DOWN: &str = "Seedreel's engine isn't running: npx seedreel serve";

/// The engine's port: spark-monitor's setting, then `SEEDREEL_ENGINE_PORT` (Seedreel's own), then 7870.
pub fn port(setting: u16) -> u16 {
    if setting > 0 {
        return setting;
    }
    std::env::var("SEEDREEL_ENGINE_PORT").ok().and_then(|v| v.trim().parse().ok()).filter(|p| *p > 0).unwrap_or(DEFAULT_PORT)
}

// ---------- jobs ----------

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Job {
    pub id: String,
    pub op: String,
    pub target: Option<String>,
    pub state: String,
    pub pid: Option<u32>,
}

/// One line, no control characters, not too long: the engine's words go into alerts.
fn clean(s: &str, max: usize) -> String {
    let s: String = s.chars().filter(|c| !c.is_control()).collect();
    let s = s.trim();
    if s.chars().count() > max { format!("{}…", s.chars().take(max - 1).collect::<String>()) } else { s.to_string() }
}

impl Job {
    /// "render puddle-club": what it does, to what.
    fn what(&self) -> String {
        let op = clean(&self.op, 24);
        match self.target.as_deref().map(|t| clean(t, 60)).filter(|t| !t.is_empty()) {
            Some(t) => format!("{op} {t}"),
            None => op,
        }
    }

    /// The process list's label: "🎬 Seedreel: render puddle-club".
    pub fn label(&self) -> String {
        format!("🎬 Seedreel: {}", self.what())
    }

    /// For alerts: "Seedreel render puddle-club, job e1abc".
    pub fn alert_name(&self) -> String {
        format!("Seedreel {}, job {}", self.what(), clean(&self.id, 24))
    }
}

/// A process's name, and the Seedreel job it is part of when it is: "chrome in Seedreel render
/// puddle-club, job e1abc".
pub fn in_job(name: &str, job: Option<&Job>) -> String {
    match job {
        Some(j) => format!("{name} in {}", j.alert_name()),
        None => name.to_string(),
    }
}

/// The running jobs in an `/engine/jobs` answer.
pub fn running_jobs(v: &Value) -> Vec<Job> {
    let Some(list) = v["data"]["jobs"].as_array() else { return Vec::new() };
    list.iter()
        .filter_map(|j| serde_json::from_value::<Job>(j.clone()).ok())
        .filter(|j| j.state == "running" && j.pid.is_some_and(|p| p > 1))
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Proc {
    pub ppid: u32,
    pub pgrp: u32,
    pub start: u64,
}

/// "pid (comm) state ppid pgrp …": the parent, the process group and the start time.
pub fn parse_stat(stat: &str) -> Option<Proc> {
    let r = stat.rfind(')')?;
    let f: Vec<&str> = stat.get(r + 2..)?.split_whitespace().collect();
    Some(Proc { ppid: f.get(1)?.parse().ok()?, pgrp: f.get(2)?.parse().ok()?, start: f.get(19)?.parse().ok()? })
}

fn stat(pid: u32) -> Option<Proc> {
    parse_stat(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// The job (by its pid) a process belongs to: it is the job's pid, or the job's pid is an
/// ancestor or its process group.
pub fn owner(pid: u32, leaders: &HashSet<u32>, look: impl Fn(u32) -> Option<Proc>) -> Option<u32> {
    let mut p = pid;
    for _ in 0..64 {
        if leaders.contains(&p) {
            return Some(p);
        }
        let s = look(p)?;
        if leaders.contains(&s.pgrp) {
            return Some(s.pgrp);
        }
        if s.ppid <= 1 {
            return None;
        }
        p = s.ppid;
    }
    None
}

/// Every process of the running jobs: pid → (start time, job's pid).
fn tree(leaders: &HashSet<u32>) -> HashMap<u32, (u64, u32)> {
    let table: HashMap<u32, Proc> = std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| Some((pid, stat(pid)?)))
        .collect();
    table.iter().filter_map(|(pid, p)| Some((*pid, (p.start, owner(*pid, leaders, |x| table.get(&x).copied())?)))).collect()
}

#[derive(Default)]
struct Seen {
    /// When `/engine/jobs` was last asked.
    at: Option<Instant>,
    jobs: Vec<Job>,
    tree: HashMap<u32, (u64, u32)>,
    /// Processes of a job that have ended since: pid → (when noticed, the job).
    gone: HashMap<u32, (Instant, Job)>,
    notify: Option<(Instant, bool)>,
    /// Jobs we put 🔔 on: pid → (start, job).
    auto: HashMap<u32, (u64, Job)>,
    /// Ones the person took 🔔 off again: (pid, start).
    declined: HashSet<(u32, u64)>,
}

enum Holder {
    Master(String),
    Device(String),
}

pub struct Engine {
    guard: Arc<Guard>,
    seen: Mutex<Seen>,
    /// The Seedreel tab's cookies: value → (whose, good until).
    sessions: Mutex<Vec<(String, Holder, Instant)>>,
}

impl Engine {
    pub fn new(guard: Arc<Guard>) -> Self {
        Self { guard, seen: Mutex::default(), sessions: Mutex::default() }
    }

    pub fn port(&self) -> u16 {
        port(self.guard.settings().seedreel_port)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Read the engine's jobs if it is time (the process list and the alerts loop share this).
    pub async fn refresh(&self) {
        {
            let mut s = self.lock();
            let every = if s.jobs.is_empty() { POLL_IDLE } else { POLL_RUNNING };
            if s.at.is_some_and(|t| t.elapsed() < every) {
                return;
            }
            s.at = Some(Instant::now());
        }
        let jobs = get_json(self.port(), "/engine/jobs?limit=50").await.map(|v| running_jobs(&v)).unwrap_or_default();
        let leaders: HashSet<u32> = jobs.iter().filter_map(|j| j.pid).collect();
        let tree = if leaders.is_empty() { HashMap::new() } else { tokio::task::spawn_blocking(move || tree(&leaders)).await.unwrap_or_default() };
        let mut s = self.lock();
        let now = Instant::now();
        let (old_tree, old_jobs) = (std::mem::take(&mut s.tree), std::mem::take(&mut s.jobs));
        for (pid, (_, leader)) in old_tree {
            if !tree.contains_key(&pid)
                && let Some(j) = old_jobs.iter().find(|j| j.pid == Some(leader))
            {
                s.gone.insert(pid, (now, j.clone()));
            }
        }
        s.gone.retain(|_, (t, _)| t.elapsed() < GONE_KEEP);
        if s.gone.len() > 4096 {
            s.gone.clear();
        }
        (s.jobs, s.tree) = (jobs, tree);
    }

    /// The Seedreel job a process is part of. One that has ended: the job it was part of when
    /// last seen (up to 5 minutes ago).
    pub fn job_of(&self, pid: u32) -> Option<Job> {
        let (jobs, known) = {
            let s = self.lock();
            if s.jobs.is_empty() && s.gone.is_empty() {
                return None;
            }
            let known = s.tree.get(&pid).and_then(|(_, l)| s.jobs.iter().find(|j| j.pid == Some(*l)).cloned()).or_else(|| s.gone.get(&pid).map(|g| g.1.clone()));
            (s.jobs.clone(), known)
        };
        if stat(pid).is_none() {
            return known;
        }
        let leaders: HashSet<u32> = jobs.iter().filter_map(|j| j.pid).collect();
        let l = owner(pid, &leaders, stat)?;
        jobs.into_iter().find(|j| j.pid == Some(l))
    }

    /// The process list's label for a pid, if it is part of a running job.
    pub fn label(&self, pid: u32) -> Option<String> {
        if self.lock().jobs.is_empty() {
            return None;
        }
        self.job_of(pid).map(|j| j.label())
    }

    /// Does the engine send phone notices of its own (`/engine/status`'s `notify`)? None: it
    /// doesn't answer. Asked at most once a minute.
    async fn notify(&self) -> Option<bool> {
        if let Some((at, v)) = self.lock().notify
            && at.elapsed() < NOTIFY_TTL
        {
            return Some(v);
        }
        let v = get_json(self.port(), "/engine/status").await.ok()?;
        let on = v["data"]["notify"].as_bool() == Some(true);
        self.lock().notify = Some((Instant::now(), on));
        Some(on)
    }

    /// 🔔 on running jobs while the engine sends no phone notices of its own; when it does, ours
    /// come off, so the phone isn't told twice. A 🔔 the person takes off stays off.
    pub async fn auto_watch(&self, alerts: &Alerts) {
        let (jobs, ours) = {
            let s = self.lock();
            (s.jobs.clone(), !s.auto.is_empty())
        };
        if jobs.is_empty() && !ours {
            return;
        }
        let Some(notify) = self.notify().await else { return };
        let mut s = self.lock();
        let gone: Vec<(u32, u64)> = s.auto.iter().filter(|(pid, _)| !alerts.watching(**pid)).map(|(pid, (start, _))| (*pid, *start)).collect();
        for (pid, start) in gone {
            s.auto.remove(&pid);
            if stat(pid).is_some_and(|p| p.start == start) {
                s.declined.insert((pid, start));
            }
        }
        if notify {
            for pid in s.auto.keys() {
                alerts.unwatch(*pid);
            }
            s.auto.clear();
            return;
        }
        for j in jobs {
            let Some(pid) = j.pid else { continue };
            let Some(p) = stat(pid) else { continue };
            if s.auto.contains_key(&pid) || s.declined.contains(&(pid, p.start)) || alerts.watching(pid) {
                continue;
            }
            if alerts.watch_named(pid, j.alert_name()).is_ok() {
                s.auto.insert(pid, (p.start, j));
            }
        }
        s.declined.retain(|(pid, start)| stat(*pid).is_some_and(|p| p.start == *start));
    }

    /// Ask Seedreel's engine to gracefully cancel a running job (used by memory alerts).
    pub async fn cancel_job(&self, id: &str) -> anyhow::Result<()> {
        if !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') || id.is_empty() {
            anyhow::bail!("bad job id");
        }
        let port = self.port();
        let mut req = axum::http::Request::builder()
            .method("POST")
            .uri(format!("/engine/jobs/{id}/cancel"))
            .body(Body::empty())
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        *req.headers_mut() = request_headers(&HeaderMap::new(), port);
        let (res, _keep) = send(port, req, Duration::from_secs(5)).await.map_err(|e| anyhow::anyhow!("{e:?}"))?;
        if !res.status().is_success() {
            anyhow::bail!("engine returned {}", res.status());
        }
        Ok(())
    }

    /// Running jobs snapshot for command palette / status pill.
    pub fn running(&self) -> Vec<Job> {
        self.lock().jobs.clone()
    }

    /// How a job ended ("finished", "failed", "cancelled"), once the engine has noticed.
    pub async fn outcome(&self, id: &str) -> Option<String> {
        for i in 0..2 {
            if i > 0 {
                tokio::time::sleep(Duration::from_millis(2500)).await; // the engine looks every 2 s
            }
            let v = get_json(self.port(), "/engine/jobs?limit=50").await.ok()?;
            let state = v["data"]["jobs"].as_array()?.iter().find(|j| j["id"].as_str() == Some(id))?["state"].as_str()?.to_string();
            if state != "running" {
                return Some(clean(&state, 20));
            }
        }
        None
    }

    // ---------- the Seedreel tab's cookie ----------

    fn new_session(&self, who: &Who, master: &str) -> String {
        let v = auth::random_hex(24);
        let holder = match who {
            Who::Master => Holder::Master(master.to_string()),
            Who::Device { id, .. } => Holder::Device(id.clone()),
        };
        let mut m = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        m.retain(|(_, _, until)| *until > now);
        if m.len() >= 64 {
            m.remove(0);
        }
        m.push((v.clone(), holder, now + SESSION_TTL));
        v
    }

    fn session_ok(&self, given: &str, auth: &auth::Auth) -> bool {
        let m = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let Some((_, holder, until)) = m.iter().find(|(v, _, _)| auth::ct_eq(v, given)) else { return false };
        *until > Instant::now()
            && match holder {
                Holder::Master(t) => auth::ct_eq(t, &auth.master()),
                Holder::Device(id) => auth.has_key(id),
            }
    }
}

// ---------- talking to the engine ----------

#[derive(Debug)]
enum Fail {
    /// Nothing listens on the port.
    Down,
    Other(String),
}

/// Ends the connection's task when the answer (or its body) is dropped.
struct Abort(tokio::task::JoinHandle<()>);

impl Drop for Abort {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn send(port: u16, req: axum::http::Request<Body>, wait: Duration) -> Result<(axum::http::Response<hyper::body::Incoming>, Abort), Fail> {
    let tcp = match tokio::time::timeout(Duration::from_secs(3), tokio::net::TcpStream::connect(("127.0.0.1", port))).await {
        Ok(Ok(t)) => t,
        _ => return Err(Fail::Down),
    };
    let _ = tcp.set_nodelay(true);
    let (mut tx, conn) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(tcp)).await.map_err(|e| Fail::Other(e.to_string()))?;
    let keep = Abort(tokio::spawn(async move {
        let _ = conn.await;
    }));
    match tokio::time::timeout(wait, tx.send_request(req)).await {
        Ok(Ok(res)) => Ok((res, keep)),
        Ok(Err(e)) => Err(Fail::Other(e.to_string())),
        Err(_) => Err(Fail::Other("no answer in time".into())),
    }
}

async fn get_json(port: u16, path: &str) -> Result<Value, Fail> {
    let mut req = axum::http::Request::builder().uri(path).body(Body::empty()).map_err(|e| Fail::Other(e.to_string()))?;
    *req.headers_mut() = request_headers(&HeaderMap::new(), port);
    req.headers_mut().insert(header::ACCEPT, HeaderValue::from_static("application/json"));
    let (res, keep) = send(port, req, Duration::from_secs(5)).await?;
    let body = tokio::time::timeout(Duration::from_secs(5), axum::body::to_bytes(Body::new(res.into_body()), 4 << 20)).await;
    drop(keep);
    let bytes = body.map_err(|_| Fail::Other("slow answer".into()))?.map_err(|e| Fail::Other(e.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|e| Fail::Other(e.to_string()))
}

/// Request headers the engine gets: these only, so spark-monitor's token, cookies, Authorization
/// and Tailscale's identity headers never reach it.
const PASS: &[&str] = &[
    "accept", "accept-language", "cache-control", "content-length", "content-type", "if-match", "if-modified-since",
    "if-none-match", "if-range", "last-event-id", "pragma", "range", "sec-fetch-dest", "sec-fetch-mode", "sec-fetch-site",
];

pub fn request_headers(from: &HeaderMap, port: u16) -> HeaderMap {
    let mut h = HeaderMap::new();
    for name in PASS {
        for v in from.get_all(*name) {
            h.append(HeaderName::from_static(name), v.clone());
        }
    }
    h.insert(header::HOST, HeaderValue::from_str(&format!("127.0.0.1:{port}")).expect("ascii"));
    h.insert(HeaderName::from_static("x-forwarded-by"), HeaderValue::from_static("spark-monitor"));
    h
}

/// The engine's answer headers, less hop-by-hop ones and cookies; its own redirects stay under /seedreel/.
pub fn response_headers(from: &HeaderMap) -> HeaderMap {
    const DROP: &[&str] = &["connection", "keep-alive", "proxy-authenticate", "proxy-connection", "te", "trailer", "transfer-encoding", "upgrade", "set-cookie"];
    let mut h = HeaderMap::new();
    for (k, v) in from {
        if DROP.contains(&k.as_str()) {
            continue;
        }
        if k == header::LOCATION
            && let Some(p) = v.to_str().ok().filter(|p| p.starts_with('/') && !p.starts_with("//"))
            && let Ok(moved) = HeaderValue::from_str(&format!("/seedreel{p}"))
        {
            h.append(k, moved);
            continue;
        }
        h.append(k, v.clone());
    }
    h
}

/// The query without spark-monitor's own `token` and `ticket`.
pub fn clean_query(q: Option<&str>) -> Option<String> {
    let kept: Vec<&str> = q?.split('&').filter(|p| !p.is_empty() && !matches!(p.split('=').next(), Some("token" | "ticket"))).collect();
    (!kept.is_empty()).then(|| kept.join("&"))
}

/// A cookie's value from the request.
pub fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().split_once('=').filter(|(k, _)| *k == name).map(|(_, v)| v))
}

fn wants_html(headers: &HeaderMap) -> bool {
    headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()).is_some_and(|a| a.contains("text/html"))
}

const DOWN_PAGE: &str = "<!doctype html><meta charset=utf-8><meta name=viewport content='width=device-width'>\
<body style='background:#14171c;color:#c9d1d9;font:14px/1.5 system-ui,sans-serif;padding:24px'>\
<p>Seedreel's engine isn't running.</p><p>Start it on the Spark, in the Seedreel checkout: <code>npx seedreel serve</code></p></body>";

fn down(html: bool) -> Response {
    if html {
        return (StatusCode::BAD_GATEWAY, [(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CACHE_CONTROL, "no-store")], DOWN_PAGE).into_response();
    }
    let e = json!({ "protocol": 1, "ok": false, "data": null, "warnings": [],
        "error": { "code": "engine-down", "message": "Seedreel's engine isn't running", "fix": "npx seedreel serve" } });
    (StatusCode::BAD_GATEWAY, [(header::CACHE_CONTROL, "no-store")], Json(e)).into_response()
}

/// Pass one request to the engine and stream its answer back. No sign-in check: see `proxy`.
pub async fn forward(port: u16, parts: Parts, body: Body) -> Response {
    let path = parts.uri.path().strip_prefix("/seedreel").unwrap_or(parts.uri.path());
    let path = if path.is_empty() { "/" } else { path };
    let uri = match clean_query(parts.uri.query()) {
        Some(q) => format!("{path}?{q}"),
        None => path.to_string(),
    };
    let length = parts.headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
    if length.is_some_and(|n| n > BODY_LIMIT) {
        return (StatusCode::PAYLOAD_TOO_LARGE, "at most 64 MB").into_response();
    }
    let has_body = length.is_some() || parts.headers.contains_key(header::TRANSFER_ENCODING);
    let body = if has_body {
        let mut seen = 0u64;
        Body::from_stream(body.into_data_stream().map(move |c| {
            let c = c.map_err(std::io::Error::other)?;
            seen += c.len() as u64;
            if seen > BODY_LIMIT {
                return Err(std::io::Error::other("request body over 64 MB"));
            }
            Ok(c)
        }))
    } else {
        Body::empty()
    };
    let Ok(mut req) = axum::http::Request::builder().method(parts.method.clone()).uri(uri).body(body) else {
        return (StatusCode::BAD_REQUEST, "bad path").into_response();
    };
    *req.headers_mut() = request_headers(&parts.headers, port);
    // An upload may take a while to arrive; anything else answers (or starts streaming) at once.
    let wait = Duration::from_secs(if has_body { 600 } else { 120 });
    match send(port, req, wait).await {
        Ok((res, keep)) => {
            let (p, incoming) = res.into_parts();
            let stream = Body::new(incoming).into_data_stream().map(move |c| {
                let _ = &keep;
                c
            });
            let mut out = Response::new(Body::from_stream(stream));
            *out.status_mut() = p.status;
            *out.headers_mut() = response_headers(&p.headers);
            out
        }
        Err(Fail::Down) => down(wants_html(&parts.headers)),
        Err(Fail::Other(e)) => (StatusCode::BAD_GATEWAY, format!("Seedreel's engine didn't answer: {e}")).into_response(),
    }
}

// ---------- endpoints ----------

/// `/seedreel/…`: the engine, for a signed-in caller (the token or key, or the tab's cookie).
pub async fn proxy(State(app): State<Arc<App>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let by_cookie = match cookie(&parts.headers, COOKIE) {
        Some(c) => app.seedreel.session_ok(c, &app.auth) && app.tailnet.allowed(&parts.headers).await,
        None => false,
    };
    if !by_cookie {
        let q: HashMap<String, String> = Query::try_from_uri(&parts.uri).map(|Query(q)| q).unwrap_or_default();
        if !crate::web::authorized(&app, &parts.headers, &q).await {
            return (StatusCode::UNAUTHORIZED, "Signed out: open the Seedreel tab again from spark-monitor's page.").into_response();
        }
    }
    forward(app.seedreel.port(), parts, body).await
}

/// `/seedreel` → `/seedreel/` (the engine's page uses relative links).
pub async fn bare() -> Redirect {
    Redirect::permanent("/seedreel/")
}

/// `GET /api/seedreel`: the Seedreel tab opens. Its iframe gets a cookie, the page whether the
/// engine runs.
pub async fn tab(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    let given = headers.get("x-token").and_then(|v| v.to_str().ok()).or(q.get("token").map(String::as_str));
    let Some(who) = app.who(&headers, given).await else {
        return (StatusCode::UNAUTHORIZED, "bad token").into_response();
    };
    let port = app.seedreel.port();
    let (running, status) = match get_json(port, "/engine/status").await {
        Ok(v) => (true, v.get("data").cloned()),
        Err(Fail::Down) => (false, None),
        Err(Fail::Other(_)) => (true, None),
    };
    let value = app.seedreel.new_session(&who, &app.auth.master());
    let secure = if crate::tailnet::proxied(&headers) { "; Secure" } else { "" };
    let set = format!("{COOKIE}={value}; Path=/seedreel/; Max-Age={}; HttpOnly; SameSite=Strict{secure}", SESSION_TTL.as_secs());
    let body = json!({
        "running": running,
        "port": port,
        "jobs": status.as_ref().map(|s| &s["jobs"]),
        "notify": status.as_ref().and_then(|s| s["notify"].as_bool()),
        "hint": (!running).then_some(DOWN),
    });
    ([(header::SET_COOKIE, set), (header::CACHE_CONTROL, "no-store".to_string())], Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_that_reach_the_engine() {
        let mut h = HeaderMap::new();
        for (k, v) in [
            ("x-token", "secret"), ("cookie", "sm_seedreel=abc; other=1"), ("authorization", "Bearer x"),
            ("tailscale-user-login", "someone@example.com"), ("tailscale-user-name", "Someone"), ("x-forwarded-for", "100.64.0.1"),
            ("host", "spark.example.ts.net"), ("origin", "https://spark.example.ts.net"), ("connection", "keep-alive"),
            ("sec-fetch-site", "same-origin"), ("range", "bytes=0-99"), ("content-type", "application/json"),
            ("last-event-id", "42"), ("accept", "text/event-stream"),
        ] {
            h.append(HeaderName::from_static(k), HeaderValue::from_static(v));
        }
        let out = request_headers(&h, 7870);
        for gone in ["x-token", "cookie", "authorization", "tailscale-user-login", "tailscale-user-name", "x-forwarded-for", "origin", "connection"] {
            assert!(!out.contains_key(gone), "{gone} must not reach the engine");
        }
        assert_eq!(out["host"], "127.0.0.1:7870");
        assert_eq!(out["x-forwarded-by"], "spark-monitor");
        for (k, v) in [("sec-fetch-site", "same-origin"), ("range", "bytes=0-99"), ("content-type", "application/json"), ("last-event-id", "42"), ("accept", "text/event-stream")] {
            assert_eq!(out[k], v);
        }
    }

    #[test]
    fn answers_and_queries() {
        let mut h = HeaderMap::new();
        for (k, v) in [("set-cookie", "a=b"), ("transfer-encoding", "chunked"), ("connection", "close"), ("content-type", "text/event-stream"),
            ("location", "/engine/jobs"), ("x-frame-options", "SAMEORIGIN"), ("content-range", "bytes 0-9/100")] {
            h.append(HeaderName::from_static(k), HeaderValue::from_static(v));
        }
        let out = response_headers(&h);
        assert!(!out.contains_key("set-cookie") && !out.contains_key("transfer-encoding") && !out.contains_key("connection"));
        assert_eq!(out["location"], "/seedreel/engine/jobs");
        assert_eq!(out["x-frame-options"], "SAMEORIGIN");
        assert_eq!(out["content-range"], "bytes 0-9/100");
        let mut h = HeaderMap::new();
        h.insert(header::LOCATION, HeaderValue::from_static("//elsewhere.example/x"));
        assert_eq!(response_headers(&h)["location"], "//elsewhere.example/x", "never made into a local path");

        assert_eq!(clean_query(Some("token=abc&path=a%2Fb.png&w=240")), Some("path=a%2Fb.png&w=240".into()));
        assert_eq!(clean_query(Some("ticket=1&token=2")), None);
        assert_eq!(clean_query(Some("tokens=1")), Some("tokens=1".into()));
        assert_eq!(clean_query(None), None);

        let mut h = HeaderMap::new();
        h.append(header::COOKIE, HeaderValue::from_static("a=1; sm_seedreel=v1"));
        assert_eq!(cookie(&h, "sm_seedreel"), Some("v1"));
        assert_eq!(cookie(&h, "b"), None);
    }

    #[test]
    fn jobs_and_their_processes() {
        let v: Value = serde_json::from_str(
            r#"{"protocol":1,"ok":true,"data":{"jobs":[
                {"id":"e1abc","op":"render","target":"puddle-club","state":"running","pid":500,"who":"x","progress":"12%"},
                {"id":"e2abc","op":"voice","target":null,"state":"running","pid":900},
                {"id":"e3abc","op":"render","target":"old","state":"finished","pid":300},
                {"id":"e4abc","op":"render","target":"later","state":"queued","pid":null}
            ]},"warnings":[],"error":null}"#,
        )
        .unwrap();
        let jobs = running_jobs(&v);
        assert_eq!(jobs.iter().map(|j| j.id.as_str()).collect::<Vec<_>>(), ["e1abc", "e2abc"]);
        assert_eq!(jobs[0].label(), "🎬 Seedreel: render puddle-club");
        assert_eq!(jobs[0].alert_name(), "Seedreel render puddle-club, job e1abc");
        assert_eq!(jobs[1].alert_name(), "Seedreel voice, job e2abc");
        assert_eq!(in_job("chrome", Some(&jobs[0])), "chrome in Seedreel render puddle-club, job e1abc");
        assert_eq!(in_job("chrome", None), "chrome");
        assert!(running_jobs(&json!({ "ok": false })).is_empty());
        let odd = Job { id: "e5".into(), op: "render".into(), target: Some("a\nb".into()), ..Default::default() };
        assert_eq!(odd.label(), "🎬 Seedreel: render ab");

        // 500 (the job) → 510 node → 520 chrome (its own group) → 530 renderer; 600 is unrelated.
        let table: HashMap<u32, Proc> = [
            (500, Proc { ppid: 10, pgrp: 500, start: 1 }),
            (510, Proc { ppid: 500, pgrp: 500, start: 2 }),
            (520, Proc { ppid: 510, pgrp: 520, start: 3 }),
            (530, Proc { ppid: 520, pgrp: 520, start: 4 }),
            (540, Proc { ppid: 1, pgrp: 500, start: 5 }), // orphaned, still in the job's group
            (600, Proc { ppid: 10, pgrp: 600, start: 6 }),
            (10, Proc { ppid: 1, pgrp: 10, start: 0 }),
        ]
        .into();
        let leaders: HashSet<u32> = [500, 900].into();
        let look = |p: u32| table.get(&p).copied();
        for pid in [500, 510, 520, 530, 540] {
            assert_eq!(owner(pid, &leaders, look), Some(500), "pid {pid}");
        }
        assert_eq!(owner(600, &leaders, look), None);
        assert_eq!(owner(10, &leaders, look), None);
        assert_eq!(owner(77, &leaders, look), None, "unknown process");

        let me = std::fs::read_to_string(format!("/proc/{}/stat", std::process::id())).unwrap();
        let p = parse_stat(&me).unwrap();
        assert!(p.ppid > 0 && p.start > 0);
        assert_eq!(parse_stat("12 (a (b) c) S 3 12 12 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 777 0 0"), Some(Proc { ppid: 3, pgrp: 12, start: 777 }));
    }

    #[test]
    fn the_tabs_cookie_lasts_as_long_as_the_key() {
        let dir = std::env::temp_dir().join(format!("sm-seedreel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tp = dir.join("token");
        std::fs::write(&tp, "master1").unwrap();
        let a = auth::Auth::new(tp.clone(), "master1".into(), true);
        let e = Engine::new(Arc::new(Guard::load()));
        let (key, id) = a.new_key("phone");
        let who = a.check(&key).unwrap();
        let c = e.new_session(&who, &a.master());
        assert!(e.session_ok(&c, &a));
        assert!(!e.session_ok("not-a-cookie", &a) && !e.session_ok("", &a));
        let m = e.new_session(&Who::Master, &a.master());
        assert!(e.session_ok(&m, &a));
        a.revoke(&id);
        assert!(!e.session_ok(&c, &a), "a forgotten device's cookie stops working");
        assert!(e.session_ok(&m, &a));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A small stand-in for the engine: a page, a status, an event stream that sends one event
    /// at a time, and an echo of what reached it.
    async fn fake_engine() -> u16 {
        use axum::{Router, routing::{any, get}};
        let events = || async {
            let s = futures_util::stream::unfold(0u32, |n| async move {
                if n > 0 {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
                (n < 3).then(|| (Ok::<_, std::io::Error>(format!("event: job\ndata: {n}\n\n")), n + 1))
            });
            ([(header::CONTENT_TYPE, "text/event-stream")], Body::from_stream(s))
        };
        let echo = |req: Request| async move {
            let (p, b) = req.into_parts();
            let n = axum::body::to_bytes(b, usize::MAX).await.map_or(0, |b| b.len());
            let h: serde_json::Map<String, Value> = p.headers.iter().map(|(k, v)| (k.to_string(), json!(v.to_str().unwrap_or("")))).collect();
            Json(json!({ "method": p.method.as_str(), "uri": p.uri.to_string(), "headers": h, "bytes": n }))
        };
        let app = Router::new()
            .route("/engine/status", get(|| async { Json(json!({ "protocol": 1, "ok": true, "data": { "notify": false } })) }))
            .route("/engine/events", get(events))
            .route("/", any(echo))
            .route("/{*rest}", any(echo));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        port
    }

    fn parts(method: &str, uri: &str, headers: &[(&'static str, &'static str)]) -> Parts {
        let mut b = axum::http::Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        b.body(()).unwrap().into_parts().0
    }

    #[tokio::test]
    async fn proxies_and_streams() {
        let port = fake_engine().await;
        assert_eq!(get_json(port, "/engine/status").await.unwrap()["data"]["notify"], false);

        // what reaches the engine
        let p = parts("POST", "/seedreel/engine/jobs?token=t&x=1", &[("x-token", "t"), ("content-type", "application/json"), ("content-length", "5"), ("sec-fetch-site", "same-origin"), ("tailscale-user-login", "a@b")]);
        let res = forward(port, p, Body::from("hello")).await;
        assert_eq!(res.status(), StatusCode::OK);
        let v: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_eq!(v["method"], "POST");
        assert_eq!(v["uri"], "/engine/jobs?x=1");
        assert_eq!(v["bytes"], 5);
        assert_eq!(v["headers"]["host"], format!("127.0.0.1:{port}"));
        assert_eq!(v["headers"]["x-forwarded-by"], "spark-monitor");
        assert_eq!(v["headers"]["sec-fetch-site"], "same-origin");
        assert!(v["headers"].get("x-token").is_none() && v["headers"].get("tailscale-user-login").is_none());

        // the engine's page at /seedreel/
        let res = forward(port, parts("GET", "/seedreel/", &[]), Body::empty()).await;
        let v: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_eq!(v["uri"], "/");

        // Server-Sent Events arrive one at a time, not at the end
        let res = forward(port, parts("GET", "/seedreel/engine/events", &[("accept", "text/event-stream")]), Body::empty()).await;
        assert_eq!(res.headers()["content-type"], "text/event-stream");
        let mut s = res.into_body().into_data_stream();
        let t0 = Instant::now();
        let first = s.next().await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&first).contains("data: 0"));
        assert!(t0.elapsed() < Duration::from_millis(250), "the first event came at once");
        let mut rest = String::new();
        while let Some(c) = s.next().await {
            rest += &String::from_utf8_lossy(&c.unwrap());
        }
        assert!(rest.contains("data: 2") && t0.elapsed() >= Duration::from_millis(550));

        // too big
        let res = forward(port, parts("PUT", "/seedreel/engine/store/x", &[("content-length", "67108865")]), Body::empty()).await;
        assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // nothing listening: a hint, as JSON for fetches and as a page for the iframe
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let res = forward(free, parts("GET", "/seedreel/engine/status", &[]), Body::empty()).await;
        assert_eq!(res.status(), StatusCode::BAD_GATEWAY);
        let v: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_eq!(v["error"]["fix"], "npx seedreel serve");
        let res = forward(free, parts("GET", "/seedreel/", &[("accept", "text/html")]), Body::empty()).await;
        assert_eq!(res.status(), StatusCode::BAD_GATEWAY);
        assert!(String::from_utf8_lossy(&axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap()).contains("npx seedreel serve"));
    }
}
