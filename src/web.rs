//! HTTP endpoints besides the WebSocket: file transfer, screenshots,
//! one-click launchers, and the files that make the page installable (PWA).

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::UNIX_EPOCH,
};

use anyhow::{Context, Result};
use axum::{
    Json,
    body::Body,
    extract::{Path as UrlPath, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use serde_json::json;
use tokio::io::AsyncWriteExt;

use crate::{
    App, doctor, monitor, shell, windows,
    auth::{Ticket, Who},
    guard,
    screenwatch::{self as watch, Region},
};

type Q = Query<HashMap<String, String>>;

fn err(code: StatusCode, msg: impl std::fmt::Display) -> Response {
    (code, msg.to_string()).into_response()
}

/// Token from the X-Token header (fetch) or ?token= (plain links); see `App::check_access`.
pub(crate) async fn authorized(app: &App, headers: &HeaderMap, q: &HashMap<String, String>) -> bool {
    let given = headers.get("x-token").and_then(|v| v.to_str().ok()).or(q.get("token").map(String::as_str));
    app.check_access(headers, given).await
}

pub fn downloads_dir() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/tmp".into());
    // Respect a localized Downloads folder from ~/.config/user-dirs.dirs.
    let custom = std::fs::read_to_string(home.join(".config/user-dirs.dirs")).ok().and_then(|t| {
        let line = t.lines().find(|l| l.starts_with("XDG_DOWNLOAD_DIR="))?;
        let v = line.split_once('=')?.1.trim().trim_matches('"');
        Some(PathBuf::from(v.replace("$HOME", &home.to_string_lossy())))
    });
    custom.unwrap_or_else(|| home.join("Downloads"))
}

/// A plain file name: no directories, no hidden tricks.
pub(crate) fn safe_name(name: &str) -> Option<String> {
    let name = name.rsplit(['/', '\\']).next()?.trim();
    if name.is_empty() || name == "." || name == ".." || name.contains('\0') || name.len() > 255 {
        return None;
    }
    Some(name.to_string())
}

pub async fn list_files(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let dir = downloads_dir();
    let mut files = Vec::new();
    if let Ok(mut rd) = tokio::fs::read_dir(&dir).await {
        while let Ok(Some(e)) = rd.next_entry().await {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let Ok(meta) = e.metadata().await else { continue };
            if !meta.is_file() {
                continue;
            }
            let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
            files.push(json!({ "name": name, "size": meta.len(), "mtime": mtime }));
        }
    }
    files.sort_by_key(|f| std::cmp::Reverse(f["mtime"].as_u64().unwrap_or(0)));
    files.truncate(300);
    axum::Json(json!({ "dir": dir.to_string_lossy(), "files": files })).into_response()
}

pub async fn download(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    // A download ticket lets another app (the phone's browser) fetch one file, without the key.
    let ticketed = match q.get("ticket").map(|t| app.auth.redeem(t)) {
        Some(Some(Ticket::Download(n))) if app.tailnet.allowed(&headers).await => Some(n),
        Some(_) => return err(StatusCode::UNAUTHORIZED, "this download link has expired: start it again"),
        None => None,
    };
    if ticketed.is_none() && !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let Some(name) = ticketed.or_else(|| q.get("name").cloned()).and_then(|n| safe_name(&n)) else {
        return err(StatusCode::BAD_REQUEST, "bad file name");
    };
    let dir = downloads_dir();
    let path = dir.join(&name);
    // Refuse symlinks that lead out of the folder.
    let (Ok(real), Ok(real_dir)) = (tokio::fs::canonicalize(&path).await, tokio::fs::canonicalize(&dir).await) else {
        return err(StatusCode::NOT_FOUND, "no such file");
    };
    if !real.starts_with(&real_dir) {
        return err(StatusCode::FORBIDDEN, "outside the downloads folder");
    }
    let file = match tokio::fs::File::open(&real).await {
        Ok(f) => f,
        Err(e) => return err(StatusCode::NOT_FOUND, e),
    };
    let len = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    let stream = tokio_stream_from_file(file);
    let mut res = Response::new(Body::from_stream(stream));
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    if let Ok(v) = HeaderValue::from_str(&content_disposition(&name)) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    res
}

fn content_disposition(name: &str) -> String {
    let ascii: String = name.chars().map(|c| if c.is_ascii_graphic() && c != '"' && c != '\\' || c == ' ' { c } else { '_' }).collect();
    let encoded: String = name
        .bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect();
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

/// Read a file as a stream of chunks without loading it into memory.
pub(crate) fn tokio_stream_from_file(file: impl tokio::io::AsyncRead + Unpin) -> impl futures_util::Stream<Item = std::io::Result<Vec<u8>>> {
    futures_util::stream::unfold(file, |mut f| async move {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; 256 * 1024];
        match f.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok(buf), f))
            }
            Err(e) => Some((Err(e), f)),
        }
    })
}

/// Pick "name (2).ext" when "name.ext" exists.
async fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let p = dir.join(name);
    if tokio::fs::symlink_metadata(&p).await.is_err() {
        return p;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    for n in 2.. {
        let p = dir.join(format!("{stem} ({n}){ext}"));
        if tokio::fs::symlink_metadata(&p).await.is_err() {
            return p;
        }
    }
    unreachable!()
}

pub async fn upload(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q, body: Body) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let Some(name) = q.get("name").and_then(|n| safe_name(n)) else {
        return err(StatusCode::BAD_REQUEST, "bad file name");
    };
    let dir = downloads_dir();
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    match save_upload(&dir, &name, body).await {
        Ok(path) => {
            let saved = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(name);
            axum::Json(json!({ "saved": saved, "dir": dir.to_string_lossy() })).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    }
}

