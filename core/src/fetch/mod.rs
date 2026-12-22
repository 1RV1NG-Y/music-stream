//! Built-in music discovery, link/playlist resolution, and lossless FLAC downloading
//! (Qobuz 16-bit/24-bit primary + Tidal 16-bit fallback, Spotify link/search resolution,
//! CSV/M3U import, LRCLib lyrics, and lofty tagging). Pure Rust so the same code runs on
//! Linux, Windows, and Android.

mod fmp4;
pub mod playlist_import;
pub mod qobuz;
pub mod spotify;
pub mod tagger;
pub mod tidal;
pub mod zarz;

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::library::safe_name;

pub const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// Audio quality preference for downloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum Quality {
    /// 16-bit / 44.1 kHz CD FLAC (direct `.flac` on both Qobuz and Tidal).
    #[default]
    Lossless16,
    /// Up to 24-bit / 96 kHz FLAC on Qobuz (Tidal fallback uses 16-bit FLAC).
    HiRes24,
    /// Up to 24-bit / 192 kHz FLAC on Qobuz (Tidal fallback uses 16-bit FLAC).
    HiResMax,
}

/// Which lossless download providers to try and in what order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum ProviderMode {
    #[default]
    QobuzThenTidal,
    TidalThenQobuz,
    QobuzOnly,
    TidalOnly,
}

/// Persisted user configuration for Get Music.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FetchConfig {
    pub quality: Quality,
    pub provider_mode: ProviderMode,
    pub embed_lyrics: bool,
    pub strict_quality: bool,
    pub qobuz_custom_endpoint: String,
    pub qobuz_custom_api_key: String,
    pub tidal_custom_endpoint: String,
}

impl Default for FetchConfig {
    fn default() -> Self {
        Self {
            quality: Quality::Lossless16,
            provider_mode: ProviderMode::QobuzThenTidal,
            embed_lyrics: true,
            strict_quality: false,
            qobuz_custom_endpoint: String::new(),
            qobuz_custom_api_key: String::new(),
            tidal_custom_endpoint: String::new(),
        }
    }
}

/// A catalog track resolved from search, a Spotify/Qobuz/Tidal link, or CSV/M3U import.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteTrack {
    pub id: String,
    pub title: String,
    pub artist: String,
    #[serde(default)]
    pub album: String,
    #[serde(default)]
    pub album_artist: String,
    #[serde(default)]
    pub track_number: u32,
    #[serde(default)]
    pub total_tracks: u32,
    #[serde(default)]
    pub disc_number: u32,
    #[serde(default)]
    pub total_discs: u32,
    #[serde(default)]
    pub year: Option<u32>,
    #[serde(default)]
    pub release_date: String,
    #[serde(default)]
    pub genre: String,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub isrc: String,
    #[serde(default)]
    pub cover_url: String,
    #[serde(default)]
    pub source_url: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub spotify_id: Option<String>,
    #[serde(default)]
    pub qobuz_id: Option<String>,
    #[serde(default)]
    pub tidal_id: Option<String>,
}

/// A playlist/CSV row that could not be confidently matched.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnmatchedRow {
    pub row: usize,
    pub raw: String,
    pub reason: String,
}

/// Result of a search, link resolution, or playlist import.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolveResult {
    /// `"search" | "track" | "album" | "playlist" | "artist" | "import"`
    pub kind: String,
    pub name: String,
    #[serde(default)]
    pub cover_url: String,
    pub tracks: Vec<RemoteTrack>,
    #[serde(default)]
    pub unmatched: Vec<UnmatchedRow>,
}

/// Completed download on disk (tagged and ready to place/upload).
#[derive(Debug, Clone)]
pub struct FetchOutcome {
    pub path: PathBuf,
    pub filename: String,
    pub provider: String,
    pub quality_label: String,
    pub bit_depth: u32,
    pub sample_rate: u32,
}

/// Called when `api.zarz.moe` asks the user to complete a browser verification challenge.
/// Arguments: `(provider_name, challenge_url)`.
pub type VerifyCallback = Arc<dyn Fn(String, String) + Send + Sync>;

