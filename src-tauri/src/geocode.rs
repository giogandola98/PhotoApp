//! Ricerca di un indirizzo per "Aggiungi posizione": il testo scritto
//! dall'utente va a Nominatim (OpenStreetMap), solo quando preme Cerca. La
//! richiesta parte da qui e non dal webview, così la CSP resta stretta.
//! Regole d'uso di Nominatim: al massimo una richiesta al secondo, un
//! User-Agent che identifica l'app, niente ricerche a ogni tasto premuto.

use crate::{e, R};
use photocore::tr;
use serde::Serialize;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const ENDPOINT: &str = "https://nominatim.openstreetmap.org/search";
/// Risposta massima accettata (5 risultati stanno in pochi KB).
const MAX_BODY: usize = 256 * 1024;
const MAX_QUERY: usize = 200;
/// Oltre questa coda le ricerche si rifiutano invece di accumularsi.
const MAX_WAIT: Duration = Duration::from_secs(5);

/// Ultima richiesta inviata: tra due richieste passa almeno un secondo.
static LAST: Mutex<Option<Instant>> = Mutex::new(None);

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Place {
    pub name: String,
    pub lat: f64,
    pub lon: f64,
}

/// Risultati validi dalla risposta JSON di Nominatim (`format=jsonv2`).
fn parse(body: &[u8]) -> anyhow::Result<Vec<Place>> {
    let v: Vec<serde_json::Value> = serde_json::from_slice(body)?;
    Ok(v.iter()
        .filter_map(|p| {
            let lat: f64 = p.get("lat")?.as_str()?.parse().ok()?;
            let lon: f64 = p.get("lon")?.as_str()?.parse().ok()?;
            let ok = (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon);
            let name = p.get("display_name")?.as_str()?.chars().take(300).collect();
            ok.then_some(Place { name, lat, lon })
        })
        .collect())
}

/// Indirizzi o luoghi che corrispondono a `query` (al massimo 5).
#[tauri::command]
pub async fn geocode(query: String) -> R<Vec<Place>> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    let q: String = q.chars().take(MAX_QUERY).collect();
    // Una richiesta alla volta, distanziate di un secondo.
    let wait = {
        let mut last = LAST.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        let next = last.map_or(now, |t| (t + Duration::from_secs(1)).max(now));
        if next - now > MAX_WAIT {
            return Err(tr!(GeocodeBusy).to_string());
        }
        *last = Some(next);
        next - now
    };
    if !wait.is_zero() {
        let _ = tauri::async_runtime::spawn_blocking(move || std::thread::sleep(wait)).await;
    }
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    let client = match CLIENT.get() {
        Some(c) => c,
        None => {
            // Niente redirect e solo HTTPS: la richiesta non va altrove.
            let c = reqwest::Client::builder()
                .user_agent(concat!("PhotoApp/", env!("CARGO_PKG_VERSION")))
                .timeout(Duration::from_secs(15))
                .redirect(reqwest::redirect::Policy::none())
                .https_only(true)
                .build()
                .map_err(e)?;
            CLIENT.get_or_init(|| c)
        }
    };
    let lang = photocore::i18n::lang().code();
    let url = tauri::Url::parse_with_params(
        ENDPOINT,
        &[
            ("q", q.as_str()),
            ("format", "jsonv2"),
            ("limit", "5"),
            ("accept-language", lang),
        ],
    )
    .map_err(e)?;
    let mut resp = client
        .get(url)
        .send()
        .await
        .map_err(|x| e(x.without_url()))?
        .error_for_status()
        .map_err(|x| e(x.without_url()))?;
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|x| e(x.without_url()))? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_BODY {
            return Err(tr!(GeocodeBadAnswer).to_string());
        }
    }
    parse(&body).map_err(|_| tr!(GeocodeBadAnswer).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_valid_places() {
        let body = br#"[
            {"lat":"41.8902","lon":"12.4922","display_name":"Colosseo, Roma"},
            {"lat":"999","lon":"12","display_name":"fuori scala"},
            {"lat":"x","lon":"12","display_name":"non numero"},
            {"lon":"12","display_name":"senza lat"}
        ]"#;
        let p = parse(body).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].name, "Colosseo, Roma");
        assert!((p[0].lat - 41.8902).abs() < 1e-9);
        assert!(parse(b"{}").is_err());
        // Coordinate non numeriche "speciali" e nomi lunghi.
        let long = "x".repeat(400);
        let body = format!(
            r#"[{{"lat":"NaN","lon":"1","display_name":"a"}},{{"lat":"inf","lon":"1","display_name":"b"}},{{"lat":"1","lon":"2","display_name":"{long}"}}]"#
        );
        let p = parse(body.as_bytes()).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].name.chars().count(), 300);
    }
}
