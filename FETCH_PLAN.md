# Get Music (`core/src/fetch/`) — Feature Plan

Separate design document for adding built-in song/album/playlist discovery, import, and lossless
downloading directly to **music-stream** on **Linux, Windows, and Android** (without Python, Node,
QuickJS, or FFmpeg).

---

## Goals

1. **Same capabilities on every device (Linux, Windows, Android):** pure Rust inside
   `musicstream-core` (`core/src/fetch/`), zero external runtimes.
2. **Primary workflow:** paste a Spotify link (track, album, playlist, artist) or search by name,
   or import a local `.csv` / `.m3u` / `.m3u8` playlist, then fetch **Qobuz 16-bit FLAC** by
   default with **Tidal 16-bit FLAC (`LOSSLESS`)** as automatic fallback.
3. **Configurable options exposed in the UI:**
   - Quality tier: **16-bit FLAC** (default), **24-bit / 96 kHz** (`hi-res`), **24-bit / 192 kHz** (`hi-res-max`, Qobuz).
   - Provider order & fallback toggle: **Qobuz → Tidal** (default), **Tidal → Qobuz**, **Qobuz only**, **Tidal only**.
   - **Also save as playlist** toggle when fetching a Spotify playlist or importing a CSV/M3U file.
   - **Embed synced lyrics** toggle (on by default, via LRCLib).
   - Optional **Custom Qobuz endpoint** (`qobuz-rest-api` + optional API key) and **Custom Tidal
     endpoint** (`hifi-api`) so users can self-host or swap download backends without rebuilding.
