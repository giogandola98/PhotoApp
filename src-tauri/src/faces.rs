//! Riconoscimento volti (opzionale): download dei modelli, analisi in
//! background e comandi per le persone.

use crate::{blocking, e, grid_response, now, with_db, with_reader, AppState, R};
use photocore::db::{FaceInfo, Person};
use photocore::faces::{self, FaceModels};
use photocore::tr;
use photocore::Library;
use serde::Serialize;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State};

/// Chiave nel catalogo: la scelta vale per la libreria.
const ENABLED_KEY: &str = "faces_enabled";
/// Persone senza nome mostrate solo se compaiono in almeno tante foto.
const MIN_PHOTOS_UNNAMED: i64 = 3;

fn models_dir(app: &AppHandle) -> R<PathBuf> {
    Ok(app.path().app_data_dir().map_err(e)?.join("models"))
}

fn enabled(lib: &Library) -> bool {
    lib.reader().meta_get(ENABLED_KEY).ok().flatten().as_deref() == Some("1")
}

#[derive(Serialize)]
pub struct FacesStatus {
    enabled: bool,
    ready: bool,
    running: bool,
    done: i64,
    total: i64,
    models_mb: u32,
}

#[derive(Serialize, Clone)]
struct FacesProgress {
    /// "download" | "scan" | "done" | "error"
    phase: &'static str,
    done: u64,
    total: u64,
    message: Option<String>,
}

#[tauri::command]
pub async fn faces_status(app: AppHandle, state: State<'_, AppState>) -> R<FacesStatus> {
    let lib = state.lib()?;
    let dir = models_dir(&app)?;
    let running = state.faces_running.load(Ordering::SeqCst);
    blocking(move || {
        let (done, total) = lib.reader().faces_progress(faces::ANALYSIS_VERSION)?;
        Ok(FacesStatus {
            enabled: enabled(&lib),
            ready: faces::models_ready(&dir),
            running,
            done,
            total,
            models_mb: faces::MODELS_MB,
        })
    })
    .await
}

/// Attiva o disattiva il riconoscimento. Attivandolo si scaricano i modelli
/// (se mancano) e parte l'analisi; disattivandolo l'analisi si ferma (i
/// volti già trovati restano).
#[tauri::command]
pub async fn faces_enable(app: AppHandle, state: State<'_, AppState>, enabled: bool) -> R<()> {
    let lib = state.lib()?;
    if !enabled {
        state.faces_cancel.store(true, Ordering::SeqCst);
        return with_db(&state, |db| db.meta_set(ENABLED_KEY, "0")).await;
    }
    let dir = models_dir(&app)?;
    let ready = blocking({
        let dir = dir.clone();
        move || Ok(faces::models_ready(&dir))
    })
    .await?;
    if !ready {
        download_models(&app, &dir).await?;
    }
    with_db(&state, |db| db.meta_set(ENABLED_KEY, "1")).await?;
    start_scan(&app, lib);
    Ok(())
}

/// Dimensione massima di un modello scaricato: i modelli veri sono di pochi
/// MB; un server che manda di più (errore o attacco) non riempie la memoria.
const MODEL_MAX_BYTES: u64 = 64 * 1024 * 1024;

async fn download_models(app: &AppHandle, dir: &std::path::Path) -> R<()> {
    use futures_util::StreamExt;
    std::fs::create_dir_all(dir).map_err(e)?;
    let client = reqwest::Client::builder()
        .user_agent("PhotoApp")
        .build()
        .map_err(e)?;
    let mut got_total = 0u64;
    let total_hint = faces::MODELS_MB as u64 * 1_000_000;
    for (name, urls, _) in faces::MODELS {
        let dest = dir.join(name);
        if std::fs::read(&dest).is_ok_and(|b| faces::model_bytes_ok(name, &b)) {
            continue;
        }
        let mut last_err = String::new();
        let mut ok = false;
        for url in urls {
            let resp = match client
                .get(*url)
                .send()
                .await
                .and_then(|r| r.error_for_status())
            {
                Ok(r) => r,
                Err(err) => {
                    last_err = format!("{err}");
                    continue;
                }
            };
            if resp.content_length().is_some_and(|n| n > MODEL_MAX_BYTES) {
                last_err = tr!(ModelTooLarge, name = name);
                continue;
            }
            let mut bytes = Vec::new();
            let mut stream = resp.bytes_stream();
            let base = got_total;
            let mut failed = false;
            while let Some(chunk) = stream.next().await {
                match chunk {
                    Ok(c) => {
                        if (bytes.len() + c.len()) as u64 > MODEL_MAX_BYTES {
                            last_err = tr!(ModelTooLarge, name = name);
                            failed = true;
                            break;
                        }
                        bytes.extend_from_slice(&c);
                        let _ = app.emit(
                            "faces-progress",
                            FacesProgress {
                                phase: "download",
                                done: base + bytes.len() as u64,
                                total: total_hint,
                                message: None,
                            },
                        );
                    }
                    Err(err) => {
                        last_err = format!("{err}");
                        failed = true;
                        break;
                    }
                }
            }
            if failed {
                continue;
            }
            if !faces::model_bytes_ok(name, &bytes) {
                last_err = tr!(DownloadInvalid, name = name);
                continue;
            }
            let tmp = dest.with_extension("part");
            std::fs::write(&tmp, &bytes).map_err(e)?;
            std::fs::rename(&tmp, &dest).map_err(e)?;
            got_total = base + bytes.len() as u64;
            ok = true;
            break;
        }
        if !ok {
            return Err(tr!(ModelDownloadFailed, err = last_err));
        }
    }
    Ok(())
}

