//! `media://` protocol to serve thumbnails, previews and originals to the
//! webview without going through IPC (no base64, browser caching, Range for
//! videos).
//!
//! - `media://localhost/thumb/<id>`  JPEG thumbnail (generated on the fly if missing)
//! - `media://localhost/view/<id>`   image to show full screen
//! - `media://localhost/video/<id>`  original video, with Range support
//! - `media://localhost/face/<id>`   square crop of a face

use crate::AppState;
use photocore::tr;
use std::io::{Read, Seek, SeekFrom};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use tauri::http::{header, Request, Response, StatusCode};
use tauri::{AppHandle, Manager};

fn mime(ext: &str) -> &'static str {
    match ext {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "mov" => "video/quicktime",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        _ => "application/octet-stream",
    }
}

fn status(code: StatusCode, msg: &str) -> Response<Vec<u8>> {
    Response::builder()
        .status(code)
        .header(header::CONTENT_TYPE, "text/plain")
        .body(msg.as_bytes().to_vec())
        .unwrap()
}

fn ok(body: Vec<u8>, content_type: &str, cache: bool) -> Response<Vec<u8>> {
    let mut b = Response::builder().header(header::CONTENT_TYPE, content_type);
    if cache {
        b = b.header(header::CACHE_CONTROL, "max-age=31536000, immutable");
    }
    b.body(body).unwrap()
}

/// App origins (production on macOS/Linux and Windows): only these can read
/// image pixels (WebGL in the editor). Pages from other origins (a link
/// opened by mistake in the webview) cannot.
#[cfg(not(debug_assertions))]
const APP_ORIGINS: &[&str] = &[
    "tauri://localhost",
    "http://tauri.localhost",
    "https://tauri.localhost",
];
/// In development, the Vite server too (never in published builds: any
/// program listening on port 1420 would read the photos).
#[cfg(debug_assertions)]
const APP_ORIGINS: &[&str] = &[
    "tauri://localhost",
    "http://tauri.localhost",
    "https://tauri.localhost",
    "http://localhost:1420",
];

/// `Access-Control-Allow-Origin` to send back for the request's origin.
fn allowed_origin(req: &Request<Vec<u8>>) -> Option<header::HeaderValue> {
    let o = req.headers().get(header::ORIGIN)?;
    APP_ORIGINS
        .iter()
        .any(|a| o.as_bytes() == a.as_bytes())
        .then(|| o.clone())
}

pub fn handle(app: &AppHandle, req: &Request<Vec<u8>>) -> Response<Vec<u8>> {
    // A panic in a request (odd file, decoder) must not close the app.
    let mut r =
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle_inner(app, req))) {
            Ok(Ok(r)) => r,
            Ok(Err(err)) => status(StatusCode::INTERNAL_SERVER_ERROR, &format!("{err:#}")),
            Err(_) => status(StatusCode::INTERNAL_SERVER_ERROR, tr!(InternalError)),
        };
    // The response varies with the origin: the webview cache must not reuse
    // the one without permission for a request that asks for it.
    r.headers_mut()
        .insert(header::VARY, header::HeaderValue::from_static("Origin"));
    if let Some(o) = allowed_origin(req) {
        r.headers_mut()
            .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, o);
    }
    r
}

fn handle_inner(app: &AppHandle, req: &Request<Vec<u8>>) -> anyhow::Result<Response<Vec<u8>>> {
    let path = req.uri().path().trim_start_matches('/');
    let mut parts = path.split('/');
    let (Some(kind), Some(id)) = (
        parts.next(),
        parts.next().and_then(|s| s.parse::<i64>().ok()),
    ) else {
        return Ok(status(StatusCode::BAD_REQUEST, tr!(BadRequest)));
    };
    let lib = match app.state::<AppState>().lib() {
        Ok(l) => l,
        Err(m) => return Ok(status(StatusCode::NOT_FOUND, &m)),
    };

    match kind {
        "thumb" => {
            let small = req
                .uri()
                .query()
                .is_some_and(|q| q.split('&').any(|kv| kv == "s=1"));
            let p = if small {
                lib.thumbnail_small(id)?
            } else {
                lib.thumbnail(id)?
            };
            Ok(ok(std::fs::read(p)?, "image/jpeg", true))
        }
        "view" => {
            if let Some(p) = lib.preview(id)? {
                return Ok(ok(std::fs::read(p)?, "image/jpeg", true));
            }
            let (bytes, ext) = lib.display_bytes(id)?;
            Ok(ok(bytes, mime(&ext), true))
        }
        "face" => Ok(ok(std::fs::read(lib.face_image(id)?)?, "image/jpeg", true)),
        "video" => {
            // The edited version, if any (Apple Photos render).
            let (hash, ext) = lib.playback(id)?;
            let m = lib.materialize(&hash, &ext)?;
            serve_range(&m.path, mime(&ext), req)
        }
        _ => Ok(status(StatusCode::NOT_FOUND, tr!(UnknownResource))),
    }
}