/// Write to a hidden temp file, then link it into place, so a broken upload
/// never looks complete and two uploads never overwrite each other.
async fn save_upload(dir: &Path, name: &str, body: Body) -> Result<PathBuf> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".{name}.{}-{seq}.part", std::process::id()));
    let result = async {
        let mut file = tokio::fs::File::create(&tmp).await.context("cannot create file")?;
        let mut stream = body.into_data_stream();
        while let Some(chunk) = stream.next().await {
            file.write_all(&chunk.context("upload interrupted")?).await?;
        }
        file.flush().await?;
        file.sync_all().await?;
        drop(file);
        // hard_link fails instead of replacing an existing file, so a name
        // taken by a concurrent upload just moves on to the next "(n)".
        loop {
            let dest = unique_path(dir, name).await;
            match tokio::fs::hard_link(&tmp, &dest).await {
                Ok(()) => {
                    tokio::fs::remove_file(&tmp).await?;
                    return Ok(dest);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    result
}

/// A lossless PNG of the remote screen, served via the shared MIT-SHM pixel hub.
pub async fn screenshot(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let cap = app.capture.clone();
    match tokio::task::spawn_blocking(move || cap.grab(None)?.png()).await {
        Ok(Ok(png)) => {
            ([(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "no-store")], png).into_response()
        }
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname").map(|s| s.trim().to_string()).unwrap_or_else(|_| "localhost".into())
}

/// Double-click scripts that open the SSH tunnel and the page.
pub async fn launcher(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    axum::extract::Path(os): axum::extract::Path<String>,
    Query(q): Q,
) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let host = format!("{}.local", hostname());
    let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
    let port = app.port;
    let (name, body) = match os.as_str() {
        "mac" => ("spark-monitor.command", format!(
r#"#!/bin/bash
# spark-monitor launcher for macOS: opens an SSH tunnel and the remote desktop.
# First time only:  chmod +x ~/Downloads/spark-monitor.command
# then right-click > Open (macOS asks once because it was downloaded).
HOST="{host}"      # or the Tailscale IP / name of the machine
USER_NAME="{user}"
PORT={port}

if ! nc -z localhost "$PORT" 2>/dev/null; then
  echo "Opening tunnel to $USER_NAME@$HOST ..."
  ssh -f -N -o ExitOnForwardFailure=yes -o ServerAliveInterval=30 \
      -L "$PORT:localhost:$PORT" "$USER_NAME@$HOST" || {{ echo "SSH failed."; read -n1 -p "Press a key to close"; exit 1; }}
fi
open "http://localhost:$PORT/"
"#)),
        "windows" => ("spark-monitor.bat", format!(
"@echo off\r
rem spark-monitor launcher for Windows: opens an SSH tunnel and the remote desktop.\r
rem Uses the OpenSSH client built into Windows 10/11.\r
set HOST={host}\r
set USER_NAME={user}\r
set PORT={port}\r
rem Change HOST to the Tailscale IP or name if .local does not resolve.\r
\r
powershell -NoProfile -Command \"try {{ (New-Object Net.Sockets.TcpClient('localhost', %PORT%)).Close(); exit 0 }} catch {{ exit 1 }}\" >nul 2>&1\r
if errorlevel 1 (\r
  start \"spark-monitor tunnel (keep open)\" ssh -N -o ExitOnForwardFailure=yes -o ServerAliveInterval=30 -L %PORT%:localhost:%PORT% %USER_NAME%@%HOST%\r
  timeout /t 3 /nobreak >nul\r
)\r
start \"\" \"http://localhost:%PORT%/\"\r
")),
        _ => return err(StatusCode::NOT_FOUND, "use mac or windows"),
    };
    (
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\"")),
        ],
        body,
    )
        .into_response()
}

// ---------- installable app (PWA) ----------

pub const SERVICE_WORKER: &str = "\
// Service worker: makes the page installable, and catches \"Share\" from the phone's share menu
// (the manifest's share_target posts to /share). Everything else is live: nothing is cached.
self.addEventListener('install', () => self.skipWaiting());
self.addEventListener('activate', (e) => e.waitUntil(self.clients.claim()));
self.addEventListener('fetch', (e) => {
  const u = new URL(e.request.url);
  if (e.request.method === 'POST' && u.pathname === '/share') e.respondWith(share(e.request));
});
// The shared link, text or files wait in a cache until the page (signed in) sends them on.
async function share(req) {
  const f = await req.formData();
  const c = await caches.open('sm-share');
  for (const k of await c.keys()) await c.delete(k);
  const files = f.getAll('files').filter((x) => typeof x === 'object' && x.size !== undefined);
  const meta = { title: f.get('title') || '', text: f.get('text') || '', url: f.get('url') || '', files: files.map((x) => x.name || 'shared file'), at: Date.now() };
  await c.put('/share-inbox', new Response(JSON.stringify(meta)));
  for (let i = 0; i < files.length; i++) await c.put('/share-inbox/' + i, new Response(files[i]));
  return Response.redirect('/#share', 303);
}
";

pub fn manifest() -> String {
    json!({
        "name": format!("spark-monitor ({})", hostname()),
        "short_name": "spark-monitor",
        "start_url": "/",
        "scope": "/",
        "display": "standalone",
        // Installed on a phone: no browser bars, no status bar.
        "display_override": ["fullscreen", "standalone"],
        "orientation": "any",
        "background_color": "#0b0d10",
        "theme_color": "#14171c",
        // \"Share\" from the phone's share menu: a link opens on the Spark, files go to Downloads.
        "share_target": {
            "action": "/share",
            "method": "POST",
            "enctype": "multipart/form-data",
            "params": { "title": "title", "text": "text", "url": "url", "files": [{ "name": "files", "accept": ["*/*"] }] }
        },
        // Long-press the app icon: these, without opening the whole page first.
        "shortcuts": shortcuts(),
        "icons": [
            { "src": "/icon-192.png", "sizes": "192x192", "type": "image/png" },
            { "src": "/icon-512.png", "sizes": "512x512", "type": "image/png" },
            { "src": "/icon.svg", "sizes": "any", "type": "image/svg+xml" }
        ]
    })
    .to_string()
}

/// The app icon's shortcuts: open the page at #do=… (the page runs it once connected).
fn shortcuts() -> serde_json::Value {
    let icon = json!([{ "src": "/icon-192.png", "sizes": "192x192", "type": "image/png" }]);
    let mut list = vec![
        json!({ "name": "Unlock the Spark", "short_name": "Unlock", "url": "/#do=unlock", "icons": icon }),
        json!({ "name": "Screenshot", "short_name": "Screenshot", "url": "/#do=screenshot", "icons": icon }),
        json!({ "name": "Restart desktop", "short_name": "Restart desktop", "url": "/#do=restart-desktop", "icons": icon }),
    ];
    // "Monitor: PC" for each input you have named (Spark tab › Monitor).
    for (code, label) in monitor::labels().into_iter().take(3) {
        let label: String = label.chars().take(20).collect();
        list.push(json!({ "name": format!("Show {label} on the monitor"), "short_name": format!("Monitor: {label}"), "url": format!("/#do=monitor:{code}"), "icons": icon }));
    }
    json!(list)
}

pub const ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><rect width="64" height="64" rx="14" fill="#14171c"/><rect x="11" y="15" width="42" height="28" rx="4" fill="none" stroke="#76b900" stroke-width="4"/><path d="M24 51h16M32 43v8" stroke="#76b900" stroke-width="4" stroke-linecap="round"/><circle cx="32" cy="29" r="5" fill="#d6dae1"/></svg>"##;

/// The same icon as a PNG, drawn with signed distance functions (anti-aliased).
fn render_icon(size: u32) -> Vec<u8> {
    let s = size as f32 / 64.0;
    let rrect = |px: f32, py: f32, x: f32, y: f32, w: f32, h: f32, r: f32| {
        let (cx, cy) = (x + w / 2.0, y + h / 2.0);
        let qx = (px - cx).abs() - (w / 2.0 - r);
        let qy = (py - cy).abs() - (h / 2.0 - r);
        (qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0)) - r
    };
    let seg = |px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32| {
        let (pax, pay, bax, bay) = (px - ax, py - ay, bx - ax, by - ay);
        let t = ((pax * bax + pay * bay) / (bax * bax + bay * bay)).clamp(0.0, 1.0);
        (pax - bax * t).hypot(pay - bay * t)
    };
    let cover = |d: f32| (0.5 - d * s).clamp(0.0, 1.0);
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let (px, py) = ((x as f32 + 0.5) / s, (y as f32 + 0.5) / s);
            let bg = cover(rrect(px, py, 0.0, 0.0, 64.0, 64.0, 14.0));
            let screen = cover(rrect(px, py, 11.0, 15.0, 42.0, 28.0, 4.0).abs() - 2.0);
            let stand = cover(seg(px, py, 24.0, 51.0, 40.0, 51.0).min(seg(px, py, 32.0, 43.0, 32.0, 51.0)) - 2.0);
            let dot = cover((px - 32.0).hypot(py - 29.0) - 5.0);
            let green = screen.max(stand);
            let mix = |base: f32, g: f32, d: f32| base * (1.0 - green) * (1.0 - dot) + g * green + d * dot;
            rgba.extend_from_slice(&[
                mix(20.0, 118.0, 214.0) as u8,
                mix(23.0, 185.0, 218.0) as u8,
                mix(28.0, 0.0, 225.0) as u8,
                (bg * 255.0) as u8,
            ]);
        }
    }
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, size, size);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    if let Ok(mut w) = enc.write_header() {
        let _ = w.write_image_data(&rgba);
    }
    out
}

