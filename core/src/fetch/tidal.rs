//! Tidal search, link resolution, and direct 16-bit FLAC (`LOSSLESS`) fallback downloads.
//! Supports optional custom `hifi-api` endpoints with fallback to `api.zarz.moe/v2/dl/tid`.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use super::{
    DEFAULT_USER_AGENT, RemoteTrack, ResolveResult, VerifyCallback, check_cancel, fmp4, hex_random_8,
    parse_year,
    qobuz::stream_flac,
    score_candidate,
    zarz::{ZarzSession, extract_error_message, sleep_cancel},
};

const TIDAL_API: &str = "https://tidal.com/v1";
const TIDAL_AUTH_URL: &str = "https://auth.tidal.com/v1/oauth2/token";
const TIDAL_WEB_CLIENT_ID: &str = "txNoH4kkV41MfH25";
const TIDAL_WEB_CLIENT_KEY: &str = "dQjy0MinCEvxi1O4UmxvxWnDjt4cgHBPw8ll6nYBk98=";
const TIDAL_PUBLIC_TOKENS: &[&str] = &["CzET4vdadNUFQ5JU", "49YxDN9a2aFV6RTG"];

struct WebToken {
    token: String,
    expires_at: Instant,
}

pub struct TidalClient {
    client: reqwest::Client,
    session: Arc<ZarzSession>,
    web_token: Mutex<Option<WebToken>>,
}

impl TidalClient {
    pub fn new(client: reqwest::Client, session: Arc<ZarzSession>) -> Self {
        Self {
            client,
            session,
            web_token: Mutex::new(None),
        }
    }

    async fn get_web_token(&self) -> Option<String> {
        if let Some(cached) = self.web_token.lock().unwrap().as_ref() {
            if Instant::now() < cached.expires_at {
                return Some(cached.token.clone());
            }
        }
        let body = format!(
            "client_id={TIDAL_WEB_CLIENT_ID}&client_secret={}&grant_type=client_credentials",
            url::form_urlencoded::byte_serialize(TIDAL_WEB_CLIENT_KEY.as_bytes()).collect::<String>()
        );
        let resp = self
            .client
            .post(TIDAL_AUTH_URL)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("Accept", "application/json")
            .header("User-Agent", DEFAULT_USER_AGENT)
            .body(body)
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let data: Value = resp.json().await.ok()?;
        let tok = data.get("access_token")?.as_str()?.trim().to_owned();
        if tok.is_empty() {
            return None;
        }
        let ttl = data.get("expires_in").and_then(|v| v.as_u64()).unwrap_or(3600).saturating_sub(60).max(60);
        *self.web_token.lock().unwrap() = Some(WebToken {
            token: tok.clone(),
            expires_at: Instant::now() + Duration::from_secs(ttl),
        });
        Some(tok)
    }

    async fn get_api_json(&self, path: &str, extra: &[(&str, &str)]) -> Result<Value> {
        let mut u = url::Url::parse(&format!("{TIDAL_API}/{}", path.trim_start_matches('/')))?;
        {
            let mut qp = u.query_pairs_mut();
            qp.append_pair("countryCode", "US")
                .append_pair("locale", "en_US")
                .append_pair("deviceType", "BROWSER");
            for &(k, v) in extra {
                qp.append_pair(k, v);
            }
        }

        // Try visitor OAuth bearer token first (required for search since Nov 2026).
        if let Some(tok) = self.get_web_token().await {
            let resp = self
                .client
                .get(u.clone())
                .header("Authorization", format!("Bearer {tok}"))
                .header("Accept", "application/json")
                .header("User-Agent", DEFAULT_USER_AGENT)
                .send()
                .await;
            if let Ok(r) = resp {
                if r.status().is_success() {
                    return r.json().await.context("parsing Tidal JSON");
                }
            }
        }

        // Fall back to public web tokens.
        let mut last_status = 0u16;
        for &tok in TIDAL_PUBLIC_TOKENS {
            let resp = self
                .client
                .get(u.clone())
                .header("x-tidal-token", tok)
                .header("Accept", "application/json")
                .header("User-Agent", DEFAULT_USER_AGENT)
                .send()
                .await
                .context("contacting Tidal")?;
            last_status = resp.status().as_u16();
            if resp.status().is_success() {
                return resp.json().await.context("parsing Tidal JSON");
            }
        }
        bail!("Tidal API returned HTTP {last_status}")
    }

