//! Moving songs between the phone and this PC, one at a time, in the background:
//! - **downloads** save songs from the phone into `<Music folder>/music-stream/<artist>/<album>/`;
//! - **adding to the phone** sends songs from this PC into the phone's library (PLAN.md §13).
//!
//! Both share one queue; the list goes out to the UI as `downloads` events.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use musicstream_core::{
    PutReply,
    library::{Track, hex, is_audio_name, parse_hex, safe_name},
    remote::Remote,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::Notify;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Kind {
    /// Phone → this PC.
    Download,
    /// This PC → the phone.
    Upload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
enum JobState {
    Queued,
    Saving,
    Saved,
    /// Adding to the phone: it already had the song.
    AlreadyThere,
    Failed,
}

impl JobState {
    fn finished(self) -> bool {
        matches!(self, JobState::Saved | JobState::AlreadyThere | JobState::Failed)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Job {
    id: String,
    kind: Kind,
    title: String,
    artist: String,
    state: JobState,
    done: u64,
    total: u64,
    /// Downloads: where the song was saved. Uploads: the file on this PC.
    path: Option<PathBuf>,
    error: Option<String>,
    #[serde(skip)]
    track: Option<Track>,
}

pub struct Downloads {
    remote: Remote,
    folder: PathBuf,
    jobs: Mutex<Vec<Job>>,
    /// Cancels the song being moved.
    cancel: Arc<AtomicBool>,
    wake: Notify,
}

pub fn setup(app: &AppHandle, remote: Remote) {
    let music = app.path().audio_dir().or_else(|_| app.path().home_dir().map(|h| h.join("Music"))).unwrap_or_else(|_| PathBuf::from("Music"));
    app.manage(Downloads { remote, folder: music.join("music-stream"), jobs: Mutex::default(), cancel: Arc::default(), wake: Notify::new() });
    let handle = app.clone();
    tauri::async_runtime::spawn(async move { worker(handle).await });
}

fn state(d: &Downloads) -> Value {
    json!({ "folder": d.folder, "jobs": *d.jobs.lock().unwrap() })
}

fn emit(app: &AppHandle) {
    let _ = app.emit("downloads", state(&app.state::<Downloads>()));
}

#[derive(Deserialize)]
struct Ids {
    ids: Vec<String>,
}

#[derive(Deserialize)]
struct PathParam {
    path: Option<PathBuf>,
}

#[derive(Deserialize, Default)]
struct AddParams {
    /// Files or folders; without them, a file picker opens.
    paths: Option<Vec<PathBuf>>,
    /// Pick a folder instead of files.
    #[serde(default)]
    folder: bool,
}

#[derive(Deserialize, Default)]
struct KindParam {
    kind: Option<Kind>,
}

/// Adds a job unless the same one is waiting; asking again retries a failed one and redoes a
/// finished one.
fn enqueue(jobs: &mut Vec<Job>, job: Job) {
    if jobs.iter().any(|j| j.id == job.id && !j.state.finished()) {
        return;
    }
    jobs.retain(|j| j.id != job.id);
    jobs.push(job);
}

/// The `music` commands for downloads and adding to the phone, or `None` when `method`
/// isn't one.
pub async fn dispatch(app: &AppHandle, method: &str, p: &Value) -> Option<Result<Value>> {
    let d = app.state::<Downloads>();
    let result = match method {
        "downloads" => Ok(state(&d)),
        "download" => (|| {
            let Ids { ids } = serde_json::from_value(p.clone())?;
            let index = d.remote.index();
            let mut jobs = d.jobs.lock().unwrap();
            for id in ids {
                let track = index.resolve(&parse_hex::<16>(&id)?).cloned().context("That song is no longer in the library.")?;
                let job = Job {
                    id: hex(&track.id),
                    kind: Kind::Download,
                    title: track.title.clone(),
                    artist: track.artist.clone(),
                    state: JobState::Queued,
                    done: 0,
                    total: track.size(),
                    path: None,
                    error: None,
                    track: Some(track),
                };
                enqueue(&mut jobs, job);
            }
            drop(jobs);
            d.wake.notify_one();
            Ok(Value::Null)
        })(),
        "addToPhone" => add_to_phone(app, &d, p).await,
        "cancelDownloads" => {
            let KindParam { kind } = serde_json::from_value(p.clone()).unwrap_or_default();
            let mut jobs = d.jobs.lock().unwrap();
            let current = jobs.iter().find(|j| j.state == JobState::Saving).map(|j| j.kind);
            jobs.retain(|j| !(j.state == JobState::Queued && kind.is_none_or(|k| k == j.kind)));
            if current.is_some_and(|c| kind.is_none_or(|k| k == c)) {
                d.cancel.store(true, Ordering::Release);
            }
            Ok(Value::Null)
        }
        "clearDownloads" => {
            let KindParam { kind } = serde_json::from_value(p.clone()).unwrap_or_default();
            d.jobs.lock().unwrap().retain(|j| !(j.state.finished() && kind.is_none_or(|k| k == j.kind)));
            Ok(Value::Null)
        }
        "showDownload" => (|| {
            let PathParam { path } = serde_json::from_value(p.clone())?;
            reveal(path.as_deref().unwrap_or(&d.folder))
        })()
        .map(|()| Value::Null),
        _ => return None,
    };
    if method != "downloads" && method != "showDownload" {
        emit(app);
    }
    Some(result)
}

/// Queues songs to add to the phone: the given files and folders, or what the user picks.
/// Answers how many were queued and how many files were skipped as not songs.
async fn add_to_phone(app: &AppHandle, d: &Downloads, p: &Value) -> Result<Value> {
    let AddParams { paths, folder } = serde_json::from_value(p.clone()).unwrap_or_default();
    let paths = match paths {
        Some(paths) => paths,
        None => {
            let app = app.clone();
            tauri::async_runtime::spawn_blocking(move || pick(&app, folder)).await?
        }
    };
    let (files, skipped) = tauri::async_runtime::spawn_blocking(move || expand(&paths)).await?;
    let queued = files.len();
    {
        let mut jobs = d.jobs.lock().unwrap();
        for path in files {
            let total = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            let title = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let job = Job {
                id: format!("up:{}", path.display()),
                kind: Kind::Upload,
                title,
                artist: String::new(),
                state: JobState::Queued,
                done: 0,
                total,
                path: Some(path),
                error: None,
                track: None,
            };
            enqueue(&mut jobs, job);
        }
    }
    d.wake.notify_one();
    Ok(json!({ "queued": queued, "skipped": skipped }))
}

/// The system's file picker: songs, or one folder. Nothing picked is an empty list. Blocking.
fn pick(app: &AppHandle, folder: bool) -> Vec<PathBuf> {
    use tauri_plugin_dialog::DialogExt;
    const EXTENSIONS: &[&str] = &["flac", "mp3", "m4a", "mp4", "aac", "ogg", "oga", "opus", "wav", "aif", "aiff"];
    let dialog = app.dialog().file().set_title(if folder { "Add a folder to the phone" } else { "Add songs to the phone" });
    let picked = if folder {
        dialog.blocking_pick_folder().map(|f| vec![f])
    } else {
        dialog.add_filter("Music", EXTENSIONS).blocking_pick_files()
    };
    picked.unwrap_or_default().into_iter().filter_map(|f| f.into_path().ok()).collect()
}

/// The songs in `paths`, with folders walked (dot-names skipped, as the phone's scan does),
/// sorted per folder; and how many files weren't songs.
fn expand(paths: &[PathBuf]) -> (Vec<PathBuf>, usize) {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>, skipped: &mut usize) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            if e.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            visit(&e.path(), out, skipped);
        }
    }
    fn visit(path: &Path, out: &mut Vec<PathBuf>, skipped: &mut usize) {
        if path.is_dir() {
            walk(path, out, skipped);
        } else if path.file_name().is_some_and(|n| is_audio_name(&n.to_string_lossy())) {
            out.push(path.to_owned());
        } else {
            *skipped += 1;
        }
    }
    let (mut out, mut skipped) = (vec![], 0);
    for path in paths {
        visit(path, &mut out, &mut skipped);
    }
    (out, skipped)
}