pub fn icon_png(size: u32) -> &'static [u8] {
    static I192: OnceLock<Vec<u8>> = OnceLock::new();
    static I512: OnceLock<Vec<u8>> = OnceLock::new();
    if size <= 192 { I192.get_or_init(|| render_icon(192)) } else { I512.get_or_init(|| render_icon(512)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_sanitized() {
        assert_eq!(safe_name("a.txt").as_deref(), Some("a.txt"));
        assert_eq!(safe_name("../../etc/passwd").as_deref(), Some("passwd"));
        assert_eq!(safe_name("C:\\x\\y.doc").as_deref(), Some("y.doc"));
        assert_eq!(safe_name(".."), None);
        assert_eq!(web_link(" https://example.com/a?b=c "), Some("https://example.com/a?b=c"));
        for bad in ["file:///etc/passwd", "javascript:alert(1)", "https://a b", "https://", "ftp://x.y", "http://x\ny"] {
            assert_eq!(web_link(bad), None, "{bad}");
        }
        assert_eq!(safe_name(""), None);
    }

    #[test]
    fn icon_renders() {
        let png = render_icon(64);
        assert_eq!(&png[1..4], b"PNG");
    }
}

/// The address for reaching this server from outside the home, if `tailscale serve` publishes it.
pub async fn remote(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    axum::Json(serde_json::json!({ "url": crate::tailnet::url(app.port).await })).into_response()
}

// ---------- alerts (see alerts.rs) ----------

pub async fn alerts_get(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    axum::Json(app.alerts.view()).into_response()
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertSettings {
    memory: Option<bool>,
    oom: Option<bool>,
    boot: Option<bool>,
    gpu_hot: Option<bool>,
}

pub async fn alerts_put(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Query(q): Q,
    axum::Json(s): axum::Json<AlertSettings>,
) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    app.alerts.update(s.memory, s.oom, s.boot, s.gpu_hot);
    axum::Json(app.alerts.view()).into_response()
}

fn pid_of(q: &HashMap<String, String>) -> Option<u32> {
    q.get("pid")?.parse().ok()
}

pub async fn alerts_watch(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let Some(pid) = pid_of(&q) else { return err(StatusCode::BAD_REQUEST, "pid?") };
    match app.alerts.watch(pid) {
        Ok(w) => axum::Json(w).into_response(),
        Err(e) => err(StatusCode::NOT_FOUND, format!("{e:#}")),
    }
}

pub async fn alerts_unwatch(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let Some(pid) = pid_of(&q) else { return err(StatusCode::BAD_REQUEST, "pid?") };
    app.alerts.unwatch(pid);
    axum::Json(app.alerts.view()).into_response()
}

pub async fn alerts_test(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let buttons = vec![crate::alerts::Button::Open, crate::alerts::Button::Do("Try a button", "ping".into())];
    match app.alerts.send_with("spark-monitor test", "Alerts from the Spark reach this phone.", 3, &["bell"], Some(app.port), buttons).await {
        Ok(()) => axum::Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => err(StatusCode::BAD_GATEWAY, format!("{e:#}")),
    }
}

// ---------- sign-in: device keys, tickets ----------

fn given(headers: &HeaderMap) -> Option<&str> {
    headers.get("x-token").and_then(|v| v.to_str().ok())
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
pub struct SessionReq {
    ticket: Option<String>,
    /// What the page calls this device ("Android phone"), if the tailnet has no name for it.
    name: Option<String>,
}

/// Trade the master token (or a login ticket) for a key of this device's own. The page keeps
/// only the key, so the master token does not sit in every browser.
pub async fn session_new(State(app): State<Arc<App>>, headers: HeaderMap, body: Option<Json<SessionReq>>) -> Response {
    let req = body.map(|b| b.0).unwrap_or_default();
    let ok = match &req.ticket {
        Some(t) => matches!(app.auth.redeem(t), Some(Ticket::Login)) && app.tailnet.allowed(&headers).await,
        None => matches!(app.who(&headers, given(&headers)).await, Some(Who::Master)),
    };
    if !ok {
        if req.ticket.is_some() {
            let _guard = app.fail_lock.lock().await;
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        return err(StatusCode::UNAUTHORIZED, "this link has expired: open the desktop again from Spark Deck, or use the link from spark-monitor --print-url");
    }
    let peer = app.peer(&headers).await;
    let name = match (&peer, req.name) {
        (Some(p), _) => p.name.clone(),
        (None, Some(n)) if !n.trim().is_empty() => n.trim().to_string(),
        _ => "browser".to_string(),
    };
    let (key, id) = app.auth.new_key(&name);
    Json(json!({ "key": key, "id": id, "name": name })).into_response()
}

/// "Forget this device": the key it signed in with stops working.
pub async fn session_end(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    match app.who(&headers, given(&headers)).await {
        Some(Who::Device { id, .. }) => {
            app.auth.revoke(&id);
            StatusCode::NO_CONTENT.into_response()
        }
        Some(Who::Master) => StatusCode::NO_CONTENT.into_response(),
        None => err(StatusCode::UNAUTHORIZED, "bad token"),
    }
}

/// Signed-in devices and who is viewing now.
pub async fn devices(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    Json(json!({ "keys": app.auth.keys(), "viewers": app.viewers(), "keyDays": 30 })).into_response()
}

pub async fn device_revoke(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q, UrlPath(id): UrlPath<String>) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    app.kick_key(&id);
    if app.auth.revoke(&id) { StatusCode::NO_CONTENT.into_response() } else { err(StatusCode::NOT_FOUND, "no such device") }
}

pub async fn viewer_kick(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q, UrlPath(id): UrlPath<u64>) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    if app.kick(id) { StatusCode::NO_CONTENT.into_response() } else { err(StatusCode::NOT_FOUND, "no such viewer") }
}

#[derive(serde::Deserialize)]
pub struct TicketReq {
    kind: String,
    name: Option<String>,
    /// "pair": the address the phone should open (the page's own, or its Tailscale one).
    base: Option<String>,
}

/// A QR code of `text` as SVG.
fn qr_svg(text: &str) -> Option<String> {
    use qrcode::render::svg;
    let code = qrcode::QrCode::with_error_correction_level(text.as_bytes(), qrcode::EcLevel::M).ok()?;
    Some(code.render::<svg::Color>().min_dimensions(240, 240).quiet_zone(true).dark_color(svg::Color("#000000")).light_color(svg::Color("#ffffff")).build())
}

/// A single-use ticket: "login" (30 s; Spark Deck's Desktop tab), "link" (10 min; the copied
/// Tailscale link) or "download" (60 s; a file opened in the phone's browser).
pub async fn ticket(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q, Json(req): Json<TicketReq>) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let (kind, ttl) = match req.kind.as_str() {
        "login" => (Ticket::Login, 30),
        // "Copy link": pasted into another device, so a little longer.
        "link" => (Ticket::Login, 600),
        // "Pair a phone": a QR code on this screen, scanned by the phone. Signs in once.
        "pair" => (Ticket::Login, 300),
        "music" => match req.name.as_deref().and_then(safe_name) {
            Some(n) if crate::music::mime(&n).is_some() => (Ticket::Music(n), 4 * 3600),
            _ => return err(StatusCode::BAD_REQUEST, "bad track name"),
        },
        "download" => match req.name.as_deref().and_then(safe_name) {
            Some(n) => (Ticket::Download(n), 60),
            None => return err(StatusCode::BAD_REQUEST, "bad file name"),
        },
        _ => return err(StatusCode::BAD_REQUEST, "unknown ticket kind"),
    };
    let ticket = app.auth.ticket(kind, std::time::Duration::from_secs(ttl));
    if req.kind == "pair" {
        let Some(base) = req.base.as_deref().and_then(web_link) else { return err(StatusCode::BAD_REQUEST, "bad address") };
        let url = format!("{}/#ticket={ticket}", base.trim_end_matches('/'));
        let Some(svg) = qr_svg(&url) else { return err(StatusCode::INTERNAL_SERVER_ERROR, "could not make the QR code") };
        return Json(json!({ "ticket": ticket, "url": url, "svg": svg, "seconds": ttl })).into_response();
    }
    Json(json!({ "ticket": ticket })).into_response()
}

