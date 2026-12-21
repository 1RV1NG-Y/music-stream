//! Writes Vorbis Comments, front cover artwork, and synced LRC lyrics into downloaded FLAC files
//! using `lofty` (already a dependency of `musicstream-core`).

use std::path::Path;

use anyhow::{Context, Result};
use lofty::{
    config::WriteOptions,
    picture::{MimeType, Picture, PictureType},
    prelude::*,
    tag::{ItemKey, Tag, TagType},
};
use serde_json::Value;

use super::RemoteTrack;

/// Downloads cover artwork + synced LRCLib lyrics (if enabled) and writes complete tags into `path`.
pub async fn tag_flac(
    client: &reqwest::Client,
    path: &Path,
    track: &RemoteTrack,
    embed_lyrics: bool,
) -> Result<()> {
    let cover_fut = fetch_cover(client, &track.cover_url);
    let lyrics_fut = async {
        if embed_lyrics {
            fetch_lrclib(client, track).await
        } else {
            None
        }
    };
    let (cover, lyrics) = tokio::join!(cover_fut, lyrics_fut);

    let path = path.to_owned();
    let track = track.clone();
    tokio::task::spawn_blocking(move || write_tags_sync(&path, &track, cover, lyrics))
        .await
        .context("tagger task panicked")?
}

fn write_tags_sync(
    path: &Path,
    track: &RemoteTrack,
    cover: Option<(Vec<u8>, MimeType)>,
    lyrics: Option<String>,
) -> Result<()> {
    let mut tagged = lofty::probe::Probe::open(path)
        .with_context(|| format!("opening {}", path.display()))?
        .guess_file_type()
        .with_context(|| format!("detecting format of {}", path.display()))?
        .read()
        .with_context(|| format!("reading {}", path.display()))?;
    let tag_type = tagged.primary_tag_type();
    if tagged.tag(tag_type).is_none() {
        tagged.insert_tag(Tag::new(tag_type));
    }
    let tag = tagged
        .tag_mut(tag_type)
        .context("no writable tag container")?;

    if !track.title.trim().is_empty() {
        tag.set_title(track.title.trim().to_owned());
    }
    if !track.artist.trim().is_empty() {
        tag.set_artist(track.artist.trim().to_owned());
    }
    if !track.album.trim().is_empty() {
        tag.set_album(track.album.trim().to_owned());
    }
    let album_artist = if !track.album_artist.trim().is_empty() {
        track.album_artist.trim()
    } else {
        track.artist.trim()
    };
    if !album_artist.is_empty() {
        tag.insert_text(ItemKey::AlbumArtist, album_artist.to_owned());
    }
    if track.track_number > 0 {
        tag.set_track(track.track_number);
    }
    if track.total_tracks > 0 {
        tag.set_track_total(track.total_tracks);
    }
    if track.disc_number > 0 {
        tag.set_disk(track.disc_number);
    }
    if track.total_discs > 0 {
        tag.set_disk_total(track.total_discs);
    }
    if let Some(year) = track.year {
        tag.insert_text(ItemKey::Year, year.to_string());
    }
    if !track.release_date.trim().is_empty() {
        tag.insert_text(ItemKey::RecordingDate, track.release_date.trim().to_owned());
    }
    if !track.genre.trim().is_empty() {
        tag.set_genre(track.genre.trim().to_owned());
    }
    if !track.isrc.trim().is_empty() {
        tag.insert_text(ItemKey::Isrc, track.isrc.trim().to_uppercase());
    }
    if let Some(lyrics) = lyrics.filter(|l| !l.trim().is_empty()) {
        // `core/src/library.rs::read_lyrics` reads `ItemKey::Lyrics` first (preferring timed LRC).
        tag.remove_key(ItemKey::Lyrics);
        tag.insert_text(ItemKey::Lyrics, lyrics);
    }
    if let Some((bytes, mime)) = cover {
        // Keep only our clean front cover so embedded pictures don't duplicate.
        tag.remove_picture_type(PictureType::CoverFront);
        let pic = Picture::unchecked(bytes)
            .pic_type(PictureType::CoverFront)
            .mime_type(mime)
            .build();
        tag.push_picture(pic);
    }
    // Ensure VorbisComments on FLAC even if the file started completely bare.
    let _ = TagType::VorbisComments;
    tagged
        .save_to_path(path, WriteOptions::default())
        .with_context(|| format!("writing tags to {}", path.display()))?;
    Ok(())
}

async fn fetch_cover(client: &reqwest::Client, url: &str) -> Option<(Vec<u8>, MimeType)> {
    let url = url.trim();
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return None;
    }
    let resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    if bytes.len() < 128 || bytes.len() > 15 * 1024 * 1024 {
        return None;
    }
    let mime = if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        MimeType::Jpeg
    } else if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        MimeType::Png
    } else {
        return None;
    };
    Some((bytes.to_vec(), mime))
}

