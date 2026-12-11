//! Protocollo `media://` per servire miniature, anteprime e originali al webview
//! senza passare dall'IPC (niente base64, caching del browser, Range per i video).
//!
//! - `media://localhost/thumb/<id>`  miniatura JPEG (generata al volo se manca)
//! - `media://localhost/view/<id>`   immagine da mostrare a schermo intero
//! - `media://localhost/video/<id>`  video originale, con supporto Range
//! - `media://localhost/face/<id>`   ritaglio quadrato di un volto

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

/// Origini dell'app (produzione su macOS/Linux e Windows): solo queste
/// possono leggere i pixel delle immagini (WebGL nell'editor). Pagine di
/// altre origini (un link aperto per errore nel webview) no.
#[cfg(not(debug_assertions))]
const APP_ORIGINS: &[&str] = &[
    "tauri://localhost",
    "http://tauri.localhost",
    "https://tauri.localhost",
];
/// In sviluppo anche il server di Vite (mai nelle build pubblicate: un
/// qualsiasi programma in ascolto sulla porta 1420 leggerebbe le foto).
#[cfg(debug_assertions)]
const APP_ORIGINS: &[&str] = &[
    "tauri://localhost",
    "http://tauri.localhost",
    "https://tauri.localhost",
    "http://localhost:1420",
];

/// `Access-Control-Allow-Origin` da rimandare per l'origine della richiesta.
fn allowed_origin(req: &Request<Vec<u8>>) -> Option<header::HeaderValue> {
    let o = req.headers().get(header::ORIGIN)?;
    APP_ORIGINS
        .iter()
        .any(|a| o.as_bytes() == a.as_bytes())
        .then(|| o.clone())
}

pub fn handle(app: &AppHandle, req: &Request<Vec<u8>>) -> Response<Vec<u8>> {
    // Un panic in una richiesta (file strano, decoder) non deve chiudere l'app.
    let mut r =
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle_inner(app, req))) {
            Ok(Ok(r)) => r,
            Ok(Err(err)) => status(StatusCode::INTERNAL_SERVER_ERROR, &format!("{err:#}")),
            Err(_) => status(StatusCode::INTERNAL_SERVER_ERROR, tr!(InternalError)),
        };
    // La risposta cambia con l'origine: la cache del webview non deve
    // riusare quella senza permesso per una richiesta che lo chiede.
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
            // La versione modificata, se c'è (render di Apple Foto).
            let (hash, ext) = lib.playback(id)?;
            let m = lib.materialize(&hash, &ext)?;
            serve_range(&m.path, mime(&ext), req)
        }
        _ => Ok(status(StatusCode::NOT_FOUND, tr!(UnknownResource))),
    }
}

/// Risponde a richieste HTTP Range: indispensabile per far scorrere i video.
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
        // Senza Range si risponde 200 con il file intero (un 206 non
        // richiesto confonde alcuni lettori). I webview chiedono comunque
        // i video a pezzi.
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

/// Lavoro in coda per il protocollo media.
type Job = Box<dyn FnOnce() + Send>;

struct Lifo {
    jobs: Mutex<Vec<Job>>,
    ready: Condvar,
}

/// Esegue una richiesta media su un gruppo dedicato di thread, servendo per
/// prime le richieste più recenti (pila, non coda): dopo uno scorrimento o
/// uno zoom le miniature ora visibili non aspettano quelle già passate,
/// che il webview nel frattempo non mostra più. Pool dedicato: le
/// miniature restano reattive anche durante un import o un'analisi.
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
                    // Un panic non deve uccidere il thread (handle ha già il suo
                    // catch_unwind, questo è per sicurezza).
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).is_err() {
                        eprintln!("panic nel protocollo media");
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
        // Il server di sviluppo solo nelle build di debug.
        assert_eq!(
            allowed_origin(&req(Some("http://localhost:1420"))).is_some(),
            cfg!(debug_assertions)
        );

        assert!(allowed_origin(&req(None)).is_none());
    }
}