/// All visible top-level windows (for command palette search).
pub async fn window_list(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    match tokio::task::spawn_blocking(windows::list).await {
        Ok(Ok(list)) => Json(json!({ "list": list })).into_response(),
        Ok(Err(e)) => err(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")),
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "failed"),
    }
}

/// Timeline events and running Seedreel jobs (for Time Machine, command palette, and status pills).
pub async fn events_list(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    Json(json!({
        "events": app.hub.timeline_events(),
        "seedreel": app.seedreel.running().into_iter().map(|j| json!({ "id": j.id, "label": j.label(), "pid": j.pid })).collect::<Vec<_>>(),
    }))
    .into_response()
}

#[derive(serde::Deserialize)]
pub struct StopProcReq {
    pid: u32,
    start: u64,
}

/// Safely stop a non-protected user process from the Monitor panel (uses pidfd + protected() check).
pub async fn proc_stop(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q, Json(r): Json<StopProcReq>) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    match tokio::task::spawn_blocking(move || guard::stop_process(r.pid, r.start)).await {
        Ok(Ok(name)) => Json(json!({ "ok": true, "name": name })).into_response(),
        Ok(Err(e)) => err(StatusCode::CONFLICT, format!("{e:#}")),
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "failed"),
    }
}

/// Time-limited ticketed cropped JPEG attached to a "Tell me when..." phone alert.
/// Uses `peek_watch_snap` (read-only, 30 min TTL) so ntfy notification preview + tap both succeed.
pub async fn watch_snap(State(app): State<Arc<App>>, headers: HeaderMap, UrlPath(ticket): UrlPath<String>) -> Response {
    let name = match app.auth.peek_watch_snap(&ticket) {
        Some(n) if app.tailnet.allowed(&headers).await => n,
        _ => return err(StatusCode::UNAUTHORIZED, "this snapshot link has expired"),
    };
    let Some(safe) = safe_name(&name) else {
        return err(StatusCode::BAD_REQUEST, "bad snapshot");
    };
    match tokio::fs::read(watch::watch_snap_dir().join(safe)).await {
        Ok(b) => ([(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "private, no-store")], b).into_response(),
        Err(_) => err(StatusCode::NOT_FOUND, "snapshot expired"),
    }
}