/// Main coordinator for search, link resolution, playlist import, and lossless downloads.
pub struct Fetcher {
    dir: PathBuf,
    client: reqwest::Client,
    config: Mutex<FetchConfig>,
    spotify: spotify::SpotifyClient,
    zarz_qobuz: Arc<zarz::ZarzSession>,
    zarz_tidal: Arc<zarz::ZarzSession>,
    qobuz: qobuz::QobuzClient,
    tidal: tidal::TidalClient,
}

impl Fetcher {
    pub fn open(dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let client = build_http_client()?;
        let cfg_path = dir.join("fetch-config.json");
        let config: FetchConfig = std::fs::read(&cfg_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();

        let zarz_qobuz = Arc::new(zarz::ZarzSession::new(
            client.clone(),
            dir.join("session-qobuz.json"),
            zarz::ZarzScope {
                provider_label: "Qobuz".into(),
                base_url: "https://api.zarz.moe/v2".into(),
                app_version: "qobuz-web@1.2.21".into(),
                platform: "extension".into(),
                scheme_label: "ZARZ-HMAC-V1".into(),
                header_prefix: "X-Zarz-".into(),
                time_window_seconds: 300,
            },
        ));
        let zarz_tidal = Arc::new(zarz::ZarzSession::new(
            client.clone(),
            dir.join("session-tidal.json"),
            zarz::ZarzScope {
                provider_label: "Tidal".into(),
                base_url: "https://api.zarz.moe/v2".into(),
                app_version: "tidal-web@1.2.5".into(),
                platform: "extension".into(),
                scheme_label: "ZARZ-HMAC-V1".into(),
                header_prefix: "X-Zarz-".into(),
                time_window_seconds: 300,
            },
        ));
        let spotify = spotify::SpotifyClient::new(client.clone(), dir.join("spotify-session.json"));
        let qobuz = qobuz::QobuzClient::new(client.clone(), Arc::clone(&zarz_qobuz));
        let tidal = tidal::TidalClient::new(client.clone(), Arc::clone(&zarz_tidal));

        Ok(Self {
            dir,
            client,
            config: Mutex::new(config),
            spotify,
            zarz_qobuz,
            zarz_tidal,
            qobuz,
            tidal,
        })
    }

    pub fn config(&self) -> FetchConfig {
        self.config.lock().unwrap().clone()
    }

    pub fn set_config(&self, mut next: FetchConfig) -> Result<FetchConfig> {
        next.qobuz_custom_endpoint = normalize_endpoint(&next.qobuz_custom_endpoint);
        next.qobuz_custom_api_key = next.qobuz_custom_api_key.trim().to_owned();
        next.tidal_custom_endpoint = normalize_endpoint(&next.tidal_custom_endpoint);
        let bytes = serde_json::to_vec_pretty(&next)?;
        let path = self.dir.join("fetch-config.json");
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, &path)?;
        *self.config.lock().unwrap() = next.clone();
        Ok(next)
    }

    pub fn clear_sessions(&self) -> Result<()> {
        self.zarz_qobuz.clear()?;
        self.zarz_tidal.clear()?;
        self.spotify.clear_session();
        Ok(())
    }

    /// Completes an active browser verification challenge from a pasted `mornye://session-grant`
    /// link or bare grant token.
    pub fn submit_verify_grant(&self, raw: &str) -> Result<bool> {
        let mut matched = false;
        for session in [&self.zarz_qobuz, &self.zarz_tidal] {
            if session.is_awaiting_grant() && session.submit_grant(raw)? {
                matched = true;
            }
        }
        if !matched {
            bail!("No active verification challenge matched that link. Copy the link from the verification page and try again.");
        }
        Ok(true)
    }