async fn fetch_lrclib(client: &reqwest::Client, track: &RemoteTrack) -> Option<String> {
    if track.title.trim().is_empty() || track.artist.trim().is_empty() {
        return None;
    }
    let primary_artist = track.artist.split([',', ';']).next().unwrap_or(&track.artist).trim();

    // 1. Exact lookup via /api/get
    if let Ok(mut u) = url::Url::parse("https://lrclib.net/api/get") {
        {
            let mut qp = u.query_pairs_mut();
            qp.append_pair("track_name", track.title.trim());
            qp.append_pair("artist_name", primary_artist);
            if !track.album.trim().is_empty() {
                qp.append_pair("album_name", track.album.trim());
            }
            if track.duration_ms > 0 {
                qp.append_pair("duration", &(track.duration_ms / 1000).to_string());
            }
        }
        if let Ok(resp) = client
            .get(u)
            .header("User-Agent", "music-stream/0.1 (https://github.com/1RV1NG-Y/music-stream)")
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(v) = resp.json::<Value>().await {
                    if let Some(lrc) = pick_lrclib_text(&v) {
                        return Some(lrc);
                    }
                }
            }
        }
    }

    // 2. Fallback via /api/search
    let mut u = url::Url::parse("https://lrclib.net/api/search").ok()?;
    u.query_pairs_mut()
        .append_pair("track_name", track.title.trim())
        .append_pair("artist_name", primary_artist);
    let resp = client
        .get(u)
        .header("User-Agent", "music-stream/0.1 (https://github.com/1RV1NG-Y/music-stream)")
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let items: Vec<Value> = resp.json().await.ok()?;
    let expected_s = (track.duration_ms / 1000) as f64;
    // Prefer synced lyrics whose duration is closest (within 6 s if duration is known).
    let mut best: Option<(i32, String)> = None;
    for item in &items {
        let dur = item.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
        if expected_s > 0.0 && dur > 0.0 && (dur - expected_s).abs() > 6.0 {
            continue;
        }
        if let Some(synced) = item.get("syncedLyrics").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
            let penalty = if expected_s > 0.0 { (dur - expected_s).abs() as i32 } else { 0 };
            let rank = 100 - penalty;
            if best.as_ref().is_none_or(|(b, _)| rank > *b) {
                best = Some((rank, synced.to_owned()));
            }
        } else if let Some(plain) = item.get("plainLyrics").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
            let rank = 10;
            if best.as_ref().is_none_or(|(b, _)| rank > *b) {
                best = Some((rank, plain.to_owned()));
            }
        }
    }
    best.map(|(_, l)| l)
}

fn pick_lrclib_text(v: &Value) -> Option<String> {
    v.get("syncedLyrics")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            v.get("plainLyrics")
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(ToOwned::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{Library, Root, hex, read_lyrics};

    /// Minimal valid FLAC with STREAMINFO only (no VorbisComment or Picture blocks — just like raw
    /// Qobuz streams before tagging).
    fn write_bare_flac(path: &Path) {
        let mut f = Vec::new();
        f.extend_from_slice(b"fLaC");
        let mut si = vec![0x10, 0x00, 0x10, 0x00, 0, 0, 0, 0, 0, 0];
        let packed: u64 = (44100u64 << 44) | (1u64 << 41) | (15u64 << 36) | (44100u64 * 10);
        si.extend_from_slice(&packed.to_be_bytes());
        si.extend_from_slice(&[0; 16]);
        f.push(0x80); // last metadata block, STREAMINFO
        f.extend_from_slice(&(si.len() as u32).to_be_bytes()[1..]);
        f.extend_from_slice(&si);
        f.extend(vec![0u8; 4096]);
        std::fs::write(path, f).unwrap();
    }

    fn tiny_jpeg() -> Vec<u8> {
        let img = image::RgbImage::from_fn(32, 32, |x, y| image::Rgb([(x * 8) as u8, (y * 8) as u8, 200]));
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85)
            .encode_image(&img)
            .unwrap();
        assert!(out.starts_with(&[0xFF, 0xD8, 0xFF]));
        out
    }

    #[test]
    fn write_tags_and_cover_roundtrip_through_library() {
        let (lib_dir, music_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let flac = music_dir.path().join("dl-test.flac");
        write_bare_flac(&flac);

        let track = RemoteTrack {
            title: "Speedboat Sunset".into(),
            artist: "Justice, Grand Theft Auto VI".into(),
            album: "GTAVI Original Score".into(),
            album_artist: "Justice".into(),
            track_number: 3,
            total_tracks: 12,
            disc_number: 1,
            total_discs: 1,
            year: Some(2026),
            release_date: "2026-05-26".into(),
            genre: "Electronic".into(),
            isrc: "US1234567890".into(),
            ..Default::default()
        };
        let lrc = "[00:01.00] Hello Vice City\n[00:05.50] Neon sunset".to_owned();

        write_tags_sync(&flac, &track, Some((tiny_jpeg(), MimeType::Jpeg)), Some(lrc.clone())).unwrap();

        let lib = Library::open(
            lib_dir.path().to_owned(),
            vec![Root { volume: "external_primary".into(), path: music_dir.path().to_owned() }],
        )
        .unwrap();
        let report = lib.scan().unwrap();
        assert_eq!(report.tracks, 1);

        let idx = lib.index();
        let scanned = &idx.tracks[0];
        assert_eq!(scanned.title, "Speedboat Sunset");
        assert_eq!(scanned.artist, "Justice, Grand Theft Auto VI");
        assert_eq!(scanned.album, "GTAVI Original Score");
        assert_eq!(scanned.album_artist, "Justice");
        assert_eq!(scanned.track, 3);
        assert_eq!(scanned.disc, 1);
        assert_eq!(scanned.year, 2026);
        assert_eq!(scanned.genre, "Electronic");
        let art = scanned.art.expect("embedded FLAC cover art must be read by Library::scan");
        assert!(lib_dir.path().join("art").join(hex(&art)).exists());
        assert_eq!(read_lyrics(&flac, false).as_deref(), Some(lrc.as_str()));
    }
}
