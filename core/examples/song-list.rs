//! Writes the phone's library as a CSV song list (title, artist, album, ...).
//!
//! It reads the copy of the index a PC keeps after connecting to the phone
//! (`<app data>/app.musicstream/remote/index.bin`), so the app doesn't need to be running.
//! Songs you hid in the app, and songs in folders you switched off, are left out unless
//! you pass `--all` (which adds a `hidden` column). Those settings are read from the
//! `library` folder beside `remote`, without changing it.
//!
//!     cargo run -p musicstream-core --example song-list                 # CSV to the terminal
//!     cargo run -p musicstream-core --example song-list -- -o songs.csv # CSV to a file
//!     cargo run -p musicstream-core --example song-list -- --all -o songs.csv
//!     cargo run -p musicstream-core --example song-list -- path/to/index.bin -o songs.csv

use std::{
    collections::HashSet,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use musicstream_core::{
    library::{Index, Track, TrackId},
    model, store, views,
};

const COLUMNS: &str = "title,artist,album,album_artist,disc,track,year,genre,duration,format,path";
const USAGE: &str = "usage: song-list [index.bin] [--all] [-o songs.csv]";

fn main() -> Result<()> {
    let mut index_path = None;
    let mut out_path = None;
    let mut all = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-o" | "--output" => out_path = Some(PathBuf::from(args.next().context("-o needs a file name")?)),
            "-a" | "--all" => all = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            _ if index_path.is_none() && !arg.starts_with('-') => index_path = Some(PathBuf::from(arg)),
            _ => bail!("unexpected argument {arg:?} ({USAGE})"),
        }
    }
    let index_path = match index_path {
        Some(path) => path,
        None => default_index()?,
    };

    let bytes = std::fs::read(&index_path).with_context(|| {
        format!("reading {} (connect to the phone in the PC app once so it fetches the library)", index_path.display())
    })?;
    let index = Index::decode(&bytes)?;
    let hidden = hidden_tracks(&index_path, &index)?;
    let mut tracks: Vec<&Track> = index.tracks.iter().filter(|t| all || !hidden.contains(&t.id)).collect();
    tracks.sort_by(|a, b| {
        let key = |t: &Track| {
            let artist = if t.album_artist.is_empty() { &t.artist } else { &t.album_artist };
            // Untagged files (voice memos, downloads) go after the tagged music.
            (artist.is_empty(), artist.to_lowercase(), t.album.to_lowercase(), t.disc, t.track, t.title.to_lowercase())
        };
        key(a).cmp(&key(b))
    });

    let mut out: Box<dyn Write> = match &out_path {
        // A byte-order mark so spreadsheet apps read accented titles as UTF-8.
        Some(path) => {
            let mut file = BufWriter::new(std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?);
            file.write_all("\u{feff}".as_bytes())?;
            Box::new(file)
        }
        None => Box::new(BufWriter::new(std::io::stdout().lock())),
    };
    writeln!(out, "{COLUMNS}{}", if all { ",hidden" } else { "" })?;
    for t in &tracks {
        let mut fields = vec![
            t.title.clone(),
            t.artist.clone(),
            t.album.clone(),
            t.album_artist.clone(),
            number(t.disc.into()),
            number(t.track.into()),
            number(t.year.into()),
            t.genre.clone(),
            duration(t.duration_ms),
            t.format.clone(),
            format!("{}/{}", t.volume, t.path),
        ];
        if all {
            fields.push(if hidden.contains(&t.id) { "yes".into() } else { String::new() });
        }
        let line: Vec<String> = fields.iter().map(|f| csv_field(f)).collect();
        writeln!(out, "{}", line.join(","))?;
    }
    out.flush()?;
    if let Some(path) = out_path {
        let note = match (all, hidden.len()) {
            (_, 0) => String::new(),
            (true, n) => format!(" ({n} of them hidden in the app)"),
            (false, n) => format!(" (left out {n} hidden in the app; --all includes them)"),
        };
        eprintln!("Wrote {} songs to {}{note}", tracks.len(), path.display());
    }
    Ok(())
}

/// Tracks the app doesn't show: hidden one by one, or under a folder switched off. The same
/// rules as the app's views (core/src/views.rs).
fn hidden_tracks(index_path: &Path, index: &Index) -> Result<HashSet<TrackId>> {
    let Some(dir) = index_path.parent().and_then(Path::parent).map(|base| base.join("library")) else {
        return Ok(HashSet::new());
    };
    let doc = loro::LoroDoc::new();
    if !store::load_read_only(&dir, &doc)? {
        eprintln!("No hidden-song settings at {}; listing every song.", dir.display());
        return Ok(HashSet::new());
    }
    let folders = model::read_hidden_folders(&doc);
    let mut hidden: HashSet<TrackId> =
        model::read_hidden(&doc).iter().filter_map(|r| index.resolve_ref(r)).map(|t| t.id).collect();
    for t in &index.tracks {
        let own = views::folder_of(t);
        if folders.iter().any(|f| own == *f || own.starts_with(&format!("{f}/"))) {
            hidden.insert(t.id);
        }
    }
    Ok(hidden)
}

/// Where the desktop app keeps its copy of the index (Tauri's app data dir + `remote`).
fn default_index() -> Result<PathBuf> {
    let env = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let base = if cfg!(windows) {
        env("APPDATA").context("APPDATA isn't set; pass the path to index.bin")?
    } else if cfg!(target_os = "macos") {
        env("HOME").context("HOME isn't set; pass the path to index.bin")?.join("Library/Application Support")
    } else {
        match env("XDG_DATA_HOME") {
            Some(dir) => dir,
            None => env("HOME").context("HOME isn't set; pass the path to index.bin")?.join(".local/share"),
        }
    };
    Ok(base.join("app.musicstream").join("remote").join("index.bin"))
}

fn number(n: u64) -> String {
    if n == 0 { String::new() } else { n.to_string() }
}

fn duration(ms: u64) -> String {
    let s = ms / 1000;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

fn csv_field(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) { format!("\"{}\"", value.replace('"', "\"\"")) } else { value.to_owned() }
}
