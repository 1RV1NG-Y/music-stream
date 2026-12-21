//! App-layer coordinator for Get Music (`core/src/fetch/`): works identically on Desktop
//! (downloads to staging → sends to phone via `Remote::add_to_phone` with offline auto-retry)
//! and Android (downloads directly into `Music/music-stream/.incoming/` → `Library::place()`
//! + debounced rescan), with optional automatic synced-playlist creation and browser verification.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use musicstream_core::{
    fetch::{FetchConfig, Fetcher, RemoteTrack, VerifyCallback},
    library::{TrackId, hex},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::Notify;

/// Keep confirmed desktop staging files past `remote.rs`'s 10-minute `SEED_FOR` cache-seeding window.
const STAGING_KEEP: Duration = Duration::from_secs(12 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
enum FetchJobState {
    Queued,
    Fetching,
    Transferring,
    Done,
    AlreadyThere,
    Failed,
}

impl FetchJobState {
    fn finished(self) -> bool {
        matches!(self, FetchJobState::Done | FetchJobState::AlreadyThere | FetchJobState::Failed)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct FetchJob {
    id: String,
    track: RemoteTrack,
    state: FetchJobState,
    stage: String,
    done: u64,
    total: u64,
    provider: Option<String>,
    quality: Option<String>,
    #[serde(skip)]
    staged_path: Option<PathBuf>,
    #[serde(skip)]
    staged_filename: Option<String>,
    track_id: Option<String>,
    playlist_batch: Option<String>,
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct VerifyState {
    provider: String,
    url: String,
}

#[derive(Debug, Clone)]
struct PlaylistBatch {
    name: String,
    track_ids: Vec<TrackId>,
    created: bool,
}

pub struct FetchManager {
    fetcher: Arc<Fetcher>,
    #[cfg_attr(target_os = "android", allow(dead_code))]
    staging_dir: PathBuf,
    jobs: Mutex<Vec<FetchJob>>,
    batches: Mutex<HashMap<String, PlaylistBatch>>,
    verify: Mutex<Option<VerifyState>>,
    pending_cleanup: Mutex<Vec<(PathBuf, Instant)>>,
    cancel: Arc<AtomicBool>,
    search_cancel: Arc<AtomicBool>,
    wake: Notify,
    #[cfg(target_os = "android")]
    rescan_pending: Arc<AtomicBool>,
}

pub fn setup(app: &AppHandle, app_data_dir: PathBuf) -> Result<()> {
    let fetcher = Arc::new(Fetcher::open(app_data_dir.join("fetch"))?);
    let staging_dir = app_data_dir.join("fetch-staging");
    clean_old_staging(&staging_dir);
    app.manage(FetchManager {
        fetcher,
        staging_dir,
        jobs: Mutex::default(),
        batches: Mutex::default(),
        verify: Mutex::default(),
        pending_cleanup: Mutex::default(),
        cancel: Arc::default(),
        search_cancel: Arc::default(),
        wake: Notify::new(),
        #[cfg(target_os = "android")]
        rescan_pending: Arc::default(),
    });
    let handle = app.clone();
    tauri::async_runtime::spawn(async move { worker(handle).await });
    Ok(())
}

/// Called on Desktop when the phone connects/updates: auto-retries failed jobs that already
/// downloaded to staging while the phone was away.
#[cfg(desktop)]
pub fn on_phone_connected(app: &AppHandle) {
    let Some(fm) = app.try_state::<FetchManager>() else { return };
    let Some(music) = app.try_state::<crate::desktop::Music>() else { return };
    if music.remote.status().source.is_none() {
        return;
    }
    let mut requeued = false;
    {
        let mut jobs = fm.jobs.lock().unwrap();
        for j in jobs.iter_mut() {
            if j.state == FetchJobState::Failed && j.staged_path.as_ref().is_some_and(|p| p.exists()) {
                j.state = FetchJobState::Queued;
                j.stage = "Waiting to send to phone…".into();
                j.error = None;
                requeued = true;
            }
        }
    }
    if requeued {
        emit(app);
        fm.wake.notify_one();
    }
}

fn state_json(fm: &FetchManager) -> Value {
    json!({
        "jobs": *fm.jobs.lock().unwrap(),
        "verify": *fm.verify.lock().unwrap(),
    })
}

fn emit(app: &AppHandle) {
    if let Some(fm) = app.try_state::<FetchManager>() {
        let _ = app.emit("fetch-state", state_json(&fm));
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchParams {
    query: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportParams {
    filename: String,
    content: String,
    #[serde(default = "default_min_score")]
    min_score: f64,
}
fn default_min_score() -> f64 {
    0.62
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartParams {
    tracks: Vec<RemoteTrack>,
    #[serde(default)]
    playlist_name: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RetryParams {
    #[serde(default)]
    ids: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct UrlParam {
    url: String,
}

#[derive(Deserialize)]
struct GrantParam {
    input: String,
}

/// Dispatches `fetch*` and `openUrl` methods from both Desktop and Android `music` commands.
pub async fn dispatch(app: &AppHandle, method: &str, p: &Value) -> Option<Result<Value>> {
    let fm = app.try_state::<FetchManager>()?;
    let res = match method {
        "fetchConfig" => Ok(serde_json::to_value(fm.fetcher.config()).unwrap_or(Value::Null)),
        "setFetchConfig" => (|| {
            let cfg: FetchConfig = serde_json::from_value(p.clone())?;
            let saved = fm.fetcher.set_config(cfg)?;
            Ok(serde_json::to_value(saved)?)
        })(),
        "fetchState" => Ok(state_json(&fm)),
        "fetchSearch" => {
            let parsed = serde_json::from_value::<SearchParams>(p.clone());
            match parsed {
                Ok(SearchParams { query }) => {
                    fm.search_cancel.store(false, Ordering::Release);
                    let fetcher = Arc::clone(&fm.fetcher);
                    let cancel = Arc::clone(&fm.search_cancel);
                    fetcher
                        .resolve_or_search(&query, &cancel)
                        .await
                        .and_then(|r| Ok(serde_json::to_value(r)?))
                }
                Err(e) => Err(e.into()),
            }
        }
        "fetchImport" => {
            let parsed = serde_json::from_value::<ImportParams>(p.clone());
            match parsed {
                Ok(ImportParams { filename, content, min_score }) => {
                    fm.search_cancel.store(false, Ordering::Release);
                    let fetcher = Arc::clone(&fm.fetcher);
                    let cancel = Arc::clone(&fm.search_cancel);
                    let handle = app.clone();
                    fetcher
                        .import_playlist(&filename, &content, min_score.clamp(0.3, 0.99), &cancel, move |done, total| {
                            let _ = handle.emit("fetch-import-progress", json!({ "done": done, "total": total }));
                        })
                        .await
                        .and_then(|r| Ok(serde_json::to_value(r)?))
                }
                Err(e) => Err(e.into()),
            }
        }
        "fetchStart" => (|| {
            let StartParams { tracks, playlist_name } = serde_json::from_value(p.clone())?;
            if tracks.is_empty() {
                return Ok(json!({ "queued": 0 }));
            }
            let batch_id = playlist_name
                .map(|n| n.trim().to_owned())
                .filter(|n| !n.is_empty())
                .map(|name| {
                    let id = format!("pl-{}", uuid::Uuid::new_v4());
                    fm.batches.lock().unwrap().insert(
                        id.clone(),
                        PlaylistBatch { name, track_ids: Vec::new(), created: false },
                    );
                    id
                });
            let mut queued = 0usize;
            {
                let mut jobs = fm.jobs.lock().unwrap();
                for track in tracks {
                    let id = if track.id.is_empty() {
                        format!("trk-{}", uuid::Uuid::new_v4())
                    } else {
                        track.id.clone()
                    };
                    if jobs.iter().any(|j| j.id == id && !j.state.finished()) {
                        continue;
                    }
                    jobs.retain(|j| j.id != id);
                    jobs.push(FetchJob {
                        id,
                        track,
                        state: FetchJobState::Queued,
                        stage: "Queued".into(),
                        done: 0,
                        total: 0,
                        provider: None,
                        quality: None,
                        staged_path: None,
                        staged_filename: None,
                        track_id: None,
                        playlist_batch: batch_id.clone(),
                        error: None,
                    });
                    queued += 1;
                }
            }
            emit(app);
            fm.wake.notify_one();
            Ok(json!({ "queued": queued }))
        })(),
        "fetchRetry" => (|| {
            let RetryParams { ids } = serde_json::from_value(p.clone()).unwrap_or_default();
            let mut count = 0usize;
            {
                let mut jobs = fm.jobs.lock().unwrap();
                for j in jobs.iter_mut() {
                    let selected = ids.as_ref().is_none_or(|list| list.contains(&j.id));
                    if selected && j.state == FetchJobState::Failed {
                        j.state = FetchJobState::Queued;
                        j.stage = if j.staged_path.as_ref().is_some_and(|p| p.exists()) {
                            "Waiting to send to phone…".into()
                        } else {
                            "Queued".into()
                        };
                        j.error = None;
                        count += 1;
                    }
                }
            }
            emit(app);
            if count > 0 {
                fm.wake.notify_one();
            }
            Ok(json!({ "retried": count }))
        })(),
        "fetchCancel" => {
            fm.search_cancel.store(true, Ordering::Release);
            fm.cancel.store(true, Ordering::Release);
            {
                let mut jobs = fm.jobs.lock().unwrap();
                jobs.retain(|j| j.state != FetchJobState::Queued);
            }
            *fm.verify.lock().unwrap() = None;
            emit(app);
            Ok(Value::Null)
        }
        "fetchClear" => {
            {
                let mut jobs = fm.jobs.lock().unwrap();
                jobs.retain(|j| !j.state.finished());
            }
            emit(app);
            Ok(Value::Null)
        }
        "fetchClearSessions" => fm.fetcher.clear_sessions().map(|()| Value::Null),
        "fetchSubmitGrant" => match serde_json::from_value::<GrantParam>(p.clone()) {
            Ok(GrantParam { input }) => fm.fetcher.submit_verify_grant(&input).map(|ok| json!({ "ok": ok })),
            Err(e) => Err(e.into()),
        },
        "openUrl" => match serde_json::from_value::<UrlParam>(p.clone()) {
            Ok(UrlParam { url }) => open_url(app, &url).await.map(|()| Value::Null),
            Err(e) => Err(e.into()),
        },
        _ => return None,
    };
    Some(res)
}

async fn worker(app: AppHandle) {
    loop {
        sweep_pending_cleanup(&app);
        let next = {
            let fm = app.state::<FetchManager>();
            let mut jobs = fm.jobs.lock().unwrap();
            jobs.iter_mut().find(|j| j.state == FetchJobState::Queued).map(|j| {
                j.state = if j.staged_path.as_ref().is_some_and(|p| p.exists()) {
                    FetchJobState::Transferring
                } else {
                    FetchJobState::Fetching
                };
                j.stage = if j.state == FetchJobState::Transferring {
                    "Sending to phone…".into()
                } else {
                    "Starting…".into()
                };
                j.error = None;
                j.clone()
            })
        };
        let Some(job) = next else {
            let fm = app.state::<FetchManager>();
            let _ = tokio::time::timeout(Duration::from_secs(60), fm.wake.notified()).await;
            continue;
        };
        emit(&app);

        let fm = app.state::<FetchManager>();
        fm.cancel.store(false, Ordering::Release);
        let cancel = Arc::clone(&fm.cancel);
        let fetcher = Arc::clone(&fm.fetcher);

        // Step 1: Download & tag (unless already staged on disk from an offline retry).
        let staged = if let (Some(path), Some(filename)) = (job.staged_path.clone(), job.staged_filename.clone()) {
            if path.exists() {
                Ok((path, filename, job.provider.clone(), job.quality.clone()))
            } else {
                download_job(&app, &fetcher, &job, &cancel).await
            }
        } else {
            download_job(&app, &fetcher, &job, &cancel).await
        };

        // Always clear any pending verification banner once the fetch step ends.
        {
            let fm = app.state::<FetchManager>();
            if fm.verify.lock().unwrap().take().is_some() {
                emit(&app);
            }
        }

        let (staged_path, filename, provider, quality) = match staged {
            Ok(v) => v,
            Err(e) => {
                finish_job(&app, &job.id, FetchJobState::Failed, "Failed", None, None, None, None, None, Some(format!("{e:#}")));
                maybe_finalize_batch(&app, job.playlist_batch.as_deref());
                continue;
            }
        };

        // Record staged file before attempting delivery (so offline failures can retry without re-downloading).
        {
            let fm = app.state::<FetchManager>();
            if let Some(j) = fm.jobs.lock().unwrap().iter_mut().find(|j| j.id == job.id) {
                j.state = FetchJobState::Transferring;
                j.stage = if cfg!(target_os = "android") {
                    "Adding to library…".into()
                } else {
                    "Sending to phone…".into()
                };
                j.done = 0;
                j.total = std::fs::metadata(&staged_path).map(|m| m.len()).unwrap_or(0);
                j.provider = provider.clone();
                j.quality = quality.clone();
                j.staged_path = Some(staged_path.clone());
                j.staged_filename = Some(filename.clone());
            }
        }
        emit(&app);

        // Step 2: Deliver to phone (Desktop: QUIC Put; Android: local atomic place + rescan).
        match deliver_to_library(&app, &job.id, &staged_path, &filename, &cancel).await {
            Ok((final_state, track_id)) => {
                if final_state == FetchJobState::AlreadyThere {
                    let _ = std::fs::remove_file(&staged_path);
                } else if cfg!(desktop) {
                    app.state::<FetchManager>()
                        .pending_cleanup
                        .lock()
                        .unwrap()
                        .push((staged_path.clone(), Instant::now()));
                }
                let stage_msg = if final_state == FetchJobState::AlreadyThere {
                    "Already in library"
                } else {
                    "Added"
                };
                finish_job(
                    &app,
                    &job.id,
                    final_state,
                    stage_msg,
                    provider,
                    quality,
                    None,
                    None,
                    Some(hex(&track_id)),
                    None,
                );
                if let Some(batch_id) = job.playlist_batch.as_deref() {
                    if let Some(b) = app.state::<FetchManager>().batches.lock().unwrap().get_mut(batch_id) {
                        if !b.track_ids.contains(&track_id) {
                            b.track_ids.push(track_id);
                        }
                    }
                }
                maybe_finalize_batch(&app, job.playlist_batch.as_deref());
            }
            Err(e) => {
                // Keep `staged_path` on Desktop so retry/reconnect doesn't re-download!
                // On Android clean up the staging file on error.
                #[cfg(target_os = "android")]
                let kept_path = {
                    let _ = std::fs::remove_file(&staged_path);
                    None
                };
                #[cfg(desktop)]
                let kept_path = Some(staged_path);
                finish_job(
                    &app,
                    &job.id,
                    FetchJobState::Failed,
                    "Transfer failed",
                    provider,
                    quality,
                    kept_path,
                    Some(filename),
                    None,
                    Some(format!("{e:#}")),
                );
                maybe_finalize_batch(&app, job.playlist_batch.as_deref());
            }
        }
    }
}

async fn download_job(
    app: &AppHandle,
    fetcher: &Arc<Fetcher>,
    job: &FetchJob,
    cancel: &Arc<AtomicBool>,
) -> Result<(PathBuf, String, Option<String>, Option<String>)> {
    let dest_dir = target_staging_dir(app)?;
    let job_id = job.id.clone();
    let app_prog = app.clone();
    let last_emit = Mutex::new(Instant::now() - Duration::from_secs(1));

    let app_verify = app.clone();
    let on_verify: VerifyCallback = Arc::new(move |provider: String, url: String| {
        if let Some(fm) = app_verify.try_state::<FetchManager>() {
            *fm.verify.lock().unwrap() = Some(VerifyState { provider, url: url.clone() });
        }
        emit(&app_verify);
        let h = app_verify.clone();
        tauri::async_runtime::spawn(async move {
            let _ = open_url(&h, &url).await;
        });
    });

    let outcome = fetcher
        .download_track(
            &job.track,
            &dest_dir,
            cancel,
            move |stage, done, total| {
                let mut should_emit = false;
                if let Some(fm) = app_prog.try_state::<FetchManager>() {
                    if let Some(j) = fm.jobs.lock().unwrap().iter_mut().find(|j| j.id == job_id) {
                        let stage_changed = j.stage != stage;
                        j.stage = stage.to_owned();
                        j.done = done;
                        j.total = total;
                        let mut last = last_emit.lock().unwrap();
                        if stage_changed || last.elapsed() > Duration::from_millis(250) {
                            *last = Instant::now();
                            should_emit = true;
                        }
                    }
                }
                if should_emit {
                    emit(&app_prog);
                }
            },
            Some(on_verify),
        )
        .await?;

    Ok((
        outcome.path,
        outcome.filename,
        Some(outcome.provider),
        Some(outcome.quality_label),
    ))
}

fn target_staging_dir(app: &AppHandle) -> Result<PathBuf> {
    #[cfg(target_os = "android")]
    {
        let _ = app;
        let node = crate::android::node().map_err(anyhow::Error::msg)?;
        let library = node.served_library().context("The library isn't open yet.")?;
        library.staging_dir()
    }
    #[cfg(desktop)]
    {
        let dir = app.state::<FetchManager>().staging_dir.clone();
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }
    #[cfg(all(mobile, not(target_os = "android")))]
    {
        let dir = app.state::<FetchManager>().staging_dir.clone();
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }
}

async fn deliver_to_library(
    app: &AppHandle,
    job_id: &str,
    staged_path: &Path,
    filename: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<(FetchJobState, TrackId)> {
    #[cfg(desktop)]
    {
        let _ = filename;
        let remote = app.state::<crate::desktop::Music>().remote.clone();
        let path = staged_path.to_owned();
        let cancel = Arc::clone(cancel);
        let id = job_id.to_owned();
        let handle = app.clone();
        let reply = tauri::async_runtime::spawn_blocking(move || {
            let last = Mutex::new(Instant::now() - Duration::from_secs(1));
            remote.add_to_phone(&path, &cancel, move |done| {
                let mut should_emit = false;
                if let Some(fm) = handle.try_state::<FetchManager>() {
                    if let Some(j) = fm.jobs.lock().unwrap().iter_mut().find(|j| j.id == id) {
                        j.done = done;
                        let mut l = last.lock().unwrap();
                        if l.elapsed() > Duration::from_millis(250) {
                            *l = Instant::now();
                            should_emit = true;
                        }
                    }
                }
                if should_emit {
                    emit(&handle);
                }
            })
        })
        .await??;
        return Ok(match reply {
            musicstream_core::PutReply::Saved(id, _) => (FetchJobState::Done, id),
            musicstream_core::PutReply::AlreadyThere(id) => (FetchJobState::AlreadyThere, id),
        });
    }
    #[cfg(target_os = "android")]
    {
        let _ = (job_id, cancel);
        let node = crate::android::node().map_err(anyhow::Error::msg)?;
        let library = node.served_library().context("The library isn't open yet.")?;
        let staged = staged_path.to_owned();
        let name = filename.to_owned();
        let placed = tauri::async_runtime::spawn_blocking(move || -> Result<(FetchJobState, TrackId)> {
            let file = std::fs::File::open(&staged).with_context(|| format!("opening {}", staged.display()))?;
            let fp = musicstream_core::library::fingerprint(&file)?;
            drop(file);
            match library.check_put(&name, fp.size, &fp.sample) {
                musicstream_core::library::PutCheck::AlreadyThere(id) => Ok((FetchJobState::AlreadyThere, id)),
                musicstream_core::library::PutCheck::Refused(reason) => bail!("{reason}"),
                musicstream_core::library::PutCheck::Go => {
                    let (id, _rev) = library.place(&staged, &name, fp.size, fp.sample)?;
                    Ok((FetchJobState::Done, id))
                }
            }
        })
        .await??;

        if placed.0 == FetchJobState::Done {
            schedule_android_rescan(app.clone(), node);
        }
        return Ok(placed);
    }
    #[cfg(all(mobile, not(target_os = "android")))]
    {
        let _ = (app, job_id, staged_path, filename, cancel);
        bail!("Unsupported platform")
    }
}

#[cfg(target_os = "android")]
fn schedule_android_rescan(app: AppHandle, node: musicstream_core::Node) {
    let fm = app.state::<FetchManager>();
    if fm.rescan_pending.swap(true, Ordering::AcqRel) {
        return;
    }
    let flag = Arc::clone(&fm.rescan_pending);
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(3)).await;
        flag.store(false, Ordering::Release);
        if let Err(e) = node.rescan().await {
            tracing::warn!("post-fetch rescan failed: {e:#}");
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn finish_job(
    app: &AppHandle,
    id: &str,
    state: FetchJobState,
    stage: &str,
    provider: Option<String>,
    quality: Option<String>,
    staged_path: Option<PathBuf>,
    staged_filename: Option<String>,
    track_id: Option<String>,
    error: Option<String>,
) {
    if let Some(fm) = app.try_state::<FetchManager>() {
        if let Some(j) = fm.jobs.lock().unwrap().iter_mut().find(|j| j.id == id) {
            j.state = state;
            j.stage = stage.to_owned();
            if state == FetchJobState::Done || state == FetchJobState::AlreadyThere {
                j.done = j.total;
            }
            if provider.is_some() {
                j.provider = provider;
            }
            if quality.is_some() {
                j.quality = quality;
            }
            j.staged_path = staged_path;
            j.staged_filename = staged_filename;
            if track_id.is_some() {
                j.track_id = track_id;
            }
            j.error = error;
        }
    }
    emit(app);
}

fn maybe_finalize_batch(app: &AppHandle, batch_id: Option<&str>) {
    let Some(batch_id) = batch_id else { return };
    let fm = app.state::<FetchManager>();
    let still_running = fm
        .jobs
        .lock()
        .unwrap()
        .iter()
        .any(|j| j.playlist_batch.as_deref() == Some(batch_id) && !j.state.finished());
    if still_running {
        return;
    }
    let ready = {
        let mut batches = fm.batches.lock().unwrap();
        batches.get_mut(batch_id).and_then(|b| {
            if b.created || b.track_ids.is_empty() {
                return None;
            }
            b.created = true;
            Some((b.name.clone(), b.track_ids.clone()))
        })
    };
    let Some((name, ids)) = ready else { return };
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = create_synced_playlist(&handle, name, ids).await {
            tracing::warn!("creating post-fetch playlist failed: {e:#}");
        }
    });
}

async fn create_synced_playlist(app: &AppHandle, name: String, ids: Vec<TrackId>) -> Result<()> {
    // Wait up to 20 s for the phone's debounced 3 s rescan to index the newly added tracks.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let resolved: Option<(musicstream_core::Node, Vec<musicstream_core::library::TrackRef>)> = {
            #[cfg(desktop)]
            {
                let music = app.state::<crate::desktop::Music>();
                let index = music.remote.index();
                let refs: Vec<_> = ids.iter().filter_map(|id| index.resolve(id).map(|t| t.reference())).collect();
                (refs.len() == ids.len() || tokio::time::Instant::now() >= deadline).then_some((music.node.clone(), refs))
            }
            #[cfg(target_os = "android")]
            {
                let node = crate::android::node().map_err(anyhow::Error::msg)?;
                let lib = node.served_library().context("library not open")?;
                let index = lib.index();
                let refs: Vec<_> = ids.iter().filter_map(|id| index.resolve(id).map(|t| t.reference())).collect();
                (refs.len() == ids.len() || tokio::time::Instant::now() >= deadline).then_some((node, refs))
            }
            #[cfg(all(mobile, not(target_os = "android")))]
            {
                None
            }
        };
        if let Some((node, refs)) = resolved {
            if !refs.is_empty() {
                node.create_playlist(name, refs).await?;
                let _ = app.emit("library-event", Value::Null);
            }
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(750)).await;
    }
}

fn sweep_pending_cleanup(app: &AppHandle) {
    let Some(fm) = app.try_state::<FetchManager>() else { return };
    let mut list = fm.pending_cleanup.lock().unwrap();
    list.retain(|(path, at)| {
        if at.elapsed() >= STAGING_KEEP {
            let _ = std::fs::remove_file(path);
            false
        } else {
            true
        }
    });
}

fn clean_old_staging(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let path = e.path();
        let is_part = path.extension().and_then(|s| s.to_str()) == Some("part");
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(15 * 60));
        if is_part || old {
            let _ = std::fs::remove_file(&path);
        }
    }
}

async fn open_url(app: &AppHandle, url: &str) -> Result<()> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        bail!("Only http/https URLs can be opened.");
    }
    #[cfg(target_os = "android")]
    {
        let handle = app.state::<crate::android::Controls>();
        handle
            .0
            .run_mobile_plugin_async::<Value>("openUrl", json!({ "url": trimmed }))
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    {
        let _ = app;
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", trimmed])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .context("opening browser")?;
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        let _ = app;
        std::process::Command::new("open")
            .arg(trimmed)
            .spawn()
            .context("opening browser")?;
        return Ok(());
    }
    #[cfg(all(not(target_os = "android"), not(target_os = "windows"), not(target_os = "macos")))]
    {
        let _ = app;
        std::process::Command::new("xdg-open")
            .arg(trimmed)
            .spawn()
            .context("opening browser")?;
        Ok(())
    }
}
