//! Address search for "Add location": the text typed by the user goes to
//! Nominatim (OpenStreetMap), only when they press Search. The request starts
//! here and not from the webview, so the CSP stays strict.
//! Nominatim usage policy: at most one request per second, a User-Agent that
//! identifies the app, no search on every keystroke.

use crate::{e, R};
use photocore::tr;
use serde::Serialize;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const ENDPOINT: &str = "https://nominatim.openstreetmap.org/search";
/// Largest accepted response (5 results fit in a few KB).
const MAX_BODY: usize = 256 * 1024;
const MAX_QUERY: usize = 200;
/// Beyond this queue, searches are refused instead of piling up.
const MAX_WAIT: Duration = Duration::from_secs(5);

/// Last request sent: at least one second passes between two requests.
static LAST: Mutex<Option<Instant>> = Mutex::new(None);

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Place {
    pub name: String,
    pub lat: f64,
    pub lon: f64,
}

/// Valid results from the Nominatim JSON response (`format=jsonv2`).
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

/// Addresses or places matching `query` (at most 5).
#[tauri::command]
pub async fn geocode(query: String) -> R<Vec<Place>> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    let q: String = q.chars().take(MAX_QUERY).collect();
    // One request at a time, one second apart.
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
            // No redirects and HTTPS only: the request goes nowhere else.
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
            {"lat":"999","lon":"12","display_name":"out of range"},
            {"lat":"x","lon":"12","display_name":"not a number"},
            {"lon":"12","display_name":"no lat"}
        ]"#;
        let p = parse(body).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].name, "Colosseo, Roma");
        assert!((p[0].lat - 41.8902).abs() < 1e-9);
        assert!(parse(b"{}").is_err());
        // "Special" non-numeric coordinates and long names.
        let long = "x".repeat(400);
        let body = format!(
            r#"[{{"lat":"NaN","lon":"1","display_name":"a"}},{{"lat":"inf","lon":"1","display_name":"b"}},{{"lat":"1","lon":"2","display_name":"{long}"}}]"#
        );
        let p = parse(body.as_bytes()).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].name.chars().count(), 300);
    }
}