/// Avvia l'analisi in background se il riconoscimento è attivo e non è già in corso.
/// Mai su una libreria in chiusura (ripristino, cambio di libreria): la
/// terrebbe occupata e la chiusura aspetterebbe la fine dell'analisi.
pub fn start_scan(app: &AppHandle, lib: Arc<Library>) {
    let state = app.state::<AppState>();
    if lib.is_closed() || !enabled(&lib) || state.faces_running.swap(true, Ordering::SeqCst) {
        return;
    }
    state.faces_cancel.store(false, Ordering::SeqCst);
    let app = app.clone();
    std::thread::spawn(move || {
        let state = app.state::<AppState>();
        let r = (|| -> anyhow::Result<()> {
            let dir = app.path().app_data_dir()?.join("models");
            anyhow::ensure!(faces::models_ready(&dir), tr!(FaceModelsMissing));
            let models = {
                let mut slot = state.faces_models.lock().unwrap_or_else(|p| p.into_inner());
                match slot.as_ref() {
                    Some(m) => m.clone(),
                    None => {
                        let m = Arc::new(FaceModels::load(&dir)?);
                        *slot = Some(m.clone());
                        m
                    }
                }
            };
            let mut last = std::time::Instant::now() - std::time::Duration::from_secs(1);
            lib.scan_faces(&models, &state.faces_cancel, &mut |done, total| {
                if last.elapsed().as_millis() >= 500 {
                    last = std::time::Instant::now();
                    let _ = app.emit(
                        "faces-progress",
                        FacesProgress {
                            phase: "scan",
                            done: done as u64,
                            total: total as u64,
                            message: None,
                        },
                    );
                }
            })
        })();
        state.faces_running.store(false, Ordering::SeqCst);
        let msg = r.err().map(|err| format!("{err:#}"));
        let phase = if msg.is_some() { "error" } else { "done" };
        let _ = app.emit(
            "faces-progress",
            FacesProgress {
                phase,
                done: 0,
                total: 0,
                message: msg,
            },
        );
        // Nel frattempo è stata aperta un'altra libreria (l'analisi di questa
        // non si era fermata in tempo, e la nuova non è potuta partire):
        // si riparte su quella.
        // Non durante un cambio di libreria o un ripristino: ci pensa chi
        // apre la libreria nuova, e ripartire qui terrebbe occupata la chiusura.
        if let Some(cur) = state.lib_opt() {
            if !Arc::ptr_eq(&cur, &lib) && !state.switching.load(Ordering::SeqCst) {
                start_scan(&app, cur);
            }
        }
    });
}

#[tauri::command]
pub async fn persons(state: State<'_, AppState>) -> R<Vec<Person>> {
    with_reader(&state, |db| db.persons(MIN_PHOTOS_UNNAMED)).await
}

/// Foto di una persona, nella stessa forma binaria della griglia.
#[tauri::command]
pub async fn person_grid(state: State<'_, AppState>, id: i64) -> R<tauri::ipc::Response> {
    with_reader(&state, move |db| {
        grid_response(db.grid(photocore::db::Filter::Person(id)))
    })
    .await
}

/// Dà un nome; se esiste già una persona con quel nome le unisce.
/// Restituisce l'id della persona risultante.
#[tauri::command]
pub async fn name_person(state: State<'_, AppState>, id: i64, name: Option<String>) -> R<i64> {
    with_db(&state, move |db| db.name_person(id, name.as_deref())).await
}

#[tauri::command]
pub async fn merge_persons(state: State<'_, AppState>, from: i64, into: i64) -> R<()> {
    with_db(&state, move |db| db.merge_persons(from, into)).await
}

#[tauri::command]
pub async fn hide_person(state: State<'_, AppState>, id: i64, hidden: bool) -> R<()> {
    with_db(&state, move |db| db.set_person_hidden(id, hidden)).await
}

/// "Non è questa persona" per più foto insieme.
#[tauri::command]
pub async fn remove_from_person(
    state: State<'_, AppState>,
    person: i64,
    assets: Vec<i64>,
) -> R<()> {
    with_db(&state, move |db| {
        db.remove_from_person(person, &assets).map(|_| ())
    })
    .await
}

#[tauri::command]
pub async fn asset_faces(state: State<'_, AppState>, id: i64) -> R<Vec<FaceInfo>> {
    with_reader(&state, move |db| db.asset_faces(id)).await
}

/// Corregge un volto: lo assegna a una persona (per id o per nome, creandola)
/// oppure lo toglie dalla sua persona (entrambi assenti).
#[tauri::command]
pub async fn set_face_person(
    state: State<'_, AppState>,
    face: i64,
    person: Option<i64>,
    name: Option<String>,
) -> R<()> {
    with_db(&state, move |db| {
        let person = match (
            person,
            name.as_deref().map(str::trim).filter(|n| !n.is_empty()),
        ) {
            (Some(p), _) => Some(p),
            (None, Some(n)) => Some(db.person_by_name(n, now())?),
            (None, None) => None,
        };
        db.set_face_person(face, person)
    })
    .await
}