    pub async fn search_tracks(&self, query: &str, limit: usize) -> Result<Vec<RemoteTrack>> {
        let lim = limit.clamp(1, 50).to_string();
        let body = self
            .get_api_json("search/tracks", &[("query", query), ("limit", &lim), ("offset", "0")])
            .await?;
        let items = body.get("items").and_then(|v| v.as_array());
        Ok(items
            .into_iter()
            .flatten()
            .filter_map(parse_track)
            .collect())
    }

    pub async fn resolve_url(&self, raw: &str, cancel: &AtomicBool) -> Result<ResolveResult> {
        check_cancel(cancel)?;
        let (kind, id) = parse_tidal_url(raw).context("Unrecognized Tidal link")?;
        match kind {
            "track" => {
                let body = self.get_api_json(&format!("tracks/{id}"), &[]).await?;
                let track = parse_track(&body).context("Tidal track not found")?;
                Ok(ResolveResult {
                    kind: "track".into(),
                    name: track.title.clone(),
                    cover_url: track.cover_url.clone(),
                    tracks: vec![track],
                    unmatched: vec![],
                })
            }
            "album" => {
                let album = self.get_api_json(&format!("albums/{id}"), &[]).await?;
                let items = self
                    .get_api_json(&format!("albums/{id}/tracks"), &[("limit", "250"), ("offset", "0")])
                    .await?;
                let name = album.get("title").and_then(|v| v.as_str()).unwrap_or("Album").to_owned();
                let cover = tidal_cover(album.get("cover").and_then(|v| v.as_str()));
                let tracks = items
                    .get("items")
                    .and_then(|v| v.as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(parse_track)
                    .collect();
                Ok(ResolveResult {
                    kind: "album".into(),
                    name,
                    cover_url: cover,
                    tracks,
                    unmatched: vec![],
                })
            }
            "playlist" => {
                let pl = self.get_api_json(&format!("playlists/{id}"), &[]).await?;
                let items = self
                    .get_api_json(&format!("playlists/{id}/tracks"), &[("limit", "250"), ("offset", "0")])
                    .await?;
                let name = pl.get("title").and_then(|v| v.as_str()).unwrap_or("Playlist").to_owned();
                let cover = tidal_cover(pl.get("squareImage").or_else(|| pl.get("image")).and_then(|v| v.as_str()));
                let tracks = items
                    .get("items")
                    .and_then(|v| v.as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(parse_track)
                    .collect();
                Ok(ResolveResult {
                    kind: "playlist".into(),
                    name,
                    cover_url: cover,
                    tracks,
                    unmatched: vec![],
                })
            }
            _ => bail!("Unsupported Tidal URL"),
        }
    }

    /// Finds the Tidal track ID and downloads 16-bit FLAC (`LOSSLESS`) into `dest_dir`.
    /// Handles both direct BTS `.flac` streams and segmented DASH manifests (FLAC in
    /// fragmented MP4, unwrapped to plain `.flac`).
    /// Returns `(downloaded_path, ext, provider_label, quality_label, bit_depth, sample_rate)`.
    pub async fn download_track<F>(
        &self,
        track: &RemoteTrack,
        custom_endpoint: &str,
        dest_dir: &Path,
        cancel: &AtomicBool,
        on_progress: &F,
        on_verify: Option<VerifyCallback>,
    ) -> Result<(PathBuf, String, String, String, u32, u32)>
    where
        F: Fn(&str, u64, u64) + Send + Sync,
    {
        check_cancel(cancel)?;
        on_progress("Matching on Tidal…", 0, 0);
        let tidal_id = match track.tidal_id.as_deref().filter(|s| !s.is_empty()) {
            Some(id) => id.to_owned(),
            None => self.find_track_id(track, cancel).await?,
        };

        let mut last_err: Option<anyhow::Error> = None;

        // 1. Custom `hifi-api` mirror first if configured.
        if !custom_endpoint.is_empty() {
            match self.fetch_mirror_manifest(custom_endpoint, &tidal_id).await {
                Ok(manifest) => {
                    match self
                        .download_manifest(manifest, dest_dir, track.duration_ms, "16-bit/44.1kHz", cancel, on_progress)
                        .await
                    {
                        Ok((path, ext)) => {
                            return Ok((path, ext, "Tidal (custom)".into(), "16-bit/44.1kHz".into(), 16, 44_100));
                        }
                        Err(e) => last_err = Some(e),
                    }
                }
                Err(e) => last_err = Some(e),
            }
        }

        // 2. Default `api.zarz.moe/v2/dl/tid` signed endpoint (`LOSSLESS`).
        check_cancel(cancel)?;
        match self.fetch_zarz_manifest(&tidal_id, cancel, on_verify).await {
            Ok((manifest, bit_depth, sample_rate)) => {
                let label = format!("{bit_depth}-bit/{:.1}kHz", sample_rate as f64 / 1000.0);
                let (path, ext) = self
                    .download_manifest(manifest, dest_dir, track.duration_ms, &label, cancel, on_progress)
                    .await?;
                Ok((path, ext, "Tidal".into(), label, bit_depth, sample_rate))
            }
            Err(e) => match last_err {
                Some(first) => Err(anyhow::anyhow!("{first:#}; {e:#}")),
                None => Err(e),
            },
        }
    }

    async fn download_manifest<F>(
        &self,
        manifest: TidalManifest,
        dest_dir: &Path,
        duration_ms: u64,
        label: &str,
        cancel: &AtomicBool,
        on_progress: &F,
    ) -> Result<(PathBuf, String)>
    where
        F: Fn(&str, u64, u64) + Send + Sync,
    {
        match manifest {
            TidalManifest::DirectFlac(url) => {
                let path = dest_dir.join(format!("dl-{}.flac", hex_random_8()));
                on_progress(&format!("Downloading (Tidal {label})…"), 0, 0);
                if let Err(e) = stream_flac(
                    &self.client,
                    &url,
                    &path,
                    duration_ms,
                    cancel,
                    &|done, total| on_progress(&format!("Downloading (Tidal {label})…"), done, total),
                )
                .await
                {
                    let _ = std::fs::remove_file(&path);
                    return Err(e);
                }
                Ok((path, "flac".into()))
            }
            TidalManifest::DashSegments { init_url, media_urls } => {
                let path = dest_dir.join(format!("dl-{}.flac", hex_random_8()));
                let total_segs = (media_urls.len() + 1) as u64;
                on_progress(&format!("Downloading (Tidal {label})…"), 0, total_segs);
                let res = async {
                    let mut file = tokio::fs::File::create(&path)
                        .await
                        .with_context(|| format!("creating {}", path.display()))?;
                    let mut all_urls = Vec::with_capacity(media_urls.len() + 1);
                    all_urls.push(init_url);
                    all_urls.extend(media_urls);
                    for (idx, seg_url) in all_urls.iter().enumerate() {
                        check_cancel(cancel)?;
                        let resp = self
                            .client
                            .get(seg_url)
                            .header("User-Agent", DEFAULT_USER_AGENT)
                            .send()
                            .await
                            .with_context(|| format!("downloading Tidal segment {}", idx + 1))?;
                        if !resp.status().is_success() {
                            bail!("Tidal segment {} returned HTTP {}", idx + 1, resp.status());
                        }
                        let bytes = resp.bytes().await?;
                        if idx == 0 {
                            file.write_all(&fmp4::flac_header(&bytes).context("reading the Tidal stream header")?).await?;
                        } else {
                            for frames in fmp4::flac_frames(&bytes).with_context(|| format!("reading Tidal segment {}", idx + 1))? {
                                file.write_all(frames).await?;
                            }
                        }
                        on_progress(&format!("Downloading (Tidal {label})…"), (idx + 1) as u64, total_segs);
                    }
                    file.flush().await?;
                    Ok::<(), anyhow::Error>(())
                }
                .await;
                if let Err(e) = res {
                    let _ = std::fs::remove_file(&path);
                    return Err(e);
                }
                Ok((path, "flac".into()))
            }
        }
    }

    async fn find_track_id(&self, track: &RemoteTrack, cancel: &AtomicBool) -> Result<String> {
        let mut queries: Vec<String> = Vec::new();
        if !track.isrc.is_empty() {
            queries.push(track.isrc.clone());
        }
        let primary_artist = track.artist.split([',', ';']).next().unwrap_or(&track.artist).trim();
        let combined = format!("{} {}", track.title, primary_artist).trim().to_owned();
        if !combined.is_empty() {
            queries.push(combined);
        }

        let mut best: Option<(f64, String)> = None;
        for q in queries {
            check_cancel(cancel)?;
            let Ok(candidates) = self.search_tracks(&q, 12).await else {
                continue;
            };
            for cand in &candidates {
                let Some(tid) = cand.tidal_id.as_deref() else { continue };
                let s = score_candidate(
                    &track.title,
                    &track.artist,
                    &track.album,
                    track.duration_ms,
                    &track.isrc,
                    cand,
                );
                if s >= 0.99 {
                    return Ok(tid.to_owned());
                }
                if s >= 0.65 && best.as_ref().is_none_or(|(bs, _)| s > *bs) {
                    best = Some((s, tid.to_owned()));
                }
            }
            if best.as_ref().is_some_and(|(s, _)| *s >= 0.85) {
                break;
            }
        }
        best.map(|(_, id)| id).context("Track not found on Tidal")
    }

    async fn fetch_mirror_manifest(&self, endpoint: &str, track_id: &str) -> Result<TidalManifest> {
        let url = format!("{endpoint}/track/?id={track_id}&quality=LOSSLESS");
        let resp = self
            .client
            .get(&url)
            .header("Accept", "application/json")
            .send()
            .await
            .context("custom Tidal endpoint request failed")?;
        if !resp.status().is_success() {
            bail!("custom Tidal endpoint returned HTTP {}", resp.status());
        }
        let payload: Value = resp.json().await?;
        if let Some(arr) = payload.as_array() {
            for item in arr {
                if let Some(u) = item.get("OriginalTrackUrl").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    return Ok(TidalManifest::DirectFlac(u.to_owned()));
                }
            }
        }
        let data = payload.get("data").unwrap_or(&payload);
        if data
            .get("assetPresentation")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("PREVIEW"))
        {
            bail!("Tidal mirror returned a PREVIEW clip");
        }
        let manifest_b64 = data
            .get("manifest")
            .and_then(|v| v.as_str())
            .context("Tidal mirror missing manifest")?;
        decode_manifest(manifest_b64)
    }

