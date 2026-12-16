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
    body::Body,
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use serde_json::json;
use tokio::io::AsyncWriteExt;
use x11rb::{
    connection::Connection,
    protocol::xproto::{ConnectionExt as _, ImageFormat},
};

use crate::App;

type Q = Query<HashMap<String, String>>;

fn err(code: StatusCode, msg: impl std::fmt::Display) -> Response {
    (code, msg.to_string()).into_response()
}

/// Token from the X-Token header (fetch) or ?token= (plain links); see `App::check_access`.
async fn authorized(app: &App, headers: &HeaderMap, q: &HashMap<String, String>) -> bool {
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
fn safe_name(name: &str) -> Option<String> {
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
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    let Some(name) = q.get("name").and_then(|n| safe_name(n)) else {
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
fn tokio_stream_from_file(file: tokio::fs::File) -> impl futures_util::Stream<Item = std::io::Result<Vec<u8>>> {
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

/// A lossless PNG of the remote screen.
pub async fn screenshot(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Q) -> Response {
    if !authorized(&app, &headers, &q).await {
        return err(StatusCode::UNAUTHORIZED, "bad token");
    }
    match tokio::task::spawn_blocking(grab_png).await {
        Ok(Ok(png)) => {
            ([(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "no-store")], png).into_response()
        }
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

fn grab_png() -> Result<Vec<u8>> {
    let (conn, screen) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen].root;
    let g = conn.get_geometry(root)?.reply()?;
    let img = conn.get_image(ImageFormat::Z_PIXMAP, root, 0, 0, g.width, g.height, !0)?.reply()?;
    let (w, h) = (g.width as usize, g.height as usize);
    if img.data.len() < w * h * 4 {
        anyhow::bail!("unexpected image format");
    }
    let mut rgb = Vec::with_capacity(w * h * 3);
    for px in img.data.chunks_exact(4).take(w * h) {
        rgb.extend_from_slice(&[px[2], px[1], px[0]]);
    }
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, w as u32, h as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Fast);
    enc.write_header()?.write_image_data(&rgb)?;
    Ok(out)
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
// Minimal service worker: makes the page installable. Everything is live, so
// nothing is cached.
self.addEventListener('install', () => self.skipWaiting());
self.addEventListener('activate', (e) => e.waitUntil(self.clients.claim()));
self.addEventListener('fetch', () => {});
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
        "icons": [
            { "src": "/icon-192.png", "sizes": "192x192", "type": "image/png" },
            { "src": "/icon-512.png", "sizes": "512x512", "type": "image/png" },
            { "src": "/icon.svg", "sizes": "any", "type": "image/svg+xml" }
        ]
    })
    .to_string()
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
    match app.alerts.send("spark-monitor test", "Alerts from the Spark reach this phone.", 3, &["bell"], Some(app.port)).await {
        Ok(()) => axum::Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => err(StatusCode::BAD_GATEWAY, format!("{e:#}")),
    }
}
