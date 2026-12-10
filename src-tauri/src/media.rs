//! Protocollo `media://` per servire miniature, anteprime e originali al webview
//! senza passare dall'IPC (niente base64, caching del browser, Range per i video).
//!
//! - `media://localhost/thumb/<id>`  miniatura JPEG (generata al volo se manca)
//! - `media://localhost/view/<id>`   immagine da mostrare a schermo intero
//! - `media://localhost/video/<id>`  video originale, con supporto Range
//! - `media://localhost/face/<id>`   ritaglio quadrato di un volto

use crate::AppState;
use std::io::{Read, Seek, SeekFrom};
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
    let mut b = Response::builder()
        .header(header::CONTENT_TYPE, content_type)
        // Necessario perché WebGL (editor) possa leggere i pixel.
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*");
    if cache {
        b = b.header(header::CACHE_CONTROL, "max-age=31536000, immutable");
    }
    b.body(body).unwrap()
}

pub fn handle(app: &AppHandle, req: &Request<Vec<u8>>) -> Response<Vec<u8>> {
    // Un panic in una richiesta (file strano, decoder) non deve chiudere l'app.
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle_inner(app, req))) {
        Ok(Ok(r)) => r,
        Ok(Err(err)) => status(StatusCode::INTERNAL_SERVER_ERROR, &format!("{err:#}")),
        Err(_) => status(StatusCode::INTERNAL_SERVER_ERROR, "errore interno"),
    }
}

fn handle_inner(app: &AppHandle, req: &Request<Vec<u8>>) -> anyhow::Result<Response<Vec<u8>>> {
    let path = req.uri().path().trim_start_matches('/');
    let mut parts = path.split('/');
    let (Some(kind), Some(id)) = (parts.next(), parts.next().and_then(|s| s.parse::<i64>().ok())) else {
        return Ok(status(StatusCode::BAD_REQUEST, "richiesta non valida"));
    };
    let lib = match app.state::<AppState>().lib() {
        Ok(l) => l,
        Err(m) => return Ok(status(StatusCode::NOT_FOUND, &m)),
    };

    match kind {
        "thumb" => {
            let small = req.uri().query().is_some_and(|q| q.split('&').any(|kv| kv == "s=1"));
            let p = if small { lib.thumbnail_small(id)? } else { lib.thumbnail(id)? };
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
            let a = lib.asset(id)?;
            let m = lib.materialize(&a.hash, &a.ext)?;
            serve_range(&m.path, mime(&a.ext), req)
        }
        _ => Ok(status(StatusCode::NOT_FOUND, "sconosciuto")),
    }
}

/// Risponde a richieste HTTP Range: indispensabile per far scorrere i video.
fn serve_range(path: &std::path::Path, content_type: &str, req: &Request<Vec<u8>>) -> anyhow::Result<Response<Vec<u8>>> {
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
            let start: u64 = if a.is_empty() { len.saturating_sub(b.parse().ok()?) } else { a.parse().ok()? };
            let end: u64 = if a.is_empty() || b.is_empty() { len - 1 } else { b.parse().ok()? };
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
        None => (0, len.saturating_sub(1).min(MAX_CHUNK - 1)),
    };
    f.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; (end - start + 1) as usize];
    f.read_exact(&mut buf)?;
    Ok(Response::builder()
        .status(StatusCode::PARTIAL_CONTENT)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"))
        .header(header::CONTENT_LENGTH, buf.len().to_string())
        .body(buf)?)
}