    async fn fetch_zarz_manifest(
        &self,
        track_id: &str,
        cancel: &AtomicBool,
        on_verify: Option<VerifyCallback>,
    ) -> Result<(TidalManifest, u32, u32)> {
        let mut ticket = String::new();
        let mut last_err = None;

        for attempt in 0..3u32 {
            check_cancel(cancel)?;
            if ticket.is_empty() {
                ticket = self
                    .session
                    .mint_ticket("tid", "track", track_id, cancel, on_verify.clone())
                    .await?;
            }
            let body = json!({
                "id": track_id,
                "quality": "LOSSLESS",
            });
            let resp = self
                .session
                .signed_fetch(
                    "POST",
                    "/dl/tid",
                    Some(&body),
                    &[("X-Zarz-Ticket", ticket.as_str())],
                    cancel,
                    on_verify.clone(),
                )
                .await?;
            if resp.status == 200 {
                let payload: Value = serde_json::from_str(&resp.body).context("parsing Tidal download JSON")?;
                let data = payload.get("data").context("Tidal response missing data")?;
                if data
                    .get("assetPresentation")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| s.eq_ignore_ascii_case("PREVIEW"))
                {
                    bail!("Tidal returned a PREVIEW clip");
                }
                let manifest_b64 = data
                    .get("manifest")
                    .and_then(|v| v.as_str())
                    .context("Tidal response missing manifest")?;
                let manifest = decode_manifest(manifest_b64)?;
                let bit_depth = data.get("bitDepth").and_then(|v| v.as_u64()).unwrap_or(16) as u32;
                let sample_rate = data.get("sampleRate").and_then(|v| v.as_u64()).unwrap_or(44_100) as u32;
                return Ok((manifest, bit_depth, sample_rate));
            }
            let detail = extract_error_message(&resp.body);
            last_err = Some(anyhow::anyhow!(
                "Tidal API HTTP {}{}",
                resp.status,
                if detail.is_empty() { String::new() } else { format!(": {detail}") }
            ));
            ticket.clear();
            if (resp.status == 429 || resp.status >= 500) && attempt < 2 {
                let wait = resp.retry_after_secs.max(1 << attempt).min(15);
                sleep_cancel(Duration::from_secs(wait), cancel).await?;
                continue;
            }
            break;
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("Tidal download failed")))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TidalManifest {
    DirectFlac(String),
    DashSegments { init_url: String, media_urls: Vec<String> },
}