/// Follow a window: the one under a screen point, where one is now, or the active one.
pub async fn window_at(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let num = |k: &str| q.get(k).and_then(|v| v.parse::<f64>().ok()).map(|v| v.round() as i32);
    let (Some(x), Some(y)) = (num("x"), num("y")) else { return err(StatusCode::BAD_REQUEST, "x and y needed") };
    match tokio::task::spawn_blocking(move || windows::at(x, y)).await {
        Ok(Ok(Some(w))) => Json(w).into_response(),
        Ok(Ok(None)) => err(StatusCode::NOT_FOUND, "no window there"),
        Ok(Err(e)) => err(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")),
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "failed"),
    }
}

pub async fn window_get(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q, UrlPath(id): UrlPath<String>) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    if id == "active" {
        return match tokio::task::spawn_blocking(windows::active).await {
            Ok(Ok((win, p))) => Json(json!({ "win": win, "pointer": p })).into_response(),
            Ok(Err(e)) => err(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")),
            Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "failed"),
        };
    }
    let Ok(id) = id.parse::<u32>() else { return err(StatusCode::BAD_REQUEST, "bad window id") };
    match tokio::task::spawn_blocking(move || windows::get(id)).await {
        Ok(Ok(Some(w))) => Json(w).into_response(),
        Ok(Ok(None)) => err(StatusCode::NOT_FOUND, "the window is gone"),
        Ok(Err(e)) => err(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")),
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "failed"),
    }
}