/// Answers HTTP Range requests: required for seeking in videos.
fn serve_range(
    path: &std::path::Path,
    content_type: &str,
    req: &Request<Vec<u8>>,
) -> anyhow::Result<Response<Vec<u8>>> {
    const MAX_CHUNK: u64 = 4 * 1024 * 1024;
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    if len == 0 {
        return Ok(ok(vec![], content_type, false));
    }
    let range = req
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("bytes="))
        .and_then(|v| {
            let (a, b) = v.split_once('-')?;
            let start: u64 = if a.is_empty() {
                len.saturating_sub(b.parse().ok()?)
            } else {
                a.parse().ok()?
            };
            let end: u64 = if a.is_empty() || b.is_empty() {
                len - 1
            } else {
                b.parse().ok()?
            };
            if !a.is_empty() && !b.is_empty() && end < start {
                return None;
            }
            Some((start, end.min(len.saturating_sub(1))))
        });

    let (start, end) = match range {
        Some((s, e)) if s <= e && s < len => (s, e.min(s + MAX_CHUNK - 1)),
        Some(_) => {
            return Ok(Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                .body(vec![])?)
        }
        // Without Range, answer 200 with the whole file (an unrequested 206
        // confuses some players). Webviews request videos in chunks anyway.
        None => {
            let mut buf = Vec::with_capacity(len as usize);
            f.read_to_end(&mut buf)?;
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CONTENT_LENGTH, buf.len().to_string())
                .body(buf)?);
        }
    };
    f.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; (end - start + 1) as usize];
    f.read_exact(&mut buf)?;
    Ok(Response::builder()
        .status(StatusCode::PARTIAL_CONTENT)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"))
        .header(header::CONTENT_LENGTH, buf.len().to_string())
        .body(buf)?)
}

/// Queued job for the media protocol.
type Job = Box<dyn FnOnce() + Send>;

struct Lifo {
    jobs: Mutex<Vec<Job>>,
    ready: Condvar,
}

/// Runs a media request on a dedicated thread pool, serving the most recent
/// requests first (stack, not queue): after a scroll or a zoom, the
/// thumbnails now visible do not wait for those already scrolled past, which
/// the webview no longer shows. Dedicated pool: thumbnails stay responsive
/// even during an import or an analysis.
pub fn submit(job: impl FnOnce() + Send + 'static) {
    static POOL: OnceLock<Arc<Lifo>> = OnceLock::new();
    let pool = POOL.get_or_init(|| {
        let lifo = Arc::new(Lifo {
            jobs: Mutex::new(Vec::new()),
            ready: Condvar::new(),
        });
        let n = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 6);
        for i in 0..n {
            let l = lifo.clone();
            let _ = std::thread::Builder::new()
                .name(format!("media-{i}"))
                .spawn(move || loop {
                    let job = {
                        let mut jobs = l.jobs.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(j) = jobs.pop() {
                                break j;
                            }
                            jobs = l.ready.wait(jobs).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    // A panic must not kill the thread (handle already has its
                    // own catch_unwind, this one is a safety net).
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).is_err() {
                        eprintln!("panic in the media protocol");
                    }
                });
        }
        lifo
    });
    pool.jobs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(Box::new(job));
    pool.ready.notify_one();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(origin: Option<&str>) -> Request<Vec<u8>> {
        let mut b = Request::builder().uri("http://media.localhost/thumb/1");
        if let Some(o) = origin {
            b = b.header(header::ORIGIN, o);
        }
        b.body(vec![]).unwrap()
    }

    #[test]
    fn only_app_origins_can_read_pixels() {
        for o in APP_ORIGINS {
            assert_eq!(allowed_origin(&req(Some(o))).unwrap(), *o);
        }
        assert!(allowed_origin(&req(Some("https://example.com"))).is_none());
        assert!(allowed_origin(&req(Some("null"))).is_none());
        // The dev server only in debug builds.
        assert_eq!(
            allowed_origin(&req(Some("http://localhost:1420"))).is_some(),
            cfg!(debug_assertions)
        );

        assert!(allowed_origin(&req(None)).is_none());
    }
}
