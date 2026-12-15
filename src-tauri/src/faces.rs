//! Face recognition (optional): model download, background analysis and
//! commands for people.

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

/// Key in the catalog: the choice applies to the library.
const ENABLED_KEY: &str = "faces_enabled";
/// Unnamed people shown only if they appear in at least this many photos.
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

/// Turns recognition on or off. Turning it on downloads the models (if
/// missing) and starts the analysis; turning it off stops the analysis (faces
/// already found stay).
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

/// Maximum size of a downloaded model: the real models are a few MB; a
/// server sending more (error or attack) does not fill memory.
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

/// Starts the background analysis if recognition is on and not already running.
/// Never on a library being closed (restore, library switch): it would keep it
/// busy and the close would wait for the analysis to end.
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
            // `None`: the first event goes out at once. (Subtracting from
            // `Instant::now()` can panic on a freshly booted machine.)
            let mut last: Option<std::time::Instant> = None;
            lib.scan_faces(&models, &state.faces_cancel, &mut |done, total| {
                if last.is_none_or(|l| l.elapsed().as_millis() >= 500) {
                    last = Some(std::time::Instant::now());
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
        // Meanwhile another library was opened (this one's analysis did not
        // stop in time, and the new one could not start): restart on that one.
        // Not during a library switch or a restore: whoever opens the new
        // library takes care of it, and restarting here would keep the close
        // busy.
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

/// Photos of a person, in the same binary form as the grid.
#[tauri::command]
pub async fn person_grid(state: State<'_, AppState>, id: i64) -> R<tauri::ipc::Response> {
    with_reader(&state, move |db| {
        grid_response(db.grid(photocore::db::Filter::Person(id)))
    })
    .await
}

/// Gives a name; if a person with that name already exists, merges them.
/// Returns the id of the resulting person.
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

/// "Not this person" for several photos at once.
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

/// Corrects a face: assigns it to a person (by id or by name, creating it)
/// or removes it from its person (both absent).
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