/// Rescue shell (shell.rs): a terminal over a WebSocket, `?cols=&rows=`.
pub async fn shell_ws(
    ws: axum::extract::WebSocketUpgrade,
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Query(q): Q,
) -> Response {
    let Some(who) = app.who(&headers, q.get("token").map(String::as_str)).await else {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    };
    if app.child || !app.guard.settings().shell {
        return err(StatusCode::FORBIDDEN, "the rescue shell is turned off (Spark tab)");
    }
    let name = match (app.peer(&headers).await, who) {
        (Some(p), _) => p.name,
        (None, Who::Device { name, .. }) => name,
        (None, Who::Master) => "this computer or an SSH tunnel".into(),
    };
    let dim = |k: &str, d: u16| q.get(k).and_then(|v| v.parse().ok()).unwrap_or(d);
    let (cols, rows) = (dim("cols", 80), dim("rows", 24));
    let persist = q.get("persist").is_some_and(|v| v == "1" || v == "true");
    ws.on_upgrade(move |sock| shell::session(sock, name, cols, rows, persist))
}

/// A button on a phone alert. The ticket is the permission; the request must still come from
/// one of the owner's tailnet devices.
pub async fn act(State(app): State<Arc<App>>, headers: HeaderMap, UrlPath(t): UrlPath<String>) -> Response {
    let what = match app.auth.redeem(&t) {
        Some(Ticket::Action(a)) if app.tailnet.allowed(&headers).await => a,
        _ => {
            let _guard = app.fail_lock.lock().await;
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            return err(StatusCode::UNAUTHORIZED, "this button has expired or was used already");
        }
    };
    let mut parts = what.splitn(3, ':');
    let msg = match (parts.next(), parts.next(), parts.next()) {
        (Some("stop"), Some(pid), Some(start)) => {
            let (Ok(pid), Ok(start)) = (pid.parse(), start.parse()) else { return err(StatusCode::BAD_REQUEST, "bad action") };
            // Part of a Seedreel job: say which ("chrome in Seedreel render …, job …").
            let job = app.seedreel.job_of(pid);
            match tokio::task::spawn_blocking(move || guard::stop_process(pid, start)).await {
                Ok(Ok(name)) => {
                    let name = crate::seedreel::in_job(&name, job.as_ref());
                    let a = app.alerts.clone();
                    let _ = a.send(&format!("Stopped {name}"), "It was asked to quit; it is ended for good in 8 seconds if it doesn't.", 3, &["white_check_mark"], None).await;
                    format!("stopped {name}")
                }
                Ok(Err(e)) => {
                    let _ = app.alerts.send("Not stopped", &format!("{e:#}"), 3, &["information_source"], None).await;
                    format!("{e:#}")
                }
                Err(_) => "failed".into(),
            }
        }
        (Some("doctor"), Some("restart"), None) => match app.restart_desktop("tapped in an alert") {
            Ok(()) => "restarting the desktop".into(),
            Err(e) => {
                let _ = app.alerts.send("Desktop not restarted", &format!("{e:#}"), 3, &["information_source"], None).await;
                format!("{e:#}")
            }
        },
        (Some("ping"), None, None) => {
            let _ = app.alerts.send("Buttons work", "The Spark got your tap.", 3, &["white_check_mark"], None).await;
            "pong".into()
        }
        (Some("snooze"), Some(kind), None) => {
            app.alerts.snooze(kind, std::time::Duration::from_secs(3600));
            format!("{kind} alerts quiet for an hour")
        }
        (Some("seedreel"), Some("cancel"), Some(job_id)) => {
            match app.seedreel.cancel_job(job_id).await {
                Ok(()) => {
                    let _ = app.alerts.send("Cancelled Seedreel job", &format!("Asked Seedreel to cancel job {job_id}."), 3, &["white_check_mark"], None).await;
                    format!("cancelled seedreel job {job_id}")
                }
                Err(e) => {
                    let _ = app.alerts.send("Could not cancel Seedreel job", &format!("{e:#}"), 3, &["information_source"], None).await;
                    format!("{e:#}")
                }
            }
        }
        (Some("watch"), Some("rearm"), Some(id)) => match app.watcher.rearm(id) {
            Some(r) => {
                let _ = app.alerts.send("Watching again", &format!("Re-armed watch: {}", if r.label.is_empty() { "marked area" } else { &r.label }), 3, &["eyes"], None).await;
                "re-armed watch".into()
            }
            None => "watch no longer available".into(),
        },
        (Some("kick"), Some(name), None) => {
            let ids: Vec<u64> = app.clients().map.iter().filter(|(_, c)| c.name == name).map(|(id, _)| *id).collect();
            let n = ids.len();
            ids.into_iter().for_each(|id| {
                app.kick(id);
            });
            // Also revoke device keys matching that name so it cannot simply reconnect.
            let mut revoked = 0usize;
            for k in app.auth.keys() {
                if k.name == name && app.auth.revoke(&k.id) {
                    revoked += 1;
                }
            }
            let _ = app.alerts.send("Device disconnected", &format!("Disconnected {name} ({n} session(s), {revoked} key(s) forgotten)."), 3, &["shield"], None).await;
            format!("{n} disconnected, {revoked} revoked")
        }
        _ => return err(StatusCode::BAD_REQUEST, "unknown action"),
    };
    Json(json!({ "ok": true, "msg": msg })).into_response()
}

// ---------- the Spark: lock, memory guard, replay ----------

pub async fn settings_get(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let s = app.guard.settings();
    let (locked, (cap, used)) = tokio::task::spawn_blocking(|| (guard::locked(), guard::memory_guard_state())).await.unwrap_or_default();
    let frames = watch::replay_frames();
    Json(json!({
        "settings": s,
        "locked": locked,
        "guard": { "capBytes": cap, "usedBytes": used, "suggestedGb": guard::cap_gb(&guard::Settings { guard_gb: 0, ..s.clone() }) },
        "replay": { "frames": frames.len(), "from": frames.first(), "to": frames.last() },
        "doctor": tokio::task::spawn_blocking(move || doctor::view(s.doctor)).await.unwrap_or_default(),
    }))
    .into_response()
}