async fn worker(app: AppHandle) {
    loop {
        let d = app.state::<Downloads>();
        let next = {
            let mut jobs = d.jobs.lock().unwrap();
            jobs.iter_mut().find(|j| j.state == JobState::Queued).map(|j| {
                j.state = JobState::Saving;
                j.clone()
            })
        };
        let Some(job) = next else {
            d.wake.notified().await;
            continue;
        };
        emit(&app);
        d.cancel.store(false, Ordering::Release);
        let (remote, folder, cancel, handle) = (d.remote.clone(), d.folder.clone(), d.cancel.clone(), app.clone());
        let id = job.id.clone();
        let result = tauri::async_runtime::spawn_blocking(move || match (job.kind, &job.track, &job.path) {
            (Kind::Download, Some(track), _) => save(&remote, &folder, track, &cancel, &handle, &job.id).map(|path| (JobState::Saved, Some(path))),
            (Kind::Upload, _, Some(path)) => send(&remote, path, &cancel, &handle, &job.id).map(|state| (state, Some(path.clone()))),
            _ => Err(anyhow::anyhow!("nothing to do")),
        })
        .await;
        let result = result.map_err(anyhow::Error::from).and_then(|r| r);
        {
            let mut jobs = d.jobs.lock().unwrap();
            if let Some(j) = jobs.iter_mut().find(|j| j.id == id) {
                match result {
                    Ok((state, path)) => {
                        j.state = state;
                        j.done = j.total;
                        j.path = path;
                    }
                    Err(e) => {
                        tracing::warn!("couldn't move {}: {e:#}", j.title);
                        j.state = JobState::Failed;
                        j.error = Some(format!("{e:#}"));
                    }
                }
            }
        }
        emit(&app);
    }
}

