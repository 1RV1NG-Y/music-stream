//! Qobuz search, link resolution, and direct lossless FLAC downloads (16-bit default, optional 24-bit).
//! Supports optional custom `qobuz-rest-api` endpoints with fallback to `api.zarz.moe/v2/dl/qbz`.

use std::{
    path::Path,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use super::{
    DEFAULT_USER_AGENT, Quality, RemoteTrack, ResolveResult, VerifyCallback, check_cancel,
    parse_year, score_candidate,
    zarz::{ZarzSession, extract_error_message, sleep_cancel},
};

const QOBUZ_PUBLIC_BASE: &str = "https://www.qobuz.com/api.json/0.2";
const QOBUZ_WIDGET_APP_ID: &str = "735532640";
const QOBUZ_API_APP_ID: &str = "798273057";

pub struct QobuzClient {
    client: reqwest::Client,
    session: Arc<ZarzSession>,
}

impl QobuzClient {
    pub fn new(client: reqwest::Client, session: Arc<ZarzSession>) -> Self {
        Self { client, session }
    }

    /// Searches Qobuz via its public widget endpoint (no signed session required).
    pub async fn search_public_tracks(&self, query: &str, limit: usize) -> Result<Vec<RemoteTrack>> {
        let mut u = url::Url::parse(&format!("{QOBUZ_PUBLIC_BASE}/track/search"))?;
        u.query_pairs_mut()
            .append_pair("query", query)
            .append_pair("limit", &limit.clamp(1, 50).to_string())
            .append_pair("offset", "0");
        let resp = self
            .client
            .get(u)
            .header("Accept", "application/json")
            .header("X-App-Id", QOBUZ_WIDGET_APP_ID)
            .header("User-Agent", DEFAULT_USER_AGENT)
            .send()
            .await
            .context("searching Qobuz")?;
        if !resp.status().is_success() {
            bail!("Qobuz search returned HTTP {}", resp.status());
        }
        let body: Value = resp.json().await?;
        Ok(parse_track_list(&body))
    }

    /// Searches Qobuz via signed gateway first (when already authenticated), then public fallback.
    async fn search_tracks_for_match(
        &self,
        query: &str,
        limit: usize,
        cancel: &AtomicBool,
        on_verify: Option<VerifyCallback>,
    ) -> Result<Vec<RemoteTrack>> {
        check_cancel(cancel)?;
        // Try public search first — fast and avoids forcing a verification prompt during lookup.
        if let Ok(tracks) = self.search_public_tracks(query, limit).await {
            if !tracks.is_empty() {
                return Ok(tracks);
            }
        }
        let mut rel = url::Url::parse("https://api.zarz.moe/v2/qbz/track/search")?;
        rel.query_pairs_mut()
            .append_pair("query", query)
            .append_pair("limit", &limit.clamp(1, 50).to_string())
            .append_pair("offset", "0")
            .append_pair("app_id", QOBUZ_API_APP_ID);
        let path_with_query = format!(
            "{}?{}",
            rel.path().trim_start_matches("/v2"),
            rel.query().unwrap_or("")
        );
        let resp = self
            .session
            .signed_fetch("GET", &path_with_query, None, &[], cancel, on_verify)
            .await?;
        if resp.status != 200 {
            bail!("Qobuz catalog lookup returned HTTP {}", resp.status);
        }
        let body: Value = serde_json::from_str(&resp.body)?;
        Ok(parse_track_list(&body))
    }

    pub async fn resolve_url(&self, raw: &str, cancel: &AtomicBool) -> Result<ResolveResult> {
        check_cancel(cancel)?;
        let (kind, id) = parse_qobuz_url(raw).context("Unrecognized Qobuz link")?;
        match kind {
            "track" => {
                let mut u = url::Url::parse(&format!("{QOBUZ_PUBLIC_BASE}/track/get"))?;
                u.query_pairs_mut().append_pair("track_id", &id);
                let resp = self
                    .client
                    .get(u)
                    .header("X-App-Id", QOBUZ_WIDGET_APP_ID)
                    .send()
                    .await?;
                if !resp.status().is_success() {
                    bail!("Qobuz track lookup returned HTTP {}", resp.status());
                }
                let body: Value = resp.json().await?;
                let track = parse_track(&body, None).context("Qobuz track not found")?;
                Ok(ResolveResult {
                    kind: "track".into(),
                    name: track.title.clone(),
                    cover_url: track.cover_url.clone(),
                    tracks: vec![track],
                    unmatched: vec![],
                })
            }
            "album" => {
                let mut u = url::Url::parse(&format!("{QOBUZ_PUBLIC_BASE}/album/get"))?;
                u.query_pairs_mut().append_pair("album_id", &id);
                let resp = self
                    .client
                    .get(u)
                    .header("X-App-Id", QOBUZ_WIDGET_APP_ID)
                    .send()
                    .await?;
                if !resp.status().is_success() {
                    bail!("Qobuz album lookup returned HTTP {}", resp.status());
                }
                let body: Value = resp.json().await?;
                let name = body.get("title").and_then(|v| v.as_str()).unwrap_or("Album").to_owned();
                let cover = album_image(&body);
                let mut tracks = Vec::new();
                for item in body.pointer("/tracks/items").and_then(|v| v.as_array()).into_iter().flatten() {
                    if let Some(t) = parse_track(item, Some(&body)) {
                        tracks.push(t);
                    }
                }
                Ok(ResolveResult {
                    kind: "album".into(),
                    name,
                    cover_url: cover,
                    tracks,
                    unmatched: vec![],
                })
            }
            "playlist" => {
                let mut u = url::Url::parse(&format!("{QOBUZ_PUBLIC_BASE}/playlist/get"))?;
                u.query_pairs_mut()
                    .append_pair("playlist_id", &id)
                    .append_pair("extra", "tracks")
                    .append_pair("limit", "500")
                    .append_pair("offset", "0");
                let resp = self
                    .client
                    .get(u)
                    .header("X-App-Id", QOBUZ_WIDGET_APP_ID)
                    .send()
                    .await?;
                if !resp.status().is_success() {
                    bail!("Qobuz playlist lookup returned HTTP {}", resp.status());
                }
                let body: Value = resp.json().await?;
                let name = body.get("name").and_then(|v| v.as_str()).unwrap_or("Playlist").to_owned();
                let cover = body
                    .pointer("/images300/0")
                    .or_else(|| body.pointer("/images/0"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned();
                let tracks = parse_track_list(&body);
                Ok(ResolveResult {
                    kind: "playlist".into(),
                    name,
                    cover_url: cover,
                    tracks,
                    unmatched: vec![],
                })
            }
            _ => bail!("Unsupported Qobuz URL"),
        }
    }

    /// Finds the Qobuz track ID for `track` and downloads its FLAC into `dest_part`.
    /// Returns `(provider_label, quality_label, bit_depth, sample_rate)`.
    #[allow(clippy::too_many_arguments)]
    pub async fn download_track<F>(
        &self,
        track: &RemoteTrack,
        quality: Quality,
        strict_quality: bool,
        custom_endpoint: &str,
        custom_api_key: &str,
        dest_part: &Path,
        cancel: &AtomicBool,
        on_progress: &F,
        on_verify: Option<VerifyCallback>,
    ) -> Result<(String, String, u32, u32)>
    where
        F: Fn(&str, u64, u64) + Send + Sync,
    {
        check_cancel(cancel)?;
        on_progress("Matching on Qobuz…", 0, 0);
        let qobuz_id = match track.qobuz_id.as_deref().filter(|s| !s.is_empty()) {
            Some(id) => id.to_owned(),
            None => self.find_track_id(track, cancel, on_verify.clone()).await?,
        };

        let codes = quality_chain(quality, strict_quality);
        let mut errors: Vec<String> = Vec::new();

        for &code in codes {
            check_cancel(cancel)?;
            // 1. Custom `qobuz-rest-api` endpoint first if configured.
            if !custom_endpoint.is_empty() {
                match self
                    .fetch_custom_url(custom_endpoint, custom_api_key, &qobuz_id, code)
                    .await
                {
                    Ok(info) => {
                        let label = quality_display(code, info.bit_depth, info.sample_rate);
                        on_progress(&format!("Downloading (Qobuz {label})…"), 0, 0);
                        match stream_flac(
                            &self.client,
                            &info.url,
                            dest_part,
                            track.duration_ms,
                            cancel,
                            &|done, total| on_progress(&format!("Downloading (Qobuz {label})…"), done, total),
                        )
                        .await
                        {
                            Ok(()) => {
                                return Ok((
                                    "Qobuz (custom)".into(),
                                    label,
                                    info.bit_depth,
                                    info.sample_rate,
                                ));
                            }
                            Err(e) => {
                                if cancel.load(std::sync::atomic::Ordering::Acquire) {
                                    return Err(e);
                                }
                                errors.push(format!("{e:#}"));
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!("custom Qobuz endpoint failed: {e:#}");
                        errors.push(format!("{e:#}"));
                    }
                }
            }

            // 2. Default `api.zarz.moe/v2/dl/qbz` signed endpoint.
            match self
                .fetch_zarz_url(&qobuz_id, code, cancel, on_verify.clone())
                .await
            {
                Ok(info) => {
                    let label = quality_display(code, info.bit_depth, info.sample_rate);
                    on_progress(&format!("Downloading (Qobuz {label})…"), 0, 0);
                    match stream_flac(
                        &self.client,
                        &info.url,
                        dest_part,
                        track.duration_ms,
                        cancel,
                        &|done, total| on_progress(&format!("Downloading (Qobuz {label})…"), done, total),
                    )
                    .await
                    {
                        Ok(()) => {
                            return Ok(("Qobuz".into(), label, info.bit_depth, info.sample_rate));
                        }
                        Err(e) => {
                            if cancel.load(std::sync::atomic::Ordering::Acquire) {
                                return Err(e);
                            }
                            errors.push(format!("{e:#}"));
                        }
                    }
                }
                Err(e) => {
                    if cancel.load(std::sync::atomic::Ordering::Acquire) {
                        return Err(e);
                    }
                    errors.push(format!("{e:#}"));
                }
            }
        }

        bail!(
            "{}",
            if errors.is_empty() {
                "Qobuz download unavailable".to_owned()
            } else {
                errors.join("; ")
            }
        )
    }

    async fn find_track_id(
        &self,
        track: &RemoteTrack,
        cancel: &AtomicBool,
        on_verify: Option<VerifyCallback>,
    ) -> Result<String> {
        let mut queries: Vec<String> = Vec::new();
        if !track.isrc.is_empty() {
            queries.push(track.isrc.clone());
        }
        let primary_artist = track.artist.split([',', ';']).next().unwrap_or(&track.artist).trim();
        let combined = format!("{} {}", track.title, primary_artist).trim().to_owned();
        if !combined.is_empty() {
            queries.push(combined);
        }
        if !track.album.is_empty() {
            let with_album = format!("{} {}", track.title, track.album).trim().to_owned();
            if !queries.contains(&with_album) {
                queries.push(with_album);
            }
        }

        let mut best: Option<(f64, String)> = None;
        for q in queries {
            check_cancel(cancel)?;
            let Ok(candidates) = self.search_tracks_for_match(&q, 12, cancel, on_verify.clone()).await else {
                continue;
            };
            for cand in &candidates {
                let Some(qid) = cand.qobuz_id.as_deref() else { continue };
                let s = score_candidate(
                    &track.title,
                    &track.artist,
                    &track.album,
                    track.duration_ms,
                    &track.isrc,
                    cand,
                );
                if s >= 0.99 {
                    return Ok(qid.to_owned());
                }
                if s >= 0.65 && best.as_ref().is_none_or(|(bs, _)| s > *bs) {
                    best = Some((s, qid.to_owned()));
                }
            }
            if best.as_ref().is_some_and(|(s, _)| *s >= 0.85) {
                break;
            }
        }
        best.map(|(_, id)| id)
            .context("Track not found on Qobuz")
    }

    async fn fetch_custom_url(
        &self,
        endpoint: &str,
        api_key: &str,
        track_id: &str,
        quality_code: &str,
    ) -> Result<DownloadLink> {
        let q = match quality_code {
            "27" => "hi96",
            "7" => "hi24",
            _ => "flac",
        };
        let url = format!("{endpoint}/download-url/{track_id}?quality={q}");
        let mut req = self.client.get(&url).header("Accept", "application/json");
        if !api_key.is_empty() {
            req = req.header("X-API-Key", api_key);
        }
        let resp = req.send().await.context("custom Qobuz endpoint request failed")?;
        if !resp.status().is_success() {
            bail!("custom Qobuz endpoint returned HTTP {}", resp.status());
        }
        let body: Value = resp.json().await?;
        parse_download_payload(&body)
    }

    async fn fetch_zarz_url(
        &self,
        track_id: &str,
        quality_code: &str,
        cancel: &AtomicBool,
        on_verify: Option<VerifyCallback>,
    ) -> Result<DownloadLink> {
        let track_url = format!("https://open.qobuz.com/track/{track_id}");
        let quality_str = match quality_code {
            "27" => "hi-res-max",
            "7" => "hi-res",
            _ => "cd",
        };
        let mut ticket = String::new();
        let mut last_err = None;

        for attempt in 0..3u32 {
            check_cancel(cancel)?;
            if ticket.is_empty() {
                ticket = self
                    .session
                    .mint_ticket("qbz", "track", &track_url, cancel, on_verify.clone())
                    .await?;
            }
            let body = json!({
                "quality": quality_str,
                "upload_to_r2": false,
                "id": track_id,
                "type": "track",
                "url": track_url,
            });
            let resp = self
                .session
                .signed_fetch(
                    "POST",
                    "/dl/qbz",
                    Some(&body),
                    &[("X-Zarz-Ticket", ticket.as_str())],
                    cancel,
                    on_verify.clone(),
                )
                .await?;
            if resp.status == 200 {
                let payload: Value = serde_json::from_str(&resp.body).context("parsing Qobuz download JSON")?;
                return parse_download_payload(&payload);
            }
            let detail = extract_error_message(&resp.body);
            let err = anyhow::anyhow!(
                "Qobuz API HTTP {}{}",
                resp.status,
                if detail.is_empty() { String::new() } else { format!(": {detail}") }
            );
            last_err = Some(err);
            ticket.clear();
            if (resp.status == 429 || resp.status >= 500) && attempt < 2 {
                let wait = resp.retry_after_secs.max(1 << attempt).min(15);
                sleep_cancel(Duration::from_secs(wait), cancel).await?;
                continue;
            }
            break;
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("Qobuz download failed")))
    }
}

struct DownloadLink {
    url: String,
    bit_depth: u32,
    sample_rate: u32,
}

fn parse_download_payload(payload: &Value) -> Result<DownloadLink> {
    if let Some(err) = payload.get("error").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) {
        bail!("{}", err.trim());
    }
    if payload.get("success").and_then(|v| v.as_bool()) == Some(false) {
        let msg = payload.get("message").and_then(|v| v.as_str()).unwrap_or("Qobuz download unavailable");
        bail!("{msg}");
    }
    let nested = payload.get("data").unwrap_or(&Value::Null);
    let url = ["download_url", "url", "link"]
        .into_iter()
        .find_map(|k| payload.get(k).or_else(|| nested.get(k)).and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("No download URL in Qobuz response")?;

    let bit_depth = payload
        .get("bit_depth")
        .or_else(|| nested.get("bit_depth"))
        .and_then(|v| v.as_u64())
        .unwrap_or(16) as u32;
    let mut sample_rate = payload
        .get("sampling_rate")
        .or_else(|| nested.get("sampling_rate"))
        .and_then(|v| v.as_f64())
        .unwrap_or(44_100.0);
    if sample_rate > 0.0 && sample_rate < 1000.0 {
        sample_rate *= 1000.0;
    }
    Ok(DownloadLink {
        url: url.to_owned(),
        bit_depth,
        sample_rate: sample_rate.round() as u32,
    })
}

fn quality_chain(quality: Quality, strict: bool) -> &'static [&'static str] {
    match (quality, strict) {
        (Quality::Lossless16, _) => &["6"],
        (Quality::HiRes24, true) => &["7"],
        (Quality::HiRes24, false) => &["7", "6"],
        (Quality::HiResMax, true) => &["27", "7"],
        (Quality::HiResMax, false) => &["27", "7", "6"],
    }
}

fn quality_display(code: &str, bit_depth: u32, sample_rate: u32) -> String {
    if bit_depth > 0 && sample_rate > 0 {
        let khz = sample_rate as f64 / 1000.0;
        if (khz - khz.round()).abs() < 0.05 {
            return format!("{bit_depth}-bit/{:.0}kHz", khz);
        }
        return format!("{bit_depth}-bit/{khz:.1}kHz");
    }
    match code {
        "27" => "24-bit Max".into(),
        "7" => "24-bit".into(),
        _ => "16-bit FLAC".into(),
    }
}

/// Streams a direct `.flac` URL to `dest_part`, verifies `fLaC` magic, and reports progress.
pub(crate) async fn stream_flac<F>(
    client: &reqwest::Client,
    url: &str,
    dest_part: &Path,
    expected_duration_ms: u64,
    cancel: &AtomicBool,
    on_progress: &F,
) -> Result<()>
where
    F: Fn(u64, u64) + Send + Sync,
{
    check_cancel(cancel)?;
    let resp = client
        .get(url)
        .header("User-Agent", DEFAULT_USER_AGENT)
        .send()
        .await
        .context("downloading audio stream")?;
    if !resp.status().is_success() {
        bail!("Audio download returned HTTP {}", resp.status());
    }
    let total = resp.content_length().unwrap_or(0);
    let mut file = tokio::fs::File::create(dest_part)
        .await
        .with_context(|| format!("creating {}", dest_part.display()))?;
    let mut stream = resp.bytes_stream();
    let mut done = 0u64;
    let mut first_four = [0u8; 4];
    let mut header_filled = 0usize;

    while let Some(chunk) = stream.next().await {
        check_cancel(cancel)?;
        let chunk = chunk.context("reading audio stream")?;
        if header_filled < 4 {
            let take = (4 - header_filled).min(chunk.len());
            first_four[header_filled..header_filled + take].copy_from_slice(&chunk[..take]);
            header_filled += take;
        }
        file.write_all(&chunk).await?;
        done += chunk.len() as u64;
        on_progress(done, total);
    }
    file.flush().await?;
    drop(file);

    if header_filled < 4 || &first_four != b"fLaC" {
        let _ = std::fs::remove_file(dest_part);
        bail!("Downloaded file was not a valid FLAC stream");
    }
    // Reject obvious 30-second preview clips when the full song is significantly longer.
    if expected_duration_ms > 75_000 && done < 1_200_000 {
        let _ = std::fs::remove_file(dest_part);
        bail!("Provider returned a short preview instead of the full track");
    }
    Ok(())
}

pub fn looks_like_qobuz_url(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    lower.contains("qobuz.com/") || lower.starts_with("qobuz:")
}

fn parse_qobuz_url(raw: &str) -> Option<(&'static str, String)> {
    let trimmed = raw.trim();
    let parsed = url::Url::parse(trimmed).ok()?;
    let segs: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    for win in segs.windows(2) {
        match win[0].to_ascii_lowercase().as_str() {
            "track" if win[1].chars().all(|c| c.is_ascii_digit()) => {
                return Some(("track", win[1].to_owned()));
            }
            "album" => return Some(("album", win[1].to_owned())),
            "playlist" if win[1].chars().all(|c| c.is_ascii_digit()) => {
                return Some(("playlist", win[1].to_owned()));
            }
            _ => {}
        }
    }
    None
}

fn parse_track_list(body: &Value) -> Vec<RemoteTrack> {
    let items = body
        .pointer("/tracks/items")
        .or_else(|| body.pointer("/data/tracks/items"))
        .and_then(|v| v.as_array());
    items
        .into_iter()
        .flatten()
        .filter_map(|item| parse_track(item, None))
        .collect()
}

fn parse_track(raw: &Value, album_override: Option<&Value>) -> Option<RemoteTrack> {
    let id = raw
        .get("id")
        .and_then(|v| v.as_u64().map(|n| n.to_string()).or_else(|| v.as_str().map(ToOwned::to_owned)))?;
    let mut title = raw.get("title").and_then(|v| v.as_str()).unwrap_or("").trim().to_owned();
    if title.is_empty() {
        return None;
    }
    if let Some(ver) = raw.get("version").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
        if !title.to_lowercase().contains(&ver.to_lowercase()) {
            title = format!("{title} ({ver})");
        }
    }
    let album_obj = album_override.or_else(|| raw.get("album")).unwrap_or(&Value::Null);
    let artist = raw
        .pointer("/performer/name")
        .or_else(|| album_obj.pointer("/artist/name"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    let album = album_obj
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    let album_artist = album_obj
        .pointer("/artist/name")
        .and_then(|v| v.as_str())
        .unwrap_or(&artist)
        .trim()
        .to_owned();
    let duration_ms = raw.get("duration").and_then(|v| v.as_u64()).unwrap_or(0) * 1000;
    let isrc = raw.get("isrc").and_then(|v| v.as_str()).unwrap_or("").trim().to_uppercase();
    let release_date = album_obj
        .get("release_date_original")
        .or_else(|| album_obj.get("release_date_stream"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    let genre = album_obj
        .pointer("/genre/name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_owned();

    Some(RemoteTrack {
        id: format!("qobuz:{id}"),
        title,
        artist,
        album,
        album_artist,
        track_number: raw.get("track_number").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
        total_tracks: album_obj.get("tracks_count").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
        disc_number: raw.get("media_number").and_then(|v| v.as_u64()).unwrap_or(1).max(1) as u32,
        total_discs: album_obj.get("media_count").and_then(|v| v.as_u64()).unwrap_or(1).max(1) as u32,
        year: parse_year(&release_date),
        release_date,
        genre,
        duration_ms,
        isrc,
        cover_url: album_image(album_obj),
        source_url: format!("https://open.qobuz.com/track/{id}"),
        source: "qobuz".into(),
        spotify_id: None,
        qobuz_id: Some(id),
        tidal_id: None,
    })
}

fn album_image(album: &Value) -> String {
    let raw = album
        .pointer("/image/large")
        .or_else(|| album.pointer("/image/medium"))
        .or_else(|| album.pointer("/image/small"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    // Qobuz `_600.jpg` URLs serve full-res when upgraded to `_org.jpg`, or `_600.jpg` works reliably.
    raw.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_qobuz_download_payload() {
        let v = json!({
            "download_url": "https://streaming-qobuz-std.akamaized.net/file.flac",
            "bit_depth": 16,
            "sampling_rate": 44.1
        });
        let info = parse_download_payload(&v).unwrap();
        assert_eq!(info.url, "https://streaming-qobuz-std.akamaized.net/file.flac");
        assert_eq!(info.bit_depth, 16);
        assert_eq!(info.sample_rate, 44_100);
    }
}