pub async fn settings_put(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q, Json(patch): Json<guard::SettingsPatch>) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let old = app.guard.settings();
    let mut s = old.clone();
    s.apply_patch(patch);
    s.lock_after_min = s.lock_after_min.clamp(1, 120);
    s.replay_hours = s.replay_hours.clamp(1, 48);
    if s.guard_gb > 0 {
        s.guard_gb = s.guard_gb.clamp(8, 4096);
    }
    if old.memory_guard != s.memory_guard || old.guard_gb != s.guard_gb {
        let g = s.clone();
        if let Ok(Err(e)) = tokio::task::spawn_blocking(move || guard::apply_memory_guard(&g)).await {
            return err(StatusCode::INTERNAL_SERVER_ERROR, format!("memory guard: {e:#}"));
        }
    }
    if !s.replay {
        tokio::task::spawn_blocking(|| watch::prune_replay(0));
    }
    app.guard.save(s);
    settings_get(State(app), headers, Query(q)).await
}

#[derive(serde::Deserialize)]
pub struct LockReq {
    lock: bool,
}

#[derive(serde::Deserialize)]
pub struct OpenReq {
    url: String,
}

/// Only plain web links: no file:, javascript:, custom schemes, spaces or control characters.
fn web_link(url: &str) -> Option<&str> {
    let u = url.trim();
    let ok = (u.starts_with("https://") || u.starts_with("http://"))
        && u.len() > 8
        && u.len() <= 8192
        && !u.chars().any(|c| c.is_whitespace() || c.is_control());
    ok.then_some(u)
}

/// "Send to Spark": open a link in the Spark's browser.
pub async fn open_url(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q, Json(r): Json<OpenReq>) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let Some(url) = web_link(&r.url) else { return err(StatusCode::BAD_REQUEST, "only web links (http or https) can be opened") };
    match tokio::process::Command::new("xdg-open")
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            // Reap asynchronously without tying up an OS thread.
            tokio::spawn(async move {
                let _ = child.wait().await;
            });
            Json(json!({ "ok": true })).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("cannot run xdg-open: {e}")),
    }
}

/// Recent copies on either side, newest first (memory only), plus clipboard pause status.
pub async fn clip_history(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    Json(json!({ "list": crate::clipboard::history(), "pausedSecs": crate::clipboard::paused_secs_left() })).into_response()
}

pub async fn clip_history_clear(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    crate::clipboard::clear_history();
    Json(json!({ "ok": true })).into_response()
}

#[derive(serde::Deserialize)]
pub struct ClipPinReq {
    at: u64,
}

pub async fn clip_pin(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q, Json(r): Json<ClipPinReq>) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let pinned = crate::clipboard::toggle_pin(r.at);
    Json(json!({ "pinned": pinned, "list": crate::clipboard::history() })).into_response()
}

#[derive(serde::Deserialize)]
pub struct ClipPauseReq {
    seconds: u64,
}

pub async fn clip_pause(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q, Json(r): Json<ClipPauseReq>) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    crate::clipboard::pause_for(std::time::Duration::from_secs(r.seconds.min(3600)));
    Json(json!({ "pausedSecs": crate::clipboard::paused_secs_left() })).into_response()
}

/// Copy a PNG image from the remote X11 clipboard.
pub async fn clip_image_get(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let Some(cb) = &app.clipboard else { return err(StatusCode::SERVICE_UNAVAILABLE, "clipboard off") };
    match cb.get_image().await {
        Some(png) => ([(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "no-store")], png).into_response(),
        None => err(StatusCode::NOT_FOUND, "no PNG image on Spark clipboard"),
    }
}

/// Put a PNG image from the browser onto the remote X11 clipboard.
pub async fn clip_image_set(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q, body: axum::body::Bytes) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let Some(cb) = &app.clipboard else { return err(StatusCode::SERVICE_UNAVAILABLE, "clipboard off") };
    if body.len() < 8 || &body[..8] != b"\x89PNG\r\n\x1a\n" {
        return err(StatusCode::BAD_REQUEST, "expected PNG image");
    }
    cb.set_image(body.to_vec()).await;
    Json(json!({ "ok": true })).into_response()
}

#[derive(serde::Deserialize)]
pub struct BrightnessReq {
    brightness: u8,
}