/// Progress for the job `id`, sent to the UI at most four times a second.
fn reporter<'a>(app: &'a AppHandle, id: &'a str) -> impl Fn(u64) + 'a {
    let last = Mutex::new(Instant::now());
    move |done| {
        let d = app.state::<Downloads>();
        if let Some(j) = d.jobs.lock().unwrap().iter_mut().find(|j| j.id == id) {
            j.done = done;
        }
        let mut last = last.lock().unwrap();
        if last.elapsed() > Duration::from_millis(250) {
            *last = Instant::now();
            emit(app);
        }
    }
}

/// Saves one track; returns where. A file already there with the same size counts as saved.
fn save(remote: &Remote, folder: &Path, track: &Track, cancel: &AtomicBool, app: &AppHandle, id: &str) -> Result<PathBuf> {
    let file_name = track.path.rsplit('/').next().unwrap_or(&track.path);
    let artist = if track.album_artist.is_empty() { &track.artist } else { &track.album_artist };
    let dir = folder.join(safe_name(artist, "Unknown artist")).join(safe_name(&track.album, "Unknown album"));
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut dest = dir.join(safe_name(file_name, "song"));
    let mut n = 2;
    while let Ok(meta) = std::fs::metadata(&dest) {
        if meta.len() == track.size() {
            return Ok(dest);
        }
        let stem = Path::new(file_name).file_stem().and_then(|s| s.to_str()).unwrap_or("song");
        dest = dir.join(safe_name(&format!("{stem} ({n}).{}", track.format), "song"));
        n += 1;
    }
    remote.save_track(track, &dest, cancel, reporter(app, id))?;
    Ok(dest)
}

/// Sends one song to the phone.
fn send(remote: &Remote, path: &Path, cancel: &AtomicBool, app: &AppHandle, id: &str) -> Result<JobState> {
    Ok(match remote.add_to_phone(path, cancel, reporter(app, id))? {
        PutReply::Saved(..) => JobState::Saved,
        PutReply::AlreadyThere(_) => JobState::AlreadyThere,
    })
}

/// Opens the file manager at a saved song (or the folder).
fn reveal(path: &Path) -> Result<()> {
    #[cfg(target_os = "windows")]
    let status = if path.is_file() {
        std::process::Command::new("explorer").arg(format!("/select,{}", path.display())).spawn()
    } else {
        std::process::Command::new("explorer").arg(path).spawn()
    };
    #[cfg(target_os = "macos")]
    let status = std::process::Command::new("open").arg("-R").arg(path).spawn();
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let status = {
        let dir = if path.is_file() { path.parent().unwrap_or(path) } else { path };
        std::fs::create_dir_all(dir).ok();
        std::process::Command::new("xdg-open").arg(dir).spawn()
    };
    status.map(|_| ()).context("Couldn't open the file manager.")
}

#[cfg(test)]
mod tests {
    use musicstream_core::library::safe_name;

    #[test]
    fn names_are_safe_on_windows() {
        assert_eq!(safe_name("AC/DC: Live?", "x"), "AC_DC_ Live_");
        assert_eq!(safe_name("  Album...  ", "x"), "Album");
        assert_eq!(safe_name("", "Unknown album"), "Unknown album");
        assert_eq!(safe_name("..", "song"), "song");
        assert_eq!(safe_name(".hidden.flac", "song"), "hidden.flac");
    }

    #[test]
    fn folders_expand_to_their_songs() {
        let dir = tempfile_dir();
        std::fs::create_dir_all(dir.join("Album/.cache")).unwrap();
        for f in ["Album/02.flac", "Album/01.mp3", "Album/cover.jpg", "Album/.cache/x.flac", "loose.opus"] {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
        let (files, skipped) = super::expand(&[dir.join("Album"), dir.join("loose.opus")]);
        let names: Vec<_> = files.iter().map(|p| p.strip_prefix(&dir).unwrap().to_string_lossy().replace('\\', "/")).collect();
        assert_eq!(names, ["Album/01.mp3", "Album/02.flac", "loose.opus"]);
        assert_eq!(skipped, 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn tempfile_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("music-stream-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