    /// Resolves a Spotify / Qobuz / Tidal URL (track, album, playlist, artist) or searches by text.
    pub async fn resolve_or_search(&self, input: &str, cancel: &AtomicBool) -> Result<ResolveResult> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Ok(ResolveResult { kind: "search".into(), ..Default::default() });
        }
        check_cancel(cancel)?;

        if spotify::looks_like_spotify_url(trimmed) {
            match self.spotify.resolve_url(trimmed, cancel).await {
                Ok(res) => return Ok(res),
                Err(sp_err) => {
                    tracing::warn!("Spotify direct resolve failed ({sp_err:#}); trying Odesli fallback");
                    if let Ok(Some(res)) = self.resolve_via_odesli(trimmed).await {
                        return Ok(res);
                    }
                    return Err(sp_err);
                }
            }
        }
        if qobuz::looks_like_qobuz_url(trimmed) {
            return self.qobuz.resolve_url(trimmed, cancel).await;
        }
        if tidal::looks_like_tidal_url(trimmed) {
            return self.tidal.resolve_url(trimmed, cancel).await;
        }

        // Plain-text search: try Spotify first for cleanest catalog metadata, then Qobuz public,
        // then Deezer public API so search keeps working even if Spotify rotates TOTP.
        let spotify_err = match self.spotify.search_tracks(trimmed, 20).await {
            Ok(tracks) if !tracks.is_empty() => {
                return Ok(ResolveResult {
                    kind: "search".into(),
                    name: trimmed.to_owned(),
                    cover_url: tracks.first().map(|t| t.cover_url.clone()).unwrap_or_default(),
                    tracks,
                    unmatched: vec![],
                });
            }
            Ok(_) => None,
            Err(e) => {
                tracing::warn!("Spotify search failed ({e:#}); falling back to Qobuz/Deezer search");
                Some(e)
            }
        };

        if let Ok(tracks) = self.qobuz.search_public_tracks(trimmed, 20).await {
            if !tracks.is_empty() {
                return Ok(ResolveResult {
                    kind: "search".into(),
                    name: trimmed.to_owned(),
                    cover_url: tracks.first().map(|t| t.cover_url.clone()).unwrap_or_default(),
                    tracks,
                    unmatched: vec![],
                });
            }
        }

        match self.search_deezer(trimmed, 20).await {
            Ok(tracks) => Ok(ResolveResult {
                kind: "search".into(),
                name: trimmed.to_owned(),
                cover_url: tracks.first().map(|t| t.cover_url.clone()).unwrap_or_default(),
                tracks,
                unmatched: vec![],
            }),
            Err(e) => Err(spotify_err.unwrap_or(e)),
        }
    }

    /// Parses a CSV or M3U/M3U8 file and matches every row against the catalog.
    pub async fn import_playlist<F>(
        &self,
        filename: &str,
        content: &str,
        min_score: f64,
        cancel: &AtomicBool,
        on_progress: F,
    ) -> Result<ResolveResult>
    where
        F: Fn(usize, usize) + Send + Sync,
    {
        playlist_import::import_playlist(self, filename, content, min_score, cancel, on_progress).await
    }

    /// Downloads one `RemoteTrack` as FLAC into `dest_dir`, embeds tags/cover/lyrics via `lofty`,
    /// and returns the final file path.
    pub async fn download_track<F>(
        &self,
        track: &RemoteTrack,
        dest_dir: &Path,
        cancel: &AtomicBool,
        on_progress: F,
        on_verify: Option<VerifyCallback>,
    ) -> Result<FetchOutcome>
    where
        F: Fn(&str, u64, u64) + Send + Sync,
    {
        check_cancel(cancel)?;
        std::fs::create_dir_all(dest_dir).with_context(|| format!("creating {}", dest_dir.display()))?;

        let cfg = self.config();
        let mut track = track.clone();

        // Enrich ISRC if missing — dramatically boosts Qobuz & Tidal match accuracy.
        if track.isrc.is_empty() {
            on_progress("Matching metadata…", 0, 0);
            if let Some(sp_id) = track.spotify_id.as_deref() {
                if let Ok(Some(isrc)) = self.spotify.lookup_isrc(sp_id).await {
                    track.isrc = isrc;
                }
            }
            if track.isrc.is_empty() {
                if let Ok(Some(isrc)) = self.lookup_deezer_isrc(&track).await {
                    track.isrc = isrc;
                }
            }
        }
        check_cancel(cancel)?;

        let providers: &[&str] = match cfg.provider_mode {
            ProviderMode::QobuzThenTidal => &["qobuz", "tidal"],
            ProviderMode::TidalThenQobuz => &["tidal", "qobuz"],
            ProviderMode::QobuzOnly => &["qobuz"],
            ProviderMode::TidalOnly => &["tidal"],
        };

        let stem = safe_name(
            &if track.artist.is_empty() {
                track.title.clone()
            } else {
                format!("{} - {}", track.artist, track.title)
            },
            "song",
        );

        let mut errors: Vec<String> = Vec::new();
        let mut dl_info: Option<(PathBuf, String, String, String, u32, u32)> = None;

        for &prov in providers {
            check_cancel(cancel)?;
            let res = match prov {
                "qobuz" => {
                    // Android scoped storage FUSE under Music/ requires a real audio extension
                    // (no `.part` suffix or leading dot).
                    let staged = dest_dir.join(format!("dl-{}.flac", hex_random_8()));
                    match self
                        .qobuz
                        .download_track(
                            &track,
                            cfg.quality,
                            cfg.strict_quality,
                            &cfg.qobuz_custom_endpoint,
                            &cfg.qobuz_custom_api_key,
                            &staged,
                            cancel,
                            &on_progress,
                            on_verify.clone(),
                        )
                        .await
                    {
                        Ok((p, q, bd, sr)) => Ok((staged, "flac".into(), p, q, bd, sr)),
                        Err(e) => {
                            let _ = std::fs::remove_file(&staged);
                            Err(e)
                        }
                    }
                }
                "tidal" => {
                    self.tidal
                        .download_track(
                            &track,
                            &cfg.tidal_custom_endpoint,
                            dest_dir,
                            cancel,
                            &on_progress,
                            on_verify.clone(),
                        )
                        .await
                }
                _ => unreachable!(),
            };
            match res {
                Ok(info) => {
                    dl_info = Some(info);
                    break;
                }
                Err(e) => {
                    if cancel.load(Ordering::Acquire) {
                        return Err(e);
                    }
                    tracing::warn!("{prov} download failed for '{}': {e:#}", track.title);
                    errors.push(format!("{prov}: {e:#}"));
                }
            }
        }

        let Some((staged_path, ext, provider, quality_label, bit_depth, sample_rate)) = dl_info else {
            bail!("Couldn't download \"{}\": {}", track.title, errors.join(" | "));
        };

        check_cancel(cancel)?;
        on_progress("Tagging & lyrics…", 0, 0);
        if let Err(e) = tagger::tag_flac(&self.client, &staged_path, &track, cfg.embed_lyrics).await {
            tracing::warn!("tagging warning for '{}': {e:#}", track.title);
        }

        let final_name = format!("{stem}.{ext}");
        // On Android, `dest_dir` is `Music/music-stream/.incoming/` and `library.place()` renames
        // `staged_path` directly into `<artist>/<album>/<final_name>`. On desktop, rename inside
        // staging so `remote.add_to_phone()` gets the clean filename.
        let final_path = if cfg!(target_os = "android") {
            staged_path
        } else {
            let mut candidate = dest_dir.join(&final_name);
            let mut n = 2usize;
            while candidate.exists() {
                candidate = dest_dir.join(format!("{stem} ({n}).{ext}"));
                n += 1;
            }
            std::fs::rename(&staged_path, &candidate)
                .with_context(|| format!("moving {}", candidate.display()))?;
            candidate
        };

        Ok(FetchOutcome {
            path: final_path,
            filename: final_name,
            provider,
            quality_label,
            bit_depth,
            sample_rate,
        })
    }

    /// Fallback single-track resolution via Odesli (`api.song.link`).
    async fn resolve_via_odesli(&self, raw_url: &str) -> Result<Option<ResolveResult>> {
        let mut endpoint = url::Url::parse("https://api.song.link/v1-alpha.1/links")?;
        endpoint.query_pairs_mut().append_pair("url", raw_url);
        let resp = self.client.get(endpoint).header("Accept", "application/json").send().await?;
        if !resp.status().is_success() {
            return Ok(None);
        }
        let body: serde_json::Value = resp.json().await?;
        let entity_id = body.get("entityUniqueId").and_then(|v| v.as_str()).unwrap_or("");
        let entity = body.pointer(&format!("/entitiesByUniqueId/{entity_id}"));
        let Some(entity) = entity else { return Ok(None) };
        let title = entity.get("title").and_then(|v| v.as_str()).unwrap_or("").trim().to_owned();
        let artist = entity.get("artistName").and_then(|v| v.as_str()).unwrap_or("").trim().to_owned();
        if title.is_empty() {
            return Ok(None);
        }
        let cover_url = entity.get("thumbnailUrl").and_then(|v| v.as_str()).unwrap_or("").to_owned();
        let tidal_id = body
            .pointer("/linksByPlatform/tidal/entityUniqueId")
            .and_then(|v| v.as_str())
            .and_then(|s| s.rsplit("::").next())
            .map(ToOwned::to_owned);
        let qobuz_id = body
            .pointer("/linksByPlatform/qobuz/entityUniqueId")
            .and_then(|v| v.as_str())
            .and_then(|s| s.rsplit("::").next())
            .map(ToOwned::to_owned);
        let track = RemoteTrack {
            id: format!("odesli:{entity_id}"),
            title: title.clone(),
            artist,
            cover_url: cover_url.clone(),
            source_url: raw_url.to_owned(),
            source: "odesli".into(),
            qobuz_id,
            tidal_id,
            ..Default::default()
        };
        Ok(Some(ResolveResult {
            kind: "track".into(),
            name: title,
            cover_url,
            tracks: vec![track],
            unmatched: vec![],
        }))
    }

    /// Public Deezer catalog search (no auth required) used as fallback search and ISRC lookup.
    pub(crate) async fn search_deezer(&self, query: &str, limit: usize) -> Result<Vec<RemoteTrack>> {
        let mut endpoint = url::Url::parse("https://api.deezer.com/search")?;
        endpoint
            .query_pairs_mut()
            .append_pair("q", query)
            .append_pair("limit", &limit.min(50).to_string());
        let resp = self.client.get(endpoint).header("Accept", "application/json").send().await?;
        if !resp.status().is_success() {
            bail!("Deezer search returned HTTP {}", resp.status());
        }
        let body: serde_json::Value = resp.json().await?;
        let mut out = Vec::new();
        for item in body.get("data").and_then(|v| v.as_array()).into_iter().flatten() {
            let id = item.get("id").and_then(|v| v.as_u64()).map(|n| n.to_string()).unwrap_or_default();
            let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("").trim().to_owned();
            let artist = item.pointer("/artist/name").and_then(|v| v.as_str()).unwrap_or("").trim().to_owned();
            if id.is_empty() || title.is_empty() {
                continue;
            }
            let album = item.pointer("/album/title").and_then(|v| v.as_str()).unwrap_or("").trim().to_owned();
            let cover_url = item
                .pointer("/album/cover_xl")
                .or_else(|| item.pointer("/album/cover_big"))
                .or_else(|| item.pointer("/album/cover_medium"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            let duration_ms = item.get("duration").and_then(|v| v.as_u64()).unwrap_or(0) * 1000;
            let isrc = item.get("isrc").and_then(|v| v.as_str()).unwrap_or("").trim().to_uppercase();
            let link = item.get("link").and_then(|v| v.as_str()).unwrap_or("").to_owned();
            out.push(RemoteTrack {
                id: format!("deezer:{id}"),
                title,
                artist: artist.clone(),
                album,
                album_artist: artist,
                duration_ms,
                isrc,
                cover_url,
                source_url: link,
                source: "deezer".into(),
                ..Default::default()
            });
        }
        Ok(out)
    }

    async fn lookup_deezer_isrc(&self, track: &RemoteTrack) -> Result<Option<String>> {
        let q = format!("{} {}", track.artist, track.title);
        let candidates = self.search_deezer(&q, 5).await?;
        let best = candidates
            .into_iter()
            .filter_map(|c| {
                let s = score_candidate(&track.title, &track.artist, &track.album, track.duration_ms, "", &c);
                (s >= 0.72).then_some((s, c))
            })
            .max_by(|a, b| a.0.total_cmp(&b.0));
        let Some((_, matched)) = best else { return Ok(None) };
        if !matched.isrc.is_empty() {
            return Ok(Some(matched.isrc));
        }
        // Deezer's search response often omits ISRC; fetch the full track object.
        let Some(id) = matched.id.strip_prefix("deezer:") else { return Ok(None) };
        let resp = self
            .client
            .get(format!("https://api.deezer.com/track/{id}"))
            .header("Accept", "application/json")
            .send()
            .await?;
        if !resp.status().is_success() {
            return Ok(None);
        }
        let body: serde_json::Value = resp.json().await?;
        let isrc = body.get("isrc").and_then(|v| v.as_str()).unwrap_or("").trim().to_uppercase();
        Ok((!isrc.is_empty()).then_some(isrc))
    }

    pub(crate) fn qobuz(&self) -> &qobuz::QobuzClient {
        &self.qobuz
    }

    pub(crate) fn spotify(&self) -> &spotify::SpotifyClient {
        &self.spotify
    }
}

pub(crate) fn build_http_client() -> Result<reqwest::Client> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(60))
        .user_agent(DEFAULT_USER_AGENT)
        .build()
        .context("building HTTP client")
}

