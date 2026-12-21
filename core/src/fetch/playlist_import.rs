//! Local playlist import (`.csv`, `.m3u`, `.m3u8`, or bare lists of links / `Artist - Title`).
//! Matches rows by link → ISRC → scored catalog search and reports unmatched rows cleanly.

use std::sync::atomic::AtomicBool;

use anyhow::Result;

use super::{
    Fetcher, RemoteTrack, ResolveResult, UnmatchedRow, check_cancel, qobuz, score_candidate,
    spotify, tidal,
};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedRow {
    pub row_number: usize,
    pub raw: String,
    pub link: String,
    pub isrc: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: u64,
}

/// Parses `.csv` or `.m3u`/`.m3u8` text into structured rows.
pub fn parse_playlist_text(filename: &str, content: &str) -> Vec<ParsedRow> {
    let lower = filename.trim().to_ascii_lowercase();
    let trimmed = content.trim_start_matches('\u{feff}');
    let is_m3u = lower.ends_with(".m3u")
        || lower.ends_with(".m3u8")
        || trimmed.trim_start().starts_with("#EXTM3U")
        || trimmed.lines().any(|l| l.trim_start().starts_with("#EXTINF:"));
    if is_m3u {
        parse_m3u(trimmed)
    } else {
        parse_csv(trimmed)
    }
}

pub fn parse_m3u(content: &str) -> Vec<ParsedRow> {
    let mut out = Vec::new();
    let mut pending_duration_ms = 0u64;
    let mut pending_display = String::new();
    let mut pending_artist = String::new();
    let mut pending_album = String::new();

    for (idx, raw_line) in content.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(body) = line.strip_prefix("#EXTINF:") {
            if let Some((dur_part, disp)) = body.split_once(',') {
                let dur_raw = dur_part.split_whitespace().next().unwrap_or("0");
                if let Ok(sec) = dur_raw.parse::<f64>() {
                    if sec > 0.0 {
                        pending_duration_ms = (sec * 1000.0).round() as u64;
                    }
                }
                pending_display = disp.trim().to_owned();
            }
            continue;
        }
        if let Some(a) = line.strip_prefix("#EXTART:") {
            pending_artist = a.trim().to_owned();
            continue;
        }
        if let Some(a) = line.strip_prefix("#EXTALB:") {
            pending_album = a.trim().to_owned();
            continue;
        }
        if line.starts_with('#') {
            continue;
        }

        let mut row = ParsedRow {
            row_number: idx + 1,
            raw: if pending_display.is_empty() { line.to_owned() } else { pending_display.clone() },
            album: std::mem::take(&mut pending_album),
            duration_ms: std::mem::take(&mut pending_duration_ms),
            ..Default::default()
        };

        if looks_like_music_link(line) {
            row.link = line.to_owned();
        }
        let display = if !pending_display.is_empty() {
            std::mem::take(&mut pending_display)
        } else if row.link.is_empty() {
            stem_from_path(line)
        } else {
            String::new()
        };

        if !display.is_empty() {
            let (a, t) = split_artist_title(&display);
            row.artist = if pending_artist.is_empty() { a } else { std::mem::take(&mut pending_artist) };
            row.title = t;
        } else {
            row.artist = std::mem::take(&mut pending_artist);
        }

        if !row.link.is_empty() || !row.title.is_empty() {
            out.push(row);
        }
    }
    out
}

