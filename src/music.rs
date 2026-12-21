//! Single-track playback. Only the original audio is available via a range ticket.
//! Metadata, cover extraction and decoder fallback require normal authentication.
use crate::{App, web};
use axum::{
    body::Body,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt},
    process::Command,
};

type Params = Query<HashMap<String, String>>;
type Reply = Result<Response, StatusCode>;

pub fn mime(name: &str) -> Option<&'static str> {
    Some(
        match name.rsplit_once('.')?.1.to_ascii_lowercase().as_str() {
            "mp3" => "audio/mpeg",
            "flac" => "audio/flac",
            "wav" => "audio/wav",
            "aac" => "audio/aac",
            "m4a" => "audio/mp4",
            "ogg" | "oga" | "opus" => "audio/ogg",
            _ => return None,
        },
    )
}

async fn open(name: &str) -> Result<File, StatusCode> {
    if web::safe_name(name).as_deref() != Some(name)
        || name.starts_with('.')
        || mime(name).is_none()
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let f = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(web::downloads_dir().join(name))
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    if !f.metadata().await.is_ok_and(|m| m.is_file()) {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(f)
}

// Inclusive byte range. Safari probes the first two bytes before requesting audio.
fn range(value: &str, size: u64) -> Option<(u64, u64)> {
    let last = size.checked_sub(1)?;
    let (a, b) = value.strip_prefix("bytes=")?.split_once('-')?;
    let (start, end) = if a.is_empty() {
        (size.saturating_sub(b.parse().ok()?), last)
    } else {
        (
            a.parse().ok()?,
            if b.is_empty() {
                last
            } else {
                last.min(b.parse().ok()?)
            },
        )
    };
    (start <= end).then_some((start, end))
}

pub async fn stream(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Params) -> Reply {
    let name = q
        .get("ticket")
        .and_then(|t| app.auth.music_name(t))
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if !app.tailnet.allowed(&headers).await {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let mut file = open(&name).await?;
    let size = file
        .metadata()
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?
        .len();
    let mut res = Response::builder()
        .header(header::CONTENT_TYPE, mime(&name).unwrap())
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(header::ACCEPT_RANGES, "bytes");
    let mut len = size;
    if let Some(raw) = headers.get(header::RANGE) {
        let Some((start, end)) = raw.to_str().ok().and_then(|s| range(s, size)) else {
            return Ok((
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_RANGE, format!("bytes */{size}"))],
            )
                .into_response());
        };
        file.seek(std::io::SeekFrom::Start(start))
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        len = end - start + 1;
        res = res
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
    }
    res.header(header::CONTENT_LENGTH, len)
        .body(Body::from_stream(web::tokio_stream_from_file(
            file.take(len),
        )))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

pub async fn info(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Params) -> Reply {
    if !web::authorized(&app, &headers, &q).await {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let file = open(q.get("name").ok_or(StatusCode::BAD_REQUEST)?).await?;
    let kind = q.get("kind").map(String::as_str).unwrap_or("tags");
    let (tool, args, content, limit, seconds): (_, &[&str], _, u64, _) = match kind {
        "tags" => (
            "ffprobe",
            &[
                "-show_entries",
                "format_tags=title,artist,album:stream_tags=title,artist,album:stream_disposition=attached_pic",
                "-of",
                "json",
            ],
            "application/json",
            65536,
            5,
        ),
        "cover" => (
            "ffmpeg",
            &[
                "-map",
                "0:v:0",
                "-frames:v",
                "1",
                "-vf",
                "scale=320:320:force_original_aspect_ratio=decrease",
                "-f",
                "image2pipe",
                "-c:v",
                "mjpeg",
                "pipe:1",
            ],
            "image/jpeg",
            1024 * 1024,
            8,
        ),
        "fallback" => (
            "ffmpeg",
            &[
                "-map",
                "0:a:0",
                "-vn",
                "-c:a",
                "libmp3lame",
                "-b:a",
                "192k",
                "-f",
                "mp3",
                "pipe:1",
            ],
            "audio/mpeg",
            64 * 1024 * 1024,
            120,
        ),
        _ => return Err(StatusCode::BAD_REQUEST),
    };
    static JOBS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let _permit = JOBS
        .try_acquire()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    // Pass the already-open regular file as seekable stdin. Exclude playlists and network inputs.
    let mut child = Command::new(tool)
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            "mp3,flac,wav,aac,mov,ogg",
            "-i",
            "/proc/self/fd/0",
        ])
        .args(args)
        .stdin(file.into_std().await)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let mut output = Vec::new();
    let result = tokio::time::timeout(Duration::from_secs(seconds), async {
        child
            .stdout
            .take()
            .unwrap()
            .take(limit + 1)
            .read_to_end(&mut output)
            .await?;
        child.wait().await
    })
    .await;
    if output.len() as u64 > limit {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    if !matches!(result, Ok(Ok(s)) if s.success()) || output.is_empty() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    Ok((
        [
            (header::CONTENT_TYPE, content),
            (header::CACHE_CONTROL, "no-store"),
        ],
        output,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn track_ranges() {
        assert_eq!(range("bytes=0-1", 100), Some((0, 1)));
        assert_eq!(range("bytes=3-", 100), Some((3, 99)));
        assert_eq!(range("bytes=-8", 100), Some((92, 99)));
        assert_eq!(range("bytes=1-123", 100), Some((1, 99)));
        for bad in ["bytes=100-", "bytes=5-2", "bytes=0-1,3-4", "bytes=-0"] {
            assert_eq!(range(bad, 100), None);
        }
        assert_eq!(range("bytes=0-", 0), None);
    }
}