/// Decodes either Tidal's base64 BTS JSON manifest or MPD DASH XML manifest.
pub fn decode_manifest(manifest_b64: &str) -> Result<TidalManifest> {
    let raw = BASE64
        .decode(manifest_b64.trim())
        .context("decoding Tidal base64 manifest")?;
    let text = String::from_utf8(raw).context("manifest is not UTF-8")?;
    if text.trim_start().starts_with('{') {
        let val: Value = serde_json::from_str(&text).context("parsing Tidal BTS manifest JSON")?;
        let url = val
            .pointer("/urls/0")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("Tidal BTS manifest had no stream URL")?;
        return Ok(TidalManifest::DirectFlac(url.to_owned()));
    }
    parse_dash_mpd(&text)
}

fn parse_dash_mpd(xml: &str) -> Result<TidalManifest> {
    let init_url = unescape_xml(extract_xml_attr(xml, "initialization").context("DASH MPD missing initialization URL")?);
    let media_tpl = unescape_xml(extract_xml_attr(xml, "media").context("DASH MPD missing media template")?);
    let start_num = extract_xml_attr(xml, "startNumber")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(1);

    let mut seg_count = 0usize;
    let mut rest = xml;
    while let Some(idx) = rest.find("<S ") {
        rest = &rest[idx + 3..];
        let Some(end) = rest.find('>') else { break };
        let tag = &rest[..end];
        if extract_xml_attr(tag, "d").is_some() {
            let repeat = extract_xml_attr(tag, "r")
                .and_then(|s| s.parse::<isize>().ok())
                .filter(|&r| r > 0)
                .unwrap_or(0) as usize;
            seg_count += repeat + 1;
        }
        rest = &rest[end + 1..];
    }
    if seg_count == 0 {
        bail!("DASH MPD contained no media segments");
    }
    let media_urls = (0..seg_count)
        .map(|i| media_tpl.replace("$Number$", &(start_num + i).to_string()))
        .collect();
    Ok(TidalManifest::DashSegments { init_url, media_urls })
}