pub fn parse_csv(content: &str) -> Vec<ParsedRow> {
    let lines: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return vec![];
    }
    let delimiter = detect_delimiter(lines[0]);
    let first_fields = split_csv_line(lines[0], delimiter);

    let mut link_col = None;
    let mut isrc_col = None;
    let mut title_col = None;
    let mut artist_col = None;
    let mut album_col = None;
    let mut duration_col = None;

    for (i, f) in first_fields.iter().enumerate() {
        match classify_header(f) {
            Some("link") if link_col.is_none() => link_col = Some(i),
            Some("isrc") if isrc_col.is_none() => isrc_col = Some(i),
            Some("title") if title_col.is_none() => title_col = Some(i),
            Some("artist") if artist_col.is_none() => artist_col = Some(i),
            Some("album") if album_col.is_none() => album_col = Some(i),
            Some("duration") if duration_col.is_none() => duration_col = Some(i),
            _ => {}
        }
    }
    let has_header = [link_col, isrc_col, title_col, artist_col, album_col, duration_col]
        .iter()
        .any(|c| c.is_some());

    let start = if has_header { 1 } else { 0 };
    let mut out = Vec::new();
    for (offset, &line) in lines[start..].iter().enumerate() {
        let fields = split_csv_line(line, delimiter);
        let get = |col: Option<usize>| -> String {
            col.and_then(|i| fields.get(i))
                .map(|s| s.trim().to_owned())
                .unwrap_or_default()
        };

        let mut row = ParsedRow {
            row_number: start + offset + 1,
            raw: line.trim().to_owned(),
            ..Default::default()
        };

        if has_header {
            row.link = get(link_col);
            row.isrc = get(isrc_col).to_uppercase();
            row.title = get(title_col);
            row.artist = get(artist_col);
            row.album = get(album_col);
            row.duration_ms = parse_duration_ms(&get(duration_col));
            if row.link.is_empty() {
                if let Some(f) = fields.iter().find(|f| looks_like_music_link(f)) {
                    row.link = f.trim().to_owned();
                }
            }
            if !row.title.is_empty() && row.artist.is_empty() && row.title.contains(" - ") {
                let (a, t) = split_artist_title(&row.title);
                row.artist = a;
                row.title = t;
            }
        } else {
            let mut texts = Vec::new();
            for f in &fields {
                let t = f.trim();
                if t.is_empty() {
                    continue;
                }
                if row.link.is_empty() && looks_like_music_link(t) {
                    row.link = t.to_owned();
                } else if row.isrc.is_empty() && looks_like_isrc(t) {
                    row.isrc = t.to_uppercase();
                } else {
                    texts.push(t.to_owned());
                }
            }
            match texts.as_slice() {
                [one] => {
                    let (a, t) = split_artist_title(one);
                    row.artist = a;
                    row.title = t;
                }
                [first, second, rest @ ..] => {
                    row.title = first.clone();
                    row.artist = second.clone();
                    if let Some(alb) = rest.first() {
                        row.album = alb.clone();
                    }
                }
                [] => {}
            }
        }

        if !row.link.is_empty() || !row.isrc.is_empty() || !row.title.is_empty() {
            out.push(row);
        }
    }
    out
}

