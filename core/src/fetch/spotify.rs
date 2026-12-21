//! Anonymous Spotify Web metadata resolver (links, albums, playlists, artists, search, ISRC).
//! Uses Spotify's public web visitor session (TOTP + Pathfinder GraphQL), requiring no account.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Mutex, atomic::AtomicBool},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

use super::{DEFAULT_USER_AGENT, RemoteTrack, ResolveResult, check_cancel, hex_lower, hmac_sha1, parse_year};

const TOTP_VERSION: u32 = 61;
const TOTP_SECRET_61: &[u8] = &[
    44, 55, 47, 42, 70, 40, 34, 114, 76, 74, 50, 111, 120, 97, 75, 76, 94, 102, 43, 69, 49, 120,
    118, 80, 64, 78,
];
const HASH_SEARCH_DESKTOP: &str = "fcad5a3e0d5af727fb76966f06971c19cfa2275e6ff7671196753e008611873c";
const HASH_GET_TRACK: &str = "612585ae06ba435ad26369870deaae23b5c8800a256cd8a57e08eddc25a37294";
const HASH_GET_ALBUM: &str = "b9bfabef66ed756e5e13f68a942deb60bd4125ec1f1be8cc42769dc0259b4b10";
const HASH_FETCH_PLAYLIST: &str = "bb67e0af06e8d6f52b531f97468ee4acd44cd0f82b988e15c2ea47b1148efc77";
const HASH_ARTIST_OVERVIEW: &str = "446130b4a0aa6522a686aafccddb0ae849165b5e0436fd802f96e0243617b5d8";