fn extract_xml_attr<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let needle = format!("{name}=\"");
    let start = text.find(&needle)? + needle.len();
    let end = text[start..].find('"')?;
    Some(&text[start..start + end])
}

fn unescape_xml(raw: &str) -> String {
    raw.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
}

pub fn looks_like_tidal_url(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    lower.contains("tidal.com/") || lower.starts_with("tidal:")
}

fn parse_tidal_url(raw: &str) -> Option<(&'static str, String)> {
    let parsed = url::Url::parse(raw.trim()).ok()?;
    let segs: Vec<&str> = parsed
        .path_segments()?
        .filter(|s| !s.is_empty() && *s != "browse")
        .collect();
    for win in segs.windows(2) {
        match win[0].to_ascii_lowercase().as_str() {
            "track" if win[1].chars().all(|c| c.is_ascii_digit()) => return Some(("track", win[1].to_owned())),
            "album" if win[1].chars().all(|c| c.is_ascii_digit()) => return Some(("album", win[1].to_owned())),
            "playlist" => return Some(("playlist", win[1].to_owned())),
            _ => {}
        }
    }
    None
}

fn parse_track(raw: &Value) -> Option<RemoteTrack> {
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
    let artists: Vec<String> = raw
        .get("artists")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|a| a.get("name").and_then(|v| v.as_str()).map(|s| s.trim().to_owned()))
        .filter(|s| !s.is_empty())
        .collect();
    let artist = if !artists.is_empty() {
        artists.join(", ")
    } else {
        raw.pointer("/artist/name").and_then(|v| v.as_str()).unwrap_or("").trim().to_owned()
    };
    let album_obj = raw.get("album").unwrap_or(&Value::Null);
    let album = album_obj.get("title").and_then(|v| v.as_str()).unwrap_or("").trim().to_owned();
    let cover_url = tidal_cover(album_obj.get("cover").and_then(|v| v.as_str()));
    let duration_ms = raw.get("duration").and_then(|v| v.as_u64()).unwrap_or(0) * 1000;
    let isrc = raw.get("isrc").and_then(|v| v.as_str()).unwrap_or("").trim().to_uppercase();
    let release_date = raw
        .get("streamStartDate")
        .and_then(|v| v.as_str())
        .and_then(|s| s.get(..10))
        .unwrap_or("")
        .to_owned();

    Some(RemoteTrack {
        id: format!("tidal:{id}"),
        title,
        artist: artist.clone(),
        album,
        album_artist: artist,
        track_number: raw.get("trackNumber").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
        total_tracks: 0,
        disc_number: raw.get("volumeNumber").and_then(|v| v.as_u64()).unwrap_or(1).max(1) as u32,
        total_discs: 1,
        year: parse_year(&release_date),
        release_date,
        genre: String::new(),
        duration_ms,
        isrc,
        cover_url,
        source_url: format!("https://tidal.com/browse/track/{id}"),
        source: "tidal".into(),
        spotify_id: None,
        qobuz_id: None,
        tidal_id: Some(id),
    })
}