pub async fn import_playlist<F>(
    fetcher: &Fetcher,
    filename: &str,
    content: &str,
    min_score: f64,
    cancel: &AtomicBool,
    on_progress: F,
) -> Result<ResolveResult>
where
    F: Fn(usize, usize) + Send + Sync,
{
    let rows = parse_playlist_text(filename, content);
    let total = rows.len();
    let mut matched: Vec<RemoteTrack> = Vec::new();
    let mut unmatched: Vec<UnmatchedRow> = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();

    for (idx, row) in rows.into_iter().enumerate() {
        check_cancel(cancel)?;
        on_progress(idx, total);

        // 1. Direct URL/URI in the row (can expand albums or playlists too).
        if !row.link.is_empty() {
            match fetcher.resolve_or_search(&row.link, cancel).await {
                Ok(res) if !res.tracks.is_empty() => {
                    for mut t in res.tracks {
                        if t.isrc.is_empty() && !row.isrc.is_empty() {
                            t.isrc = row.isrc.clone();
                        }
                        if seen_ids.insert(t.id.clone()) {
                            matched.push(t);
                        }
                    }
                    continue;
                }
                Ok(_) | Err(_) if !row.title.is_empty() || !row.isrc.is_empty() => {}
                Err(e) => {
                    unmatched.push(UnmatchedRow {
                        row: row.row_number,
                        raw: row.raw,
                        reason: format!("Link failed: {e:#}"),
                    });
                    continue;
                }
                Ok(_) => {
                    unmatched.push(UnmatchedRow {
                        row: row.row_number,
                        raw: row.raw,
                        reason: "Link returned no tracks".into(),
                    });
                    continue;
                }
            }
        }

        // 2. ISRC lookup first, then title + artist search.
        let mut best: Option<(f64, RemoteTrack)> = None;
        if !row.isrc.is_empty() {
            if let Ok(cands) = fetcher.qobuz().search_public_tracks(&row.isrc, 5).await {
                for c in cands {
                    let s = score_candidate(&row.title, &row.artist, &row.album, row.duration_ms, &row.isrc, &c);
                    if best.as_ref().is_none_or(|(bs, _)| s > *bs) {
                        best = Some((s, c));
                    }
                }
            }
        }
        if best.as_ref().is_none_or(|(s, _)| *s < min_score) && !row.title.is_empty() {
            let query = format!("{} {}", row.artist, row.title).trim().to_owned();
            let cands = match fetcher.spotify().search_tracks(&query, 8).await {
                Ok(v) if !v.is_empty() => v,
                _ => match fetcher.qobuz().search_public_tracks(&query, 8).await {
                    Ok(v) if !v.is_empty() => v,
                    _ => fetcher.search_deezer(&query, 8).await.unwrap_or_default(),
                },
            };
            for c in cands {
                let s = score_candidate(&row.title, &row.artist, &row.album, row.duration_ms, &row.isrc, &c);
                if best.as_ref().is_none_or(|(bs, _)| s > *bs) {
                    best = Some((s, c));
                }
            }
        }

        match best {
            Some((s, mut track)) if s >= min_score => {
                if track.isrc.is_empty() && !row.isrc.is_empty() {
                    track.isrc = row.isrc;
                }
                if seen_ids.insert(track.id.clone()) {
                    matched.push(track);
                }
            }
            Some((s, _)) => unmatched.push(UnmatchedRow {
                row: row.row_number,
                raw: row.raw,
                reason: format!("Closest match scored {:.0}% (below {:.0}%)", s * 100.0, min_score * 100.0),
            }),
            None => unmatched.push(UnmatchedRow {
                row: row.row_number,
                raw: row.raw,
                reason: "No match found".into(),
            }),
        }
    }
    on_progress(total, total);

    let name = std::path::Path::new(filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Imported playlist")
        .to_owned();
    let cover_url = matched.first().map(|t| t.cover_url.clone()).unwrap_or_default();

    Ok(ResolveResult {
        kind: "import".into(),
        name,
        cover_url,
        tracks: matched,
        unmatched,
    })
}

fn looks_like_music_link(s: &str) -> bool {
    spotify::looks_like_spotify_url(s) || qobuz::looks_like_qobuz_url(s) || tidal::looks_like_tidal_url(s)
}

fn looks_like_isrc(s: &str) -> bool {
    let b = s.trim().as_bytes();
    b.len() == 12
        && b[0..2].iter().all(|c| c.is_ascii_alphabetic())
        && b[2..5].iter().all(|c| c.is_ascii_alphanumeric())
        && b[5..12].iter().all(|c| c.is_ascii_digit())
}

fn detect_delimiter(header: &str) -> char {
    let mut best = (',', 0usize);
    for d in [',', ';', '\t', '|'] {
        let count = split_csv_line(header, d).len();
        if count > best.1 {
            best = (d, count);
        }
    }
    best.0
}

fn split_csv_line(line: &str, delim: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = line.chars().peekable();
    let mut in_quotes = false;
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' && cur.trim().is_empty() {
            in_quotes = true;
            cur.clear();
        } else if c == delim {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    out.push(cur);
    out
}

fn classify_header(raw: &str) -> Option<&'static str> {
    let key: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    match key.as_str() {
        "trackuri" | "trackurl" | "spotifyuri" | "spotifyurl" | "url" | "uri" | "link" => Some("link"),
        "isrc" => Some("isrc"),
        "trackname" | "title" | "song" | "songname" | "track" | "titolo" | "brano" | "titre" | "name" => Some("title"),
        "artistnames" | "artistname" | "artist" | "artists" | "performer" | "artista" => Some("artist"),
        "albumname" | "album" | "release" => Some("album"),
        "durationms" | "trackdurationms" | "trackduration" | "duration" | "length" => Some("duration"),
        _ => None,
    }
}