const TOKEN_SKEW_MS: u64 = 60_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpotifyTarget {
    Track(String),
    Album(String),
    Playlist(String),
    Artist(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct SessionState {
    access_token: String,
    access_expiry_ms: u64,
    client_token: String,
    client_expiry_ms: u64,
    client_id: String,
    device_id: String,
    client_version: String,
    cookies: BTreeMap<String, String>,
}

impl SessionState {
    fn access_usable(&self, now: u64) -> bool {
        !self.access_token.is_empty() && self.access_expiry_ms > now + TOKEN_SKEW_MS
    }

    fn client_usable(&self, now: u64) -> bool {
        !self.client_token.is_empty() && self.client_expiry_ms > now + TOKEN_SKEW_MS
    }

    fn cookie_header(&self) -> String {
        self.cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

pub struct SpotifyClient {
    client: reqwest::Client,
    path: PathBuf,
    state: Mutex<SessionState>,
    init_lock: AsyncMutex<()>,
}

impl SpotifyClient {
    pub fn new(client: reqwest::Client, path: PathBuf) -> Self {
        let state: SessionState = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Self {
            client,
            path,
            state: Mutex::new(state),
            init_lock: AsyncMutex::new(()),
        }
    }

    pub fn clear_session(&self) {
        let mut st = self.state.lock().unwrap();
        *st = SessionState::default();
        let _ = std::fs::remove_file(&self.path);
    }

    pub async fn resolve_url(&self, raw: &str, cancel: &AtomicBool) -> Result<ResolveResult> {
        check_cancel(cancel)?;
        let target = match parse_spotify_url(raw) {
            Some(t) => t,
            None if is_short_spotify_url(raw) => {
                let expanded = self.expand_short_url(raw).await?;
                parse_spotify_url(&expanded)
                    .with_context(|| format!("Unrecognized Spotify link: {expanded}"))?
            }
            None => bail!("Not a Spotify track, album, playlist, or artist link."),
        };

        match target {
            SpotifyTarget::Track(id) => {
                let track = self.fetch_track(&id).await?;
                Ok(ResolveResult {
                    kind: "track".into(),
                    name: track.title.clone(),
                    cover_url: track.cover_url.clone(),
                    tracks: vec![track],
                    unmatched: vec![],
                })
            }
            SpotifyTarget::Album(id) => self.fetch_album(&id, cancel).await,
            SpotifyTarget::Playlist(id) => self.fetch_playlist(&id, cancel).await,
            SpotifyTarget::Artist(id) => self.fetch_artist(&id).await,
        }
    }

    pub async fn search_tracks(&self, query_text: &str, limit: usize) -> Result<Vec<RemoteTrack>> {
        let payload = json!({
            "variables": {
                "searchTerm": query_text,
                "offset": 0,
                "limit": limit.clamp(1, 50),
                "numberOfTopResults": 5,
                "includeAudiobooks": false,
                "includeArtistHasConcertsField": false,
                "includePreReleases": true,
                "includeAuthors": false,
            },
            "operationName": "searchDesktop",
            "extensions": {
                "persistedQuery": {
                    "version": 1,
                    "sha256Hash": HASH_SEARCH_DESKTOP,
                }
            }
        });
        let resp = self.query(&payload).await?;
        let search = resp.pointer("/data/searchV2").unwrap_or(&Value::Null);
        let items = search
            .pointer("/tracksV2/items")
            .or_else(|| search.pointer("/tracks/items"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        let mut tracks = Vec::new();
        for item in &items {
            let td = item
                .pointer("/item/data")
                .or_else(|| item.get("track"))
                .or_else(|| item.get("data"));
            if let Some(t) = td.and_then(|d| format_track_node(d, None, "", "", "", 0, 0)) {
                tracks.push(t);
            }
        }
        Ok(tracks)
    }

    /// Fetches the track's ISRC via Spotify's `spclient.wg.spotify.com/metadata/4/track/{gid}`.
    pub async fn lookup_isrc(&self, spotify_id: &str) -> Result<Option<String>> {
        let Some(gid) = spotify_id_to_hex_gid(spotify_id) else {
            return Ok(None);
        };
        self.ensure_auth().await?;
        let st = self.state.lock().unwrap().clone();
        let url = format!("https://spclient.wg.spotify.com/metadata/4/track/{gid}?market=from_token");
        let resp = self
            .client
            .get(&url)
            .header("Authorization", format!("Bearer {}", st.access_token))
            .header("Client-Token", &st.client_token)
            .header("Spotify-App-Version", &st.client_version)
            .header("App-Platform", "WebPlayer")
            .header("User-Agent", DEFAULT_USER_AGENT)
            .send()
            .await?;
        if !resp.status().is_success() {
            return Ok(None);
        }
        let bytes = resp.bytes().await?;
        Ok(extract_isrc_from_proto(&bytes))
    }

    async fn fetch_track(&self, id: &str) -> Result<RemoteTrack> {
        let payload = json!({
            "variables": { "uri": format!("spotify:track:{id}") },
            "operationName": "getTrack",
            "extensions": {
                "persistedQuery": {
                    "version": 1,
                    "sha256Hash": HASH_GET_TRACK,
                }
            }
        });
        let resp = self.query(&payload).await?;
        let td = resp
            .pointer("/data/trackUnion")
            .context("Spotify track not found")?;
        let mut track = format_track_node(td, Some(id), "", "", "", 0, 0)
            .context("Spotify track metadata was incomplete")?;
        if track.isrc.is_empty() {
            if let Ok(Some(isrc)) = self.lookup_isrc(id).await {
                track.isrc = isrc;
            }
        }
        Ok(track)
    }

    async fn fetch_album(&self, id: &str, cancel: &AtomicBool) -> Result<ResolveResult> {
        let mut offset = 0usize;
        let limit = 300usize;
        let mut total_count: Option<usize> = None;
        let mut first_album: Option<Value> = None;
        let mut raw_items: Vec<Value> = Vec::new();

        loop {
            check_cancel(cancel)?;
            let payload = json!({
                "variables": {
                    "uri": format!("spotify:album:{id}"),
                    "locale": "",
                    "offset": offset,
                    "limit": limit,
                },
                "operationName": "getAlbum",
                "extensions": {
                    "persistedQuery": {
                        "version": 1,
                        "sha256Hash": HASH_GET_ALBUM,
                    }
                }
            });
            let resp = self.query(&payload).await?;
            let album = resp
                .pointer("/data/albumUnion")
                .context("Spotify album not found")?;
            if first_album.is_none() {
                first_album = Some(album.clone());
            }
            let items = album
                .pointer("/tracksV2/items")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if total_count.is_none() {
                total_count = album
                    .pointer("/tracksV2/totalCount")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize);
            }
            if items.is_empty() {
                break;
            }
            let got = items.len();
            raw_items.extend(items);
            offset += got;
            if total_count.is_some_and(|t| raw_items.len() >= t) || got < limit {
                break;
            }
        }

        let album = first_album.context("Spotify album not found")?;
        let album_name = str_at(&album, "/name");
        let album_artist = join_artists(album.pointer("/artists/items"));
        let cover_url = best_cover(album.get("coverArt"));
        let release_date = normalize_spotify_date(album.get("date"));
        let total_tracks = total_count.unwrap_or(raw_items.len()) as u32;
        let total_discs = raw_items
            .iter()
            .filter_map(|i| i.pointer("/track/discNumber").and_then(|v| v.as_u64()))
            .max()
            .unwrap_or(1) as u32;

        let mut tracks = Vec::new();
        for item in &raw_items {
            let Some(td) = item.get("track") else { continue };
            if let Some(mut t) = format_track_node(
                td,
                None,
                &album_name,
                &album_artist,
                &cover_url,
                total_tracks,
                total_discs,
            ) {
                if t.release_date.is_empty() {
                    t.release_date = release_date.clone();
                    t.year = parse_year(&t.release_date);
                }
                tracks.push(t);
            }
        }

        Ok(ResolveResult {
            kind: "album".into(),
            name: album_name,
            cover_url,
            tracks,
            unmatched: vec![],
        })
    }

    async fn fetch_playlist(&self, id: &str, cancel: &AtomicBool) -> Result<ResolveResult> {
        let mut offset = 0usize;
        let limit = 300usize;
        let mut total_count: Option<usize> = None;
        let mut playlist_name = String::new();
        let mut playlist_cover = String::new();
        let mut tracks = Vec::new();

        loop {
            check_cancel(cancel)?;
            let payload = json!({
                "variables": {
                    "uri": format!("spotify:playlist:{id}"),
                    "offset": offset,
                    "limit": limit,
                    "enableWatchFeedEntrypoint": false,
                },
                "operationName": "fetchPlaylist",
                "extensions": {
                    "persistedQuery": {
                        "version": 1,
                        "sha256Hash": HASH_FETCH_PLAYLIST,
                    }
                }
            });
            let resp = self.query(&payload).await?;
            let pl = resp
                .pointer("/data/playlistV2")
                .context("Spotify playlist unavailable (it may be private)")?;
            if playlist_name.is_empty() {
                playlist_name = str_at(pl, "/name");
                playlist_cover = best_cover(pl.pointer("/images/items/0"))
                    .if_empty(|| best_cover(pl.pointer("/imagesV2/items/0")));
            }
            let content = pl
                .get("content")
                .context("Spotify playlist content unavailable")?;
            if total_count.is_none() {
                total_count = content.get("totalCount").and_then(|v| v.as_u64()).map(|n| n as usize);
            }
            let items = content
                .get("items")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if items.is_empty() {
                break;
            }
            for item in &items {
                if let Some(td) = item.pointer("/itemV2/data") {
                    if let Some(t) = format_track_node(td, None, "", "", "", 0, 0) {
                        tracks.push(t);
                    }
                }
            }
            offset += items.len();
            if total_count.is_some_and(|t| offset >= t) {
                break;
            }
        }

        Ok(ResolveResult {
            kind: "playlist".into(),
            name: if playlist_name.is_empty() { "Spotify playlist".into() } else { playlist_name },
            cover_url: playlist_cover,
            tracks,
            unmatched: vec![],
        })
    }

    async fn fetch_artist(&self, id: &str) -> Result<ResolveResult> {
        let payload = json!({
            "variables": {
                "uri": format!("spotify:artist:{id}"),
                "locale": "",
            },
            "operationName": "queryArtistOverview",
            "extensions": {
                "persistedQuery": {
                    "version": 1,
                    "sha256Hash": HASH_ARTIST_OVERVIEW,
                }
            }
        });
        let resp = self.query(&payload).await?;
        let artist = resp
            .pointer("/data/artistUnion")
            .context("Spotify artist not found")?;
        let name = str_at(artist, "/profile/name");
        let cover_url = best_cover(artist.pointer("/visuals/avatarImage"));
        let items = artist
            .pointer("/discography/topTracks/items")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let mut tracks = Vec::new();
        for item in &items {
            if let Some(td) = item.get("track") {
                if let Some(t) = format_track_node(td, None, "", &name, "", 0, 0) {
                    tracks.push(t);
                }
            }
        }
        Ok(ResolveResult {
            kind: "artist".into(),
            name: if name.is_empty() { "Artist".into() } else { name },
            cover_url,
            tracks,
            unmatched: vec![],
        })
    }

    async fn expand_short_url(&self, raw: &str) -> Result<String> {
        let resp = self.client.get(raw).send().await.context("expanding Spotify short link")?;
        Ok(resp.url().to_string())
    }

    async fn query(&self, payload: &Value) -> Result<Value> {
        for attempt in 0..2 {
            self.ensure_auth().await?;
            let st = self.state.lock().unwrap().clone();
            let resp = self
                .client
                .post("https://api-partner.spotify.com/pathfinder/v2/query")
                .header("Authorization", format!("Bearer {}", st.access_token))
                .header("Client-Token", &st.client_token)
                .header("Spotify-App-Version", &st.client_version)
                .header("User-Agent", DEFAULT_USER_AGENT)
                .json(payload)
                .send()
                .await
                .context("querying Spotify")?;
            let status = resp.status().as_u16();
            if status == 401 && attempt == 0 {
                self.reset_tokens();
                continue;
            }
            if status != 200 {
                bail!("Spotify API returned HTTP {status}");
            }
            return resp.json().await.context("parsing Spotify JSON");
        }
        bail!("Spotify authentication failed")
    }

    fn reset_tokens(&self) {
        let mut st = self.state.lock().unwrap();
        st.access_token.clear();
        st.access_expiry_ms = 0;
        st.client_token.clear();
        st.client_expiry_ms = 0;
        self.persist(&st);
    }

    async fn ensure_auth(&self) -> Result<()> {
        let now = now_ms();
        {
            let st = self.state.lock().unwrap();
            if st.access_usable(now) && st.client_usable(now) && !st.client_version.is_empty() {
                return Ok(());
            }
        }
        let _guard = self.init_lock.lock().await;
        let now = now_ms();
        let mut st = self.state.lock().unwrap().clone();
        if st.access_usable(now) && st.client_usable(now) && !st.client_version.is_empty() {
            return Ok(());
        }

        if st.client_version.is_empty() || st.device_id.is_empty() {
            self.fetch_session_info(&mut st).await?;
        }
        if !st.access_usable(now_ms()) {
            self.fetch_access_token(&mut st).await?;
        }
        if !st.client_usable(now_ms()) {
            self.fetch_client_token(&mut st).await?;
        }
        self.persist(&st);
        *self.state.lock().unwrap() = st;
        Ok(())
    }

    async fn fetch_session_info(&self, st: &mut SessionState) -> Result<()> {
        let mut req = self
            .client
            .get("https://open.spotify.com")
            .header("User-Agent", DEFAULT_USER_AGENT);
        let cookies = st.cookie_header();
        if !cookies.is_empty() {
            req = req.header("Cookie", cookies);
        }
        let resp = req.send().await.context("loading Spotify session page")?;
        if !resp.status().is_success() {
            bail!("Spotify session page returned HTTP {}", resp.status());
        }
        collect_cookies(resp.headers(), st);
        let html = resp.text().await?;
        if let Some(cfg_b64) = extract_between(&html, "<script id=\"appServerConfig\" type=\"text/plain\">", "</script>") {
            if let Ok(decoded) = BASE64.decode(cfg_b64.trim()) {
                if let Ok(cfg) = serde_json::from_slice::<Value>(&decoded) {
                    if let Some(ver) = cfg.get("clientVersion").and_then(|v| v.as_str()) {
                        st.client_version = ver.to_owned();
                    }
                }
            }
        }
        if st.client_version.is_empty() {
            st.client_version = "1.2.80.0.g00000000".into();
        }
        if st.device_id.is_empty() {
            st.device_id = st
                .cookies
                .get("sp_t")
                .cloned()
                .unwrap_or_else(|| hex_lower(&rand::random::<[u8; 16]>()));
        }
        Ok(())
    }

    async fn fetch_access_token(&self, st: &mut SessionState) -> Result<()> {
        let code = generate_totp(now_ms() / 1000);
        let url = format!(
            "https://open.spotify.com/api/token?reason=init&productType=web-player&totp={code}&totpVer={TOTP_VERSION}&totpServer={code}"
        );
        let mut req = self
            .client
            .get(&url)
            .header("User-Agent", DEFAULT_USER_AGENT)
            .header("Content-Type", "application/json;charset=UTF-8");
        let cookies = st.cookie_header();
        if !cookies.is_empty() {
            req = req.header("Cookie", cookies);
        }
        let resp = req.send().await.context("fetching Spotify visitor token")?;
        if !resp.status().is_success() {
            bail!("Spotify token endpoint returned HTTP {}", resp.status());
        }
        collect_cookies(resp.headers(), st);
        let data: Value = resp.json().await.context("parsing Spotify token JSON")?;
        let token = data.get("accessToken").and_then(|v| v.as_str()).unwrap_or("");
        let cid = data.get("clientId").and_then(|v| v.as_str()).unwrap_or("");
        if token.is_empty() || cid.is_empty() {
            bail!("Spotify visitor token response was incomplete");
        }
        st.access_token = token.to_owned();
        st.client_id = cid.to_owned();
        st.access_expiry_ms = data
            .get("accessTokenExpirationTimestampMs")
            .and_then(|v| v.as_u64())
            .unwrap_or_else(|| now_ms() + 30 * 60 * 1000);
        Ok(())
    }

    async fn fetch_client_token(&self, st: &mut SessionState) -> Result<()> {
        let payload = json!({
            "client_data": {
                "client_version": st.client_version,
                "client_id": st.client_id,
                "js_sdk_data": {
                    "device_brand": "unknown",
                    "device_model": "unknown",
                    "os": "windows",
                    "os_version": "NT 10.0",
                    "device_id": st.device_id,
                    "device_type": "computer",
                }
            }
        });
        let resp = self
            .client
            .post("https://clienttoken.spotify.com/v1/clienttoken")
            .header("Accept", "application/json")
            .header("User-Agent", DEFAULT_USER_AGENT)
            .json(&payload)
            .send()
            .await
            .context("fetching Spotify client token")?;
        if !resp.status().is_success() {
            bail!("Spotify clienttoken returned HTTP {}", resp.status());
        }
        let data: Value = resp.json().await?;
        let token = data
            .pointer("/granted_token/token")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if token.is_empty() {
            bail!("Spotify clienttoken missing granted_token");
        }
        let ttl_s = data
            .pointer("/granted_token/expires_after_seconds")
            .and_then(|v| v.as_u64())
            .unwrap_or(3600);
        st.client_token = token.to_owned();
        st.client_expiry_ms = now_ms() + ttl_s * 1000;
        Ok(())
    }

    fn persist(&self, st: &SessionState) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec(st) {
            let tmp = self.path.with_extension("json.tmp");
            if std::fs::write(&tmp, bytes).is_ok() {
                let _ = std::fs::rename(&tmp, &self.path);
            }
        }
    }
}

pub fn looks_like_spotify_url(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    lower.starts_with("spotify:")
        || lower.contains("open.spotify.com/")
        || lower.contains("play.spotify.com/")
        || lower.contains("embed.spotify.com")
        || lower.contains("spotify.link/")
        || lower.contains("spoti.fi/")
}

fn is_short_spotify_url(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    lower.contains("spotify.link/") || lower.contains("spoti.fi/")
}

/// Parses Spotify URLs (`open.spotify.com/intl-es/track/...`, `embed`, etc.) and `spotify:` URIs.
pub fn parse_spotify_url(raw: &str) -> Option<SpotifyTarget> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("spotify:") {
        let parts: Vec<&str> = rest.split(':').collect();
        // Handle `spotify:user:<u_id>:playlist:<id>` as well as `spotify:track:<id>`.
        if parts.len() >= 2 {
            let kind = parts[parts.len() - 2];
            let id = parts[parts.len() - 1].split(['?', '#']).next()?;
            return make_target(kind, id);
        }
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if !host.ends_with("spotify.com") {
        return None;
    }
    if host.starts_with("embed.") {
        for (k, v) in parsed.query_pairs() {
            if k == "uri" {
                return parse_spotify_url(&v);
            }
        }
    }
    let segs: Vec<&str> = parsed
        .path_segments()?
        .filter(|s| !s.is_empty() && *s != "embed" && !s.starts_with("intl-"))
        .collect();
    // Skip `user/<name>/` before `playlist/<id>`.
    for win in segs.windows(2) {
        if let Some(t) = make_target(win[0], win[1]) {
            return Some(t);
        }
    }
    None
}

fn make_target(kind: &str, id: &str) -> Option<SpotifyTarget> {
    let id = id.trim();
    if id.len() < 10 || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    match kind.to_ascii_lowercase().as_str() {
        "track" => Some(SpotifyTarget::Track(id.to_owned())),
        "album" => Some(SpotifyTarget::Album(id.to_owned())),
        "playlist" => Some(SpotifyTarget::Playlist(id.to_owned())),
        "artist" => Some(SpotifyTarget::Artist(id.to_owned())),
        _ => None,
    }
}

/// Generates the 6-digit TOTP code matching `spotify-web/index.js::generateTOTP`.
pub fn generate_totp(unix_secs: u64) -> String {
    let mut joined = String::new();
    for (i, &b) in TOTP_SECRET_61.iter().enumerate() {
        let transformed = b ^ (((i % 33) + 9) as u8);
        joined.push_str(&transformed.to_string());
    }
    // `spotify-web` encodes the decimal string's ASCII bytes directly as the HMAC-SHA1 key
    // (hex-bytes → base32 → base32Decode is an identity transform on `joined.as_bytes()`).
    let counter = unix_secs / 30;
    let hash = hmac_sha1(joined.as_bytes(), &counter.to_be_bytes());
    let offset = (hash[19] & 0x0f) as usize;
    let bin = ((u32::from(hash[offset] & 0x7f)) << 24)
        | (u32::from(hash[offset + 1]) << 16)
        | (u32::from(hash[offset + 2]) << 8)
        | u32::from(hash[offset + 3]);
    format!("{:06}", bin % 1_000_000)
}

/// Converts a 22-character base62 Spotify ID to a 32-character lowercase hex GID.
pub fn spotify_id_to_hex_gid(id: &str) -> Option<String> {
    const ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let mut val = 0u128;
    for b in id.bytes() {
        let pos = ALPHABET.iter().position(|&c| c == b)? as u128;
        val = val.checked_mul(62)?.checked_add(pos)?;
    }
    Some(format!("{val:032x}"))
}

/// Extracts an ISRC from Spotify's raw protobuf track metadata response.
pub fn extract_isrc_from_proto(bytes: &[u8]) -> Option<String> {
    let needle = b"isrc";
    let mut i = 0;
    while i + needle.len() + 14 <= bytes.len() {
        if &bytes[i..i + 4] == needle {
            let mut j = i + 4;
            while j < bytes.len() && j < i + 10 && bytes[j] < 0x20 {
                j += 1;
            }
            if j + 12 <= bytes.len() && bytes[j..j + 12].iter().all(|b| b.is_ascii_alphanumeric()) {
                let isrc = String::from_utf8_lossy(&bytes[j..j + 12]).to_ascii_uppercase();
                // Standard ISRC: 2 letters + 3 alnum + 7 digits.
                if isrc.as_bytes()[..2].iter().all(|b| b.is_ascii_alphabetic())
                    && isrc.as_bytes()[5..].iter().all(|b| b.is_ascii_digit())
                {
                    return Some(isrc);
                }
            }
        }
        i += 1;
    }
    None
}

fn format_track_node(
    td: &Value,
    fallback_id: Option<&str>,
    fallback_album: &str,
    fallback_album_artist: &str,
    fallback_cover: &str,
    fallback_total_tracks: u32,
    fallback_total_discs: u32,
) -> Option<RemoteTrack> {
    let id = str_at(td, "/id")
        .if_empty(|| id_from_uri(&str_at(td, "/uri")))
        .if_empty(|| fallback_id.unwrap_or("").to_owned());
    let title = str_at(td, "/name");
    if id.is_empty() || title.is_empty() {
        return None;
    }
    let artist = join_artists(td.pointer("/artists/items")).if_empty(|| {
        let mut names = collect_artist_names(td.pointer("/firstArtist/items"));
        for n in collect_artist_names(td.pointer("/otherArtists/items")) {
            if !names.contains(&n) {
                names.push(n);
            }
        }
        names.join(", ")
    });
    let album_obj = td.get("albumOfTrack").unwrap_or(&Value::Null);
    let album = str_at(album_obj, "/name").if_empty(|| fallback_album.to_owned());
    let album_artist = join_artists(album_obj.pointer("/artists/items"))
        .if_empty(|| fallback_album_artist.to_owned())
        .if_empty(|| artist.clone());
    let cover_url = best_cover(album_obj.get("coverArt")).if_empty(|| fallback_cover.to_owned());
    let duration_ms = td
        .pointer("/duration/totalMilliseconds")
        .or_else(|| td.pointer("/trackDuration/totalMilliseconds"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let release_date = normalize_spotify_date(album_obj.get("date"));
    let track_number = td.get("trackNumber").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let total_tracks = album_obj
        .pointer("/tracks/totalCount")
        .and_then(|v| v.as_u64())
        .map(|n| n as u32)
        .filter(|&n| n > 0)
        .unwrap_or(fallback_total_tracks);
    let disc_number = td.get("discNumber").and_then(|v| v.as_u64()).unwrap_or(1).max(1) as u32;
    let total_discs = fallback_total_discs.max(disc_number);
    let url = format!("https://open.spotify.com/track/{id}");

    Some(RemoteTrack {
        id: format!("spotify:{id}"),
        title,
        artist,
        album,
        album_artist,
        track_number,
        total_tracks,
        disc_number,
        total_discs,
        year: parse_year(&release_date),
        release_date,
        genre: String::new(),
        duration_ms,
        isrc: String::new(),
        cover_url,
        source_url: url,
        source: "spotify".into(),
        spotify_id: Some(id),
        qobuz_id: None,
        tidal_id: None,
    })
}

fn collect_artist_names(items: Option<&Value>) -> Vec<String> {
    let mut names = Vec::new();
    for item in items.and_then(|v| v.as_array()).into_iter().flatten() {
        let name = str_at(item, "/profile/name").if_empty(|| str_at(item, "/name"));
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

fn join_artists(items: Option<&Value>) -> String {
    collect_artist_names(items).join(", ")
}

fn best_cover(cover_art: Option<&Value>) -> String {
    let Some(sources) = cover_art.and_then(|v| v.get("sources")).and_then(|v| v.as_array()) else {
        return String::new();
    };
    sources
        .iter()
        .filter_map(|s| {
            let url = s.get("url")?.as_str()?.trim();
            let w = s.get("width").and_then(|v| v.as_u64()).unwrap_or(0);
            (!url.is_empty()).then_some((w, url.to_owned()))
        })
        .max_by_key(|(w, _)| *w)
        .map(|(_, u)| u)
        .unwrap_or_default()
}

fn normalize_spotify_date(date: Option<&Value>) -> String {
    let Some(d) = date else { return String::new() };
    if let Some(iso) = d.get("isoString").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        return iso.get(..10).unwrap_or(iso).to_owned();
    }
    if let Some(y) = d.get("year").and_then(|v| v.as_u64()) {
        return y.to_string();
    }
    String::new()
}

fn str_at(v: &Value, ptr: &str) -> String {
    v.pointer(ptr)
        .and_then(|x| x.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

fn id_from_uri(uri: &str) -> String {
    uri.rsplit(':').next().unwrap_or("").trim().to_owned()
}

fn collect_cookies(headers: &reqwest::header::HeaderMap, st: &mut SessionState) {
    for val in headers.get_all(reqwest::header::SET_COOKIE) {
        if let Ok(s) = val.to_str() {
            if let Some(pair) = s.split(';').next() {
                if let Some((k, v)) = pair.split_once('=') {
                    let k = k.trim();
                    let v = v.trim();
                    if !k.is_empty() {
                        st.cookies.insert(k.to_owned(), v.to_owned());
                        if k == "sp_t" && !v.is_empty() {
                            st.device_id = v.to_owned();
                        }
                    }
                }
            }
        }
    }
}

fn extract_between<'a>(haystack: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let i = haystack.find(start)? + start.len();
    let rest = &haystack[i..];
    let j = rest.find(end)?;
    Some(&rest[..j])
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

trait IfEmpty {
    fn if_empty(self, f: impl FnOnce() -> String) -> String;
}
impl IfEmpty for String {
    fn if_empty(self, f: impl FnOnce() -> String) -> String {
        if self.is_empty() { f() } else { self }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_spotify_url_shapes() {
        assert_eq!(
            parse_spotify_url("https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC?si=abc"),
            Some(SpotifyTarget::Track("4uLU6hMCjMI75M1A2tKUQC".into()))
        );
        assert_eq!(
            parse_spotify_url("https://open.spotify.com/intl-es/album/6QaVfG1pHYl1z15ZxkvVDW"),
            Some(SpotifyTarget::Album("6QaVfG1pHYl1z15ZxkvVDW".into()))
        );
        assert_eq!(
            parse_spotify_url("https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M"),
            Some(SpotifyTarget::Playlist("37i9dQZF1DXcBWIGoYBM5M".into()))
        );
        assert_eq!(
            parse_spotify_url("spotify:track:4uLU6hMCjMI75M1A2tKUQC"),
            Some(SpotifyTarget::Track("4uLU6hMCjMI75M1A2tKUQC".into()))
        );
        assert_eq!(
            parse_spotify_url("spotify:user:spotify:playlist:37i9dQZF1DXcBWIGoYBM5M"),
            Some(SpotifyTarget::Playlist("37i9dQZF1DXcBWIGoYBM5M".into()))
        );
    }

    #[test]
    fn spotify_gid_and_totp_are_valid() {
        // Verified against Spotify's base62 alphabet (0-9a-zA-Z).
        assert_eq!(
            spotify_id_to_hex_gid("4uLU6hMCjMI75M1A2tKUQC").as_deref(),
            Some("93bc414a606747b2b612491ef83d5a3e")
        );
        let code = generate_totp(1_767_225_600);
        assert_eq!(code.len(), 6);
        assert!(code.bytes().all(|b| b.is_ascii_digit()));
    }

    #[test]
    fn proto_isrc_extraction() {
        let sample = b"\x0a\x04isrc\x12\x0cGBARL9300135\x18\x01";
        assert_eq!(extract_isrc_from_proto(sample).as_deref(), Some("GBARL9300135"));
    }
}