pub(crate) fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Acquire) {
        bail!("Cancelled.");
    }
    Ok(())
}

pub(crate) fn normalize_endpoint(raw: &str) -> String {
    let trimmed = raw.trim();
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return String::new();
    }
    trimmed
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/')
        .to_owned()
}

pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub(crate) fn hex_random_8() -> String {
    hex_lower(&rand::random::<[u8; 8]>())
}

pub(crate) fn sha256_hex(data: &[u8]) -> String {
    hex_lower(&Sha256::digest(data))
}

/// RFC 2104 HMAC-SHA256 in pure Rust (zero extra crates).
pub(crate) fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

/// Pure-Rust SHA-1 (RFC 3174) used solely for Spotify's TOTP token endpoint.
pub(crate) fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// RFC 2104 HMAC-SHA1 in pure Rust (for Spotify TOTP).
pub(crate) fn hmac_sha1(key: &[u8], msg: &[u8]) -> [u8; 20] {
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        k[..20].copy_from_slice(&sha1(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Vec::with_capacity(BLOCK + msg.len());
    inner.extend_from_slice(&ipad);
    inner.extend_from_slice(msg);
    let inner_hash = sha1(&inner);

    let mut outer = Vec::with_capacity(BLOCK + 20);
    outer.extend_from_slice(&opad);
    outer.extend_from_slice(&inner_hash);
    sha1(&outer)
}

/// Normalizes a title/artist string for fuzzy matching (lowercase, strip accents/punctuation/feat).
pub fn normalize_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_alphanumeric() {
            out.push(c);
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_owned()
}

fn strip_version_tags(raw: &str) -> String {
    // Strip trailing "(feat. ...)" / "[feat. ...]" / "- Remastered ..." for softer comparisons.
    let lower = raw.to_lowercase();
    let mut s = lower.as_str();
    for marker in ["(feat.", "(ft.", "[feat.", "[ft.", " feat. ", " ft. "] {
        if let Some(i) = s.find(marker) {
            s = &s[..i];
        }
    }
    normalize_text(s)
}

fn token_similarity(a: &str, b: &str) -> f64 {
    let na = normalize_text(a);
    let nb = normalize_text(b);
    if na.is_empty() || nb.is_empty() {
        return 0.0;
    }
    if na == nb {
        return 1.0;
    }
    let sa = strip_version_tags(a);
    let sb = strip_version_tags(b);
    if !sa.is_empty() && sa == sb {
        return 0.94;
    }
    let ta: std::collections::HashSet<&str> = na.split_whitespace().collect();
    let tb: std::collections::HashSet<&str> = nb.split_whitespace().collect();
    if ta.is_empty() || tb.is_empty() {
        return 0.0;
    }
    let inter = ta.intersection(&tb).count() as f64;
    let union = ta.union(&tb).count() as f64;
    let jaccard = inter / union;
    let containment = if na.contains(&nb) || nb.contains(&na) { 0.85 } else { 0.0 };
    jaccard.max(containment * (na.len().min(nb.len()) as f64 / na.len().max(nb.len()) as f64).max(0.55))
}

/// Scores how well `candidate` matches an expected track (`0.0..=1.0`).
/// Exact ISRC always returns `1.0`. Duration mismatch > 7 s applies a penalty so we don't grab a
/// 10-minute DJ mix instead of the 3-minute album cut.
pub fn score_candidate(
    expected_title: &str,
    expected_artist: &str,
    expected_album: &str,
    expected_duration_ms: u64,
    expected_isrc: &str,
    candidate: &RemoteTrack,
) -> f64 {
    if !expected_isrc.is_empty()
        && !candidate.isrc.is_empty()
        && expected_isrc.eq_ignore_ascii_case(&candidate.isrc)
    {
        return 1.0;
    }
    let title_sim = token_similarity(expected_title, &candidate.title);
    if title_sim < 0.25 {
        return 0.0;
    }
    let artist_sim = if expected_artist.is_empty() {
        0.75
    } else {
        // Match against primary artist or full artist list.
        let primary_exp = expected_artist.split([',', '&', ';']).next().unwrap_or(expected_artist);
        let primary_cand = candidate.artist.split([',', '&', ';']).next().unwrap_or(&candidate.artist);
        token_similarity(expected_artist, &candidate.artist)
            .max(token_similarity(primary_exp, primary_cand))
            .max(token_similarity(primary_exp, &candidate.artist) * 0.95)
    };
    let album_bonus = if !expected_album.is_empty() && !candidate.album.is_empty() {
        token_similarity(expected_album, &candidate.album) * 0.08
    } else {
        0.0
    };

    let mut score = title_sim * 0.58 + artist_sim * 0.36 + album_bonus;
    if expected_duration_ms > 0 && candidate.duration_ms > 0 {
        let diff_ms = expected_duration_ms.abs_diff(candidate.duration_ms);
        if diff_ms <= 2_500 {
            score += 0.06;
        } else if diff_ms > 7_000 {
            let extra = ((diff_ms - 7_000) as f64 / 30_000.0).min(0.35);
            score -= 0.12 + extra;
        }
    }
    score.clamp(0.0, 1.0)
}

pub(crate) fn parse_year(date: &str) -> Option<u32> {
    date.trim().get(..4)?.parse::<u32>().ok().filter(|&y| (1900..=2100).contains(&y))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crypto_rfc_vectors() {
        // RFC 3174 SHA-1("abc")
        assert_eq!(hex_lower(&sha1(b"abc")), "a9993e364706816aba3e25717850c26c9cd0d89d");
        // RFC 2202 HMAC-SHA1 test case 2
        assert_eq!(
            hex_lower(&hmac_sha1(b"Jefe", b"what do ya want for nothing?")),
            "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79"
        );
        // RFC 4231 HMAC-SHA256 test case 2
        assert_eq!(
            hex_lower(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn scoring_prefers_isrc_and_penalizes_wrong_duration() {
        let exact = RemoteTrack {
            title: "Different Localization".into(),
            artist: "Artist".into(),
            isrc: "USRC17607839".into(),
            duration_ms: 210_000,
            ..Default::default()
        };
        assert_eq!(score_candidate("Everlong", "Foo Fighters", "", 250_000, "USRC17607839", &exact), 1.0);

        let right = RemoteTrack {
            title: "Everlong".into(),
            artist: "Foo Fighters".into(),
            album: "The Colour And The Shape".into(),
            duration_ms: 250_500,
            ..Default::default()
        };
        let dj_mix = RemoteTrack {
            title: "Everlong".into(),
            artist: "Foo Fighters".into(),
            album: "The Colour And The Shape".into(),
            duration_ms: 660_000,
            ..Default::default()
        };
        let s_right = score_candidate("Everlong", "Foo Fighters", "The Colour and the Shape", 250_000, "", &right);
        let s_mix = score_candidate("Everlong", "Foo Fighters", "The Colour and the Shape", 250_000, "", &dj_mix);
        assert!(s_right > 0.9, "s_right={s_right}");
        assert!(s_mix < s_right - 0.3, "s_mix={s_mix} vs s_right={s_right}");
    }

    #[tokio::test]
    #[ignore = "live network smoke test"]
    async fn live_resolve_spotify_qobuz_tidal() {
        let dir = tempfile::tempdir().unwrap();
        let fetcher = Fetcher::open(dir.path().to_path_buf()).unwrap();
        let cancel = AtomicBool::new(false);

        let sp = fetcher
            .resolve_or_search("https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC", &cancel)
            .await
            .expect("spotify track resolve");
        println!("Spotify resolved: {} ({} tracks)", sp.name, sp.tracks.len());
        assert!(!sp.tracks.is_empty());

        let search = fetcher
            .resolve_or_search("Foo Fighters Everlong", &cancel)
            .await
            .expect("search");
        println!("Search returned {} tracks (first: {} - {})", search.tracks.len(), search.tracks[0].artist, search.tracks[0].title);
        assert!(!search.tracks.is_empty());

        let qb = fetcher
            .qobuz
            .search_public_tracks("Foo Fighters Everlong", 5)
            .await
            .expect("qobuz public search");
        println!("Qobuz search returned {} tracks", qb.len());
        assert!(!qb.is_empty());

        let td = fetcher
            .tidal
            .search_tracks("Foo Fighters Everlong", 5)
            .await
            .expect("tidal search");
        println!("Tidal search returned {} tracks", td.len());
        assert!(!td.is_empty());
    }
}