fn parse_duration_ms(raw: &str) -> u64 {
    let t = raw.trim();
    if t.is_empty() {
        return 0;
    }
    if let Some((m, s)) = t.split_once(':') {
        let mins = m.trim().parse::<u64>().unwrap_or(0);
        let secs = s.trim().parse::<f64>().unwrap_or(0.0);
        return mins * 60_000 + (secs * 1000.0).round() as u64;
    }
    if let Ok(n) = t.parse::<u64>() {
        // Values > 3000 are almost certainly already milliseconds (e.g. Exportify Duration (ms)).
        return if n > 3000 { n } else { n * 1000 };
    }
    0
}

fn split_artist_title(display: &str) -> (String, String) {
    for sep in [" - ", " – ", " — "] {
        if let Some((a, t)) = display.split_once(sep) {
            let a = a.trim();
            let t = t.trim();
            if !a.is_empty() && !t.is_empty() {
                return (a.to_owned(), t.to_owned());
            }
        }
    }
    (String::new(), display.trim().to_owned())
}

fn stem_from_path(path: &str) -> String {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let stem = match base.rfind('.') {
        Some(i) if i > 0 => &base[..i],
        _ => base,
    };
    // Strip leading track numbers like "01 - " or "03. ".
    let trimmed = stem.trim();
    let stripped = trimmed
        .trim_start_matches(|c: char| c.is_ascii_digit())
        .trim_start_matches(['.', '-', ' ']);
    if stripped.len() >= 2 && stripped.len() < trimmed.len() {
        stripped.to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_exportify_csv() {
        let csv = "\"Track URI\",\"Track Name\",\"Artist Name(s)\",\"Album Name\",\"ISRC\",\"Duration (ms)\"\n\
                   \"spotify:track:4uLU6hMCjMI75M1A2tKUQC\",\"Never Gonna Give You Up\",\"Rick Astley\",\"Whenever You Need Somebody\",\"GBARL9300135\",\"213573\"\n";
        let rows = parse_playlist_text("favorites.csv", csv);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].link, "spotify:track:4uLU6hMCjMI75M1A2tKUQC");
        assert_eq!(rows[0].title, "Never Gonna Give You Up");
        assert_eq!(rows[0].artist, "Rick Astley");
        assert_eq!(rows[0].isrc, "GBARL9300135");
        assert_eq!(rows[0].duration_ms, 213_573);
    }

    #[test]
    fn parses_semicolon_soundiiz_and_m3u8() {
        let csv = "Titolo;Artista;Album\nEverlong;Foo Fighters;The Colour and the Shape\n";
        let rows = parse_playlist_text("list.csv", csv);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "Everlong");
        assert_eq!(rows[0].artist, "Foo Fighters");

        let m3u = "#EXTM3U\n#EXTINF:250,Foo Fighters - Everlong\nD:\\OldDrive\\02 - Foo Fighters - Everlong.mp3\n";
        let rows = parse_playlist_text("roadtrip.m3u8", m3u);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].artist, "Foo Fighters");
        assert_eq!(rows[0].title, "Everlong");
        assert_eq!(rows[0].duration_ms, 250_000);
    }
}