4. **Seamless landing in `music-stream`'s existing library architecture:**
   - **Android (phone owns the library):** downloads to `Music/music-stream/.incoming/`, embeds
     tags + artwork + synced lyrics via `lofty`, calls existing `library.place(...)`, and triggers
     a debounced rescan so tracks appear immediately and replicate to paired PCs.
   - **Desktop (PC streams from phone):** downloads to `<app_data>/fetch-staging/`, embeds tags +
     artwork + synced lyrics, and hands the file to the existing `addToPhone` queue
     (`downloads.rs` + `remote.rs`). If the phone is offline, staged files stay intact for
     auto-retry on reconnect or manual **Try again**; staged files are cleaned up once cached/aged
     out (respecting `remote.rs`'s 10-minute `plant_seeds` window).
   - **Synced playlists:** both `library.place()` (Android) and `PutReply::Saved` / `AlreadyThere`
     (PC) return the exact `TrackId`. Once a batch completes and the index contains those IDs, the
     app creates a Loro-synced playlist automatically if requested.

---

## Architecture

### 1. Core Rust module (`core/src/fetch/`)

Added dependencies to `core/Cargo.toml` (pure Rust, cross-compiles cleanly to Linux/Windows/Android, zero C/OpenSSL/`aws-lc-rs` deps):
- `reqwest` (`rustls-no-provider`, `http2`, `json`, `stream`) + `rustls` (`ring`, `tls12`) + `webpki-roots`
- `sha2`, `base64`, `futures-util`, `time`, `url` (pure-Rust SHA-1/HMAC-SHA1/HMAC-SHA256 in `mod.rs`)
- Uses existing `lofty`, `tokio`, `serde`, `serde_json`, `blake3`, `rand`.

Submodules:

| File | Responsibility |
|---|---|
| `mod.rs` | Public types (`RemoteTrack`, `ResolveResult`, `FetchConfig`, `Quality`, `ProviderMode`, `FetchOutcome`, `VerifyCallback`), `Fetcher` coordinator, settings persistence (`fetch-config.json`), fallback orchestration, track scoring & matching, and clean audio-extension staging (`dl-<rand>.flac`). |
| `zarz.rs` | `ZARZ-HMAC-V1` signed-session client for `https://api.zarz.moe/v2`: `/bootstrap`, `/challenge`, `/session/exchange`, `/session/refresh`, `/tickets`, rolling window HMAC signing, persisted session JSON per scope (`qobuz`, `tidal`), and `mornye://session-grant` copy/paste verification (`submit_grant` / `parse_grant_input`) so it never hijacks the Mornye app's URL scheme. |
| `spotify.rs` | Anonymous Spotify Web visitor session (session page → TOTP → access token → client token) + Pathfinder GraphQL queries for `searchDesktop`, `getTrack`, `getAlbum`, `fetchPlaylist`, `queryArtistOverview`, plus Spotify URL/URI/short-link parsing and ISRC lookup (via Spotify protobuf metadata / Deezer ISRC fallback). |
| `qobuz.rs` | Qobuz track search (signed `/v2/qbz/track/search` + public `www.qobuz.com/api.json/0.2/track/search` fallback), ISRC / scored metadata matching, direct FLAC URL resolution via optional custom `qobuz-rest-api` endpoint or `api.zarz.moe/v2/dl/qbz` (`cd` / `hi-res` / `hi-res-max`), and streaming download with byte progress & cancellation. |
| `tidal.rs` | Tidal search (`tidal.com/v1/search/tracks` via public web OAuth client-credentials grant or public token), ISRC / scored matching, lossless download via optional custom `hifi-api` endpoint or `api.zarz.moe/v2/dl/tid` (both BTS base64 direct `.flac` and DASH MPD XML segments, FLAC in fragmented MP4, unwrapped to plain `.flac` by `fmp4.rs`), and streaming download with progress & cancellation. |
| `playlist_import.rs` | Local `.csv` (Exportify, Soundiiz, custom headers, bare links, `Artist - Title`) and `.m3u` / `.m3u8` (`#EXTINF`, paths, URLs) parser + async track matcher (URL → ISRC → scored search with configurable minimum score; reports unmatched rows cleanly). |
| `tagger.rs` | Fetches full-res album cover art and synced lyrics (LRCLib `/api/get` with `/api/search` fallback) and writes complete Vorbis Comments + `LYRICS` + Front Cover picture (`METADATA_BLOCK_PICTURE`) into downloaded files using `lofty` content probing. |

### 2. App shell (`app/src-tauri/src/fetch.rs`)

Shared Tauri manager wired on **both Desktop and Android** (dispatched from `desktop.rs` and `android.rs`):
- `fetchConfig` / `setFetchConfig` — read/update persisted `FetchConfig` (quality, provider mode, lyrics, custom endpoints).
- `fetchSearch` — smart query handler: auto-detects Spotify URLs/URIs (track, album, playlist, artist) vs Qobuz/Tidal URLs vs free-text search (Spotify first, Qobuz/Deezer fallback if Spotify anonymous auth fails).
- `fetchImportPlaylist` — parses CSV/M3U content (received as text from `<input type="file">` on both desktop & Android, or file path on desktop), matches rows in background with progress events, returns matched tracks + unmatched rows.
- `fetchStart` — queues one or more `RemoteTrack`s (plus optional `playlistName`) for sequential background download + tagging + placement:
  - Emits `fetch-state` events (active queue, per-track progress, active provider/quality, verification URL if needed, completed/failed counts).
  - On **Android**: stages into `Music/music-stream/.incoming/`, validates via `lofty`, calls `library.place(...)`, triggers debounced `node.rescan()` (3s after last song), and creates/updates the Loro playlist once indexed.
  - On **Desktop**: stages into `<app_data>/fetch-staging/`, hands off to `downloads.rs` (`enqueue_fetched`), tracks `TrackId`s on `Saved`/`AlreadyThere`, auto-retries failed uploads on `core-event` phone reconnect, creates/updates the Loro playlist once indexed, and cleans up staging files older than 15 minutes once confirmed uploaded.
- `fetchCancel` / `fetchClear` / `fetchRetry` / `fetchClearSessions` / `fetchSubmitGrant` — queue controls, session reset, and verification grant submission.
- `openUrl` — opens a browser URL (for `api.zarz.moe` verification challenge): `xdg-open` / `open` / `rundll32 url.dll,FileProtocolHandler` on Desktop, and a new `openUrl` command in `LanSyncPlugin.kt` (`Intent.ACTION_VIEW`) on Android.

### 3. UI (`app/src/GetMusic.jsx`, wired in `Desktop.jsx` & `Phone.jsx`)

Shared React component styled in `music-stream`'s OLED black + orange theme (`--bg: #000`, `--accent: #ff7a1a`):
- **Desktop:** "Get music" item in the sidebar (under Library) + active fetch banner/progress card.
- **Phone:** "Get music" entry in the **More** tab (and quick action button in header/Playlists) so Android users can search, paste Spotify links, import CSV/M3U playlists, toggle options, and monitor downloads natively.
- **Controls on the Get Music page:**
  - Single input box: *"Search songs or paste a Spotify / Qobuz / Tidal link…"* + **Import `.csv` / `.m3u`** button.
  - Collapsible **Options** bar with quick pills always visible:
    - Quality (`16-bit FLAC` / `24-bit 96k` / `24-bit Max`)
    - Providers (`Qobuz → Tidal` / `Tidal → Qobuz` / `Qobuz only` / `Tidal only`)
    - Synced lyrics toggle
    - Custom Qobuz / Tidal endpoint fields (advanced)
    - Clear signed sessions button
  - Results list with album art, title, artist, album, duration, **"In library"** badge (matched against the user's live library by normalized title + artist), per-track download button, and **"Get all"** + **"Also save as playlist"** checkbox for albums/playlists/imports.
  - Verification banner if `api.zarz.moe` requests browser verification, with an **"Open verification"** button, one-tap **"Paste link"** clipboard button, and manual grant paste input.
  - Live download queue panel showing each track's phase (`Matching…`, `Downloading (Qobuz 16-bit)…`, `Tagging & lyrics…`, `Sending to phone…`, `Added`, `Already in library`, `Failed`), Cancel, Retry failed, and Clear.

---

## Verification & Tests

1. **Unit tests (`cargo test -p musicstream-core`):**
   - `ZARZ-HMAC-V1` signature vector verification against Mornye's spec.
   - Spotify URL/URI parsing (track, album, playlist, artist, embed, query params) & TOTP code generation.
   - CSV (Exportify, Soundiiz, delimiter auto-detect, headerless `Artist - Title`, bare URLs) & M3U/M3U8 parsing.
   - Track candidate matching & scoring (exact ISRC, title/artist normalization, duration mismatch penalty).
   - Tidal BTS base64 manifest decoding & Qobuz response parsing.
   - `lofty` FLAC tagging round-trip (writing title, artist, album, ISRC, synced lyrics, cover art, then reading back with `library::read_track` + `library::read_lyrics`).
2. **UI tests (`cd app && npm test`):** existing tests stay green + unit tests for local-library duplicate badge matching.
3. **Builds:**
   - `cargo test -p musicstream-core -p player`
   - `cargo check --workspace` (desktop)
   - `cd app && npm run build` (Vite frontend bundle)
   - Check Android cross-compile if NDK/target is configured on this machine.