fn tidal_cover(uuid: Option<&str>) -> String {
    let Some(u) = uuid.map(str::trim).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    format!("https://resources.tidal.com/images/{}/640x640.jpg", u.replace('-', "/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_bts_and_dash_manifests() {
        let json = r#"{"mimeType":"audio/flac","urls":["https://sp-pr-cf.audio.tidal.com/song.flac"]}"#;
        let b64 = BASE64.encode(json);
        assert_eq!(
            decode_manifest(&b64).unwrap(),
            TidalManifest::DirectFlac("https://sp-pr-cf.audio.tidal.com/song.flac".into())
        );

        let mpd = r#"<MPD><SegmentTemplate initialization="https://cdn/0.mp4?a=1&amp;b=2" media="https://cdn/$Number$.mp4" startNumber="1"><SegmentTimeline><S d="176400" r="2"/><S d="90000"/></SegmentTimeline></SegmentTemplate></MPD>"#;
        let b64_mpd = BASE64.encode(mpd);
        assert_eq!(
            decode_manifest(&b64_mpd).unwrap(),
            TidalManifest::DashSegments {
                init_url: "https://cdn/0.mp4?a=1&b=2".into(),
                media_urls: vec![
                    "https://cdn/1.mp4".into(),
                    "https://cdn/2.mp4".into(),
                    "https://cdn/3.mp4".into(),
                    "https://cdn/4.mp4".into(),
                ],
            }
        );
    }
}