pub async fn monitor_brightness(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q, Json(r): Json<BrightnessReq>) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let a = app.clone();
    match tokio::task::spawn_blocking(move || a.monitor.set_brightness(r.brightness)).await {
        Ok(Ok(b)) => Json(json!({ "brightness": b })).into_response(),
        Ok(Err(e)) => err(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(serde::Deserialize)]
pub struct PowerReq {
    on: bool,
}

pub async fn monitor_power(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q, Json(r): Json<PowerReq>) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let a = app.clone();
    match tokio::task::spawn_blocking(move || a.monitor.set_power(r.on)).await {
        Ok(Ok(())) => Json(json!({ "ok": true, "on": r.on })).into_response(),
        Ok(Err(e)) => err(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// Lightweight status bridge for the Phone Screen (/phone/) so it stays aware of the main Spark's
/// lock state, crash state, recent alerts, and Seedreel jobs.
pub async fn phone_status(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let h = app.hub.clone();
    let locked = tokio::task::spawn_blocking(move || h.is_locked()).await.unwrap_or(false);
    let last_stat = app.hub.coarse_samples().last().cloned();
    Json(json!({
        "locked": locked,
        "crashed": app.crashed.load(std::sync::atomic::Ordering::Relaxed),
        "seedreel": app.seedreel.running().len(),
        "stat": last_stat,
    }))
    .into_response()
}

/// A share that reached the server: the service worker was not running yet. Back to the page.
pub async fn share_fallback() -> Response {
    (StatusCode::SEE_OTHER, [(header::LOCATION, "/#share-lost")]).into_response()
}

/// The monitor and its inputs (DDC/CI). `?fresh=1` reads it again.
pub async fn monitor_get(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let fresh = q.get("fresh").is_some_and(|v| v == "1");
    let a = app.clone();
    match tokio::task::spawn_blocking(move || a.monitor.info(fresh)).await {
        Ok(Ok(info)) => Json(info).into_response(),
        Ok(Err(e)) => err(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(serde::Deserialize)]
pub struct SwitchReq {
    code: u8,
}

/// Show another input on the monitor.
pub async fn monitor_switch(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q, Json(r): Json<SwitchReq>) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let a = app.clone();
    match tokio::task::spawn_blocking(move || a.monitor.switch(r.code)).await {
        Ok(Ok(info)) => Json(info).into_response(),
        Ok(Err(e)) => err(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(serde::Deserialize)]
pub struct LabelsReq {
    labels: std::collections::BTreeMap<String, String>,
}

/// Name the monitor's inputs ("Spark", "PC", "Mac").
pub async fn monitor_labels(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q, Json(r): Json<LabelsReq>) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    match app.monitor.set_labels(r.labels) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, format!("{e:#}")),
    }
}

/// Desktop Doctor's "Restart desktop" button.
pub async fn doctor_restart(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    match app.restart_desktop("asked from the page") {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => err(StatusCode::CONFLICT, format!("{e:#}")),
    }
}

pub async fn lock_post(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q, Json(r): Json<LockReq>) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let res = tokio::task::spawn_blocking(move || if r.lock { guard::lock() } else { guard::unlock() }).await;
    match res {
        Ok(Ok(())) => {
            let locked = tokio::task::spawn_blocking(guard::locked).await.unwrap_or(false);
            app.hub.set_locked(locked);
            app.broadcast(json!({ "t": "lock", "locked": locked }));
            Json(json!({ "locked": locked })).into_response()
        }
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

pub async fn watch_list(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    Json(json!({ "list": app.watcher.list() })).into_response()
}

pub async fn watch_add(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q, Json(r): Json<Region>) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    if r.w < 4 || r.h < 4 {
        return err(StatusCode::BAD_REQUEST, "mark a bigger area");
    }
    Json(app.watcher.add(r)).into_response()
}

pub async fn watch_remove(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q, UrlPath(id): UrlPath<String>) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    app.watcher.remove(&id);
    StatusCode::NO_CONTENT.into_response()
}

pub async fn replay_list(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let (frames, deltas) = app.watcher.replay_with_deltas();
    Json(json!({
        "frames": frames,
        "deltas": deltas,
        "events": app.hub.timeline_events(),
        "stats": app.hub.coarse_samples(),
    }))
    .into_response()
}

pub async fn replay_frame(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q, UrlPath(t): UrlPath<u64>) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    match tokio::fs::read(watch::replay_dir().join(format!("{t}.jpg"))).await {
        Ok(b) => ([(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "private, max-age=86400")], b).into_response(),
        Err(_) => err(StatusCode::NOT_FOUND, "no such frame"),
    }
}

pub async fn replay_clear(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let _ = tokio::task::spawn_blocking(|| watch::prune_replay(0)).await;
    StatusCode::NO_CONTENT.into_response()
}

fn snaps_dir() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/tmp".into()).join(".cache/spark-monitor/snaps")
}

/// A screenshot saved on the Spark, for "Ask Claude about this screen": Spark Deck hands the
/// file to Claude. The last 20 are kept. Served via the shared MIT-SHM pixel hub.
pub async fn snap(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let cap = app.capture.clone();
    let r = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
        let png = cap.grab(None)?.png()?;
        let dir = snaps_dir();
        let path = dir.join(format!("screen-{}.png", crate::alerts::now_ms()));
        crate::persist::atomic_write(&path, &png, 0o644)?;
        let mut old: Vec<PathBuf> = std::fs::read_dir(&dir)?.flatten().map(|e| e.path()).collect();
        old.sort();
        for p in old.iter().rev().skip(20) {
            let _ = std::fs::remove_file(p);
        }
        Ok(path)
    })
    .await;
    match r {
        Ok(Ok(p)) => Json(json!({ "path": p })).into_response(),
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// A small picture of the desktop (Spark Deck's widget). `?w=` width, 120 to 960.
pub async fn thumb(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let w = q.get("w").and_then(|w| w.parse::<usize>().ok()).unwrap_or(480).clamp(120, 960);
    let cap = app.capture.clone();
    let r = tokio::task::spawn_blocking(move || cap.grab(None)?.shrink(w).jpeg(70)).await;
    match r {
        Ok(Ok(jpg)) => ([(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "no-store")], jpg).into_response(),
        Ok(Err(e)) => err(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

pub async fn phone_screen_get(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    Json(json!({ "running": app.phone_screen.running().await, "width": crate::phone::WIDTH, "height": crate::phone::HEIGHT })).into_response()
}

pub async fn phone_screen_stop(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    app.phone_screen.stop().await;
    StatusCode::NO_CONTENT.into_response()
}
