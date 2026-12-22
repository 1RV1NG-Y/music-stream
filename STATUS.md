# Status: where the work stands

Read `PLAN.md` first (the agreed design; §8 is the work plan, §12 the review log). This file
says what is done, what is verified, and exactly what is left, so work can resume from here.

Last updated: 2026-12-13: Windows drops its system title bar (below, Known gaps). Adding songs
from the PC to the phone is built (PLAN §13; the user
waived review), checked on the S22 from Linux; the user tried it all on Linux the same day: works. 2026-11-08: downloads to the PC and synced lyrics (below); visualizer designs
in `design/visualizers.html` await polish. 2026-11-07: Opus support. The user has used the desktop, phone-player and
hiding builds since 2026-10-30 on Linux, Windows (their own build) and the S22: all works as
expected.

2026-10-29: The plan has passed two reviews by Astra (go-ahead for M0). Then the
user reprioritized: **a usable build first (U1, PLAN §8)**, measurements after. U1 is built,
installed on the user's Linux PC and S22, and plays end to end. Astra's third review found two
bugs (fixed below). The user checked the main device paths and waived the edge cases; next
come app features (see Next).

## Done

| Step | Verified by |
|---|---|
| Plan revised for Astra's two reviews (PLAN §12); look decided: OLED black, orange accents (§7) | Astra's second review: go-ahead for M0 |
| Core forked from reader-sync `4fab02e` into `core/` (`musicstream-core`): identity, pairing, mDNS, replicated doc, store, dialing/backoff. Books, positions, holdings and file transfer removed. New identifiers: ALPNs `music/sync/1`, `music/pair/1`; code prefix `MUSIC1`; UDP 47120; store magic `MUSTLOG1`/`MUSTSNP1` | `cargo test -p musicstream-core`: 11 pass (store recovery, framing, tickets, settings/devices, unsaved-change and failed-pairing scenarios over real QUIC) |

Fork notes: `4fab02e` is newer than PLAN §2's `72541e1`; the core diff between them is one
test helper and one RPC line. Extra streams on a sync connection carry the stream protocol
(PLAN §5). `model.rs` keeps settings, devices, addresses and the library head; playlists and
favorites arrive with `TrackRef` (PLAN §3–§4).

## U1: usable build (PLAN §8)

| Piece | Where | Verified by |
|---|---|---|
| Phone library: folder walk, fingerprints/revs, tags (lofty), 512 px JPEG art, aliases (normalized, one hop), index snapshot (postcard + zstd) | `core/src/library.rs` | 6 unit tests: unchanged rescan keeps the hash; two volumes → two ids; mid-file edit with mtime restored → new rev; move → alias, move back → reversed, delete → unresolved; move with a duplicate → no alias; serving refuses changed / renamed-over files |
| Stream protocol (Index, Read, Art) on extra QUIC streams; serving with per-block revision checks and positional reads; library head published through the replicated doc so PCs refresh at once | `core/src/node/stream.rs`, `proto.rs`, `model.rs` | `core/tests/stream.rs` (two nodes over real QUIC) |
| PC side: cached index, art cache, on-demand fetch (from the wanted block, restarts on far seeks), whole-track cache with LRU, reads interruptible by the player | `core/src/remote.rs` | same: random and concurrent reads match; cached track plays with the phone gone; changed file → error + index catches up; a stalled read is released by the interrupt within 500 ms; constant seeking while blocks arrive breaks no read (`readErrors` = 0; the old loop broke 9) |
| Player: symphonia decode, ReplayGain, channel mapping, rubato (FFT) resampling, 1 s lock-free ring, cpal callback that never waits, gapless, accurate seek, queue ops | `player/` | 8 tests rendering to a buffer: gapless sample-exact at 44.1; continuous through 44.1→48; 192 kHz mono → 48 kHz stereo at the right pitch and length; downmix; seek; skip away from a stalled track plays the next within 200 ms; **real-time gapless** (10 ms device-style pulls, silence counted, next tracks 300 ms slow to open: no gap, sample-exact); **pause and status during a stall** (pause silences the output and shows at once; position moves; an empty ring while playing reports buffering) |
| App shell from reader-sync (Tauri, Android service, tray), `music` command, `art:` scheme, queue/volume saved and restored paused | `app/src-tauri/` | user (first build): pairs and plays on Linux + S22, phone locked. Full checklist below still open |
| UI: OLED black / orange; albums, album page, artists, songs, search, queue, player bar; phone screen (status, rescan, devices, background serving) | `app/src/` | `npm test` (grouping, search, formats); used by the user on Linux and the S22 |

**Astra's third review (2026-10-29), fixed:**
1. *A wake for a seek could cancel a block read halfway*, leaving the stream mid-frame and
   the next read misparsing audio bytes as a header (retries, stalls). Now a task of its own
   reads each stream's events whole and hands them over a channel; a wake never touches the
   stream. Test: `constant_seeking_never_breaks_a_read`.
2. *Pause didn't respond while the decoder waited for the phone*, and status froze. Now
   play/pause act on the output's flag directly, and playing/position/buffering are computed
   from the output's counters and a shared timeline, not published by the worker.
3. *Gapless claim qualified:* the earlier tests waited for samples and ignored underrun
   silence. The real-time test above closes that for the player; **listening across real FLAC
   album boundaries on the user's devices is still to do.**

**U1 device checklist (Astra), results from the user on the second build (2026-10-29):**
- Pairing: works. Playback with the phone locked: works.
- Uncached playback: most songs start almost instantly; the slowest found down the queue
  was still quick.
- Seeking forward and back within a song: good.
- Album transitions (gapless by ear), phone Wi-Fi off mid-track, cached playback offline:
  **not checked, waived by the user as edge cases** for now; they'll report issues if they
  hit them. The real-time gapless test covers the player side only.
- Outside U1, still open: Windows, the long-idle play, battery.

## Desktop features, round 1 (2026-10-30; used by the user on Linux and Windows)

| Piece | Where | Verified by |
|---|---|---|
| Shuffle (current song first, the rest random; off restores the order, keeping songs queued meanwhile after the current one) and repeat off/all/one | `player/` | 4 new tests, incl. a real bug found and fixed: near a track's end the decoder is already into the next song, so shuffle and queue edits now follow the song being heard |
| Playlists (movable lists of `TrackRef`), Liked songs, per-device play history; mergeable Loro containers | `core/src/model.rs`, `node/userdata.rs` | merge tests (edits made apart on two docs; plays from two PCs); `resolve_ref` by id, alias, or a unique fallback |
| Automatic playlists: On Repeat (≥2 plays in 30 days), Recently played, Recently added (file mtime), Most played; a play counts after half the song or 4 min | `app/src-tauri/src/desktop.rs` | builds; to be tried |
| Media keys and the desktop's now-playing panel (MPRIS; SMTC code path for Windows untested) | `app/src-tauri/src/media.rs` | registered on the session bus; `playerctl -p music_stream status` answers |
| UI: songs-first sidebar (Songs, Playlists, Albums, Artists); Songs sort Default / Name / Date added, each up or down; right-click / ⋯ menu; drag to reorder playlists and the queue, drag songs onto a sidebar playlist; queue side panel; shuffle, repeat and like in the player bar; keyboard shortcuts with a `?` sheet | `app/src/` | `npm test` (sorting); the UI itself can't be screenshotted here (GNOME refuses), so the user's look is the check |

## Phone player, hiding and folders (2026-10-30; used by the user: works as expected)

| Piece | Where | Verified by |
|---|---|---|
| Hidden songs and folders, synced (`hidden`, `hiddenFolders`); shared views (library, playlists, automatic playlists, folders) built the same from the PC's cached index or the phone's own | `core/src/model.rs`, `node/userdata.rs`, `core/src/views.rs` | folder test (counts, subfolders, prefix not a parent); 36 Rust tests pass |
| Shared `music` commands for both platforms (library, playlists, likes, hide, folders) | `app/src-tauri/src/userdata.rs` | desktop and Android builds |
| Desktop: Hide song / Hide folder in the menu; **Folders** page (switch per folder, subfolders follow) and **Hidden** page | `app/src/Desktop.jsx` | builds; not yet tried by the user |
| **Phone player:** Media3 ExoPlayer in a `MediaSessionService` (lock screen, notification, headset/Bluetooth, audio focus, unplugged); `PlayerPlugin` commands in play order; plays counted in the service and recorded via JNI | `gen/android/.../PlayerService.kt`, `PlayerPlugin.kt`, `src-tauri/src/android.rs` | on the S22 over adb: a tapped song plays (`dumpsys media_session`: PLAYING with title/artist), a system media-key pause pauses it; the phone kept serving the PC meanwhile. **Play counting on the phone not yet seen working** (needs half a song) |
| Phone UI: tabs Songs / Playlists / Albums / Artists / More; sort chips; mini player; Now Playing (cover, like, seek, shuffle, repeat, queue); ⋯ / long-press action sheet (incl. hide); More: serving status, scan, Folders, Hidden, Devices, Background serving | `app/src/Phone.jsx` | screenshots on the S22: Songs with art, mini player, Now Playing, More, Folders (Alarms 1, Download 12 / Mornye 11, Movies 9, Music 351) |

Known gaps: with shuffle on, Media3 puts "Play next" songs at a random place in the shuffled
order (needs a custom shuffle order in the service); queue reordering on the phone only with
shuffle off; two notifications while playing and serving (could be merged).

## Opus (2026-11-07)

| Piece | Where | Verified by |
|---|---|---|
| The phone's scan includes `.opus` (lofty reads its tags); R128 gains (`R128_TRACK_GAIN`, Opus's loudness tags) count as ReplayGain (+5 dB to ReplayGain's reference) | `core/src/library.rs` | unit test; a scan of real Opus files: title, artist, 30000 ms, R128 −512 → +3.0 dB |
| PC decoding: a symphonia decoder around **libopus** (built from source by `opusic-sys`, needs CMake), multistream, header output gain, encoder warm-up dropped, surround reordered to symphonia's channel order. The phone's Media3 plays Opus natively | `player/src/opus.rs` | 4 tests on ffmpeg-made files: exact lengths; gapless and in phase across two files; 5.1 centre lands on FC; header parsing. 30 s of a real song: same frame count as ffmpeg's libopus, and the same fidelity to the original FLAC (23.40 vs 23.40 dB SNR) |

A pure-Rust decoder (`opus-decoder` 0.1.1) was tried first: it panicked on real music
(overflow in its CELT code) and decoded 5.1 as silence, so libopus it is. symphonia 0.5
can't place the end padding of an Ogg stream that fits in one page (under ~1 s of audio);
real songs are unaffected.

Still to come: naming the 2 unreadable files.

## Downloads and lyrics (2026-11-08)

| Piece | Where | Verified by |
|---|---|---|
| Lyrics from the phone: a new `Lyrics` stream request answers a track's lyrics tags (`LYRICS`, `UNSYNCEDLYRICS`) or a same-named `.lrc`; timed (LRC) beats plain. The PC caches answers and, with the phone away, reads the cached file's tags | `core/src/library.rs` (`read_lyrics`), `node/stream.rs`, `remote.rs` | `core/tests/stream.rs` `the_pc_gets_lyrics_and_saves_tracks`: timed over unsynced, sidecar `.lrc`, none |
| **Download to this PC:** a background queue, one song at a time, into `<Music>/music-stream/<album artist>/<album>/<file>`; a same-size file there counts as saved, otherwise ` (2)`; written to `.part` then renamed; a 30 s stall or Cancel stops it and leaves nothing | `remote.rs` (`save_track`), `app/src-tauri/src/downloads.rs` | same test: byte-exact save; a cancelled save leaves no file; `safe_name` test (Windows-invalid characters) |
| Desktop UI: "Download to this PC" in the song menu (one or many), Download buttons on album and playlist pages, a downloads card (progress, Cancel, Show in folder, Try again for failures) | `app/src/Desktop.jsx` | builds; not yet tried by the user |
| Lyrics view, Spotify-style: the current line lit and kept a third of the way down (the user scrolling pauses that for 3 s), past lines dimmed, tap a line to seek, ♪ for instrumental gaps; plain lyrics just scroll. Desktop: microphone button in the player bar (`Y`); phone: Lyrics button on Now Playing (Back closes it) | `app/src/Lyrics.jsx`, `library.mjs` (`parseLyrics`, `lineAt`) | `npm test` (offsets, several stamps per line, word stamps); the parser over all 168 cached songs: 105 timed, 5 plain, 58 none, nothing left unparsed |

Downloads are desktop-only (the phone already has the files).

**Same day, from the user's first use:**
- **Player thread crash (fixed):** with shuffle on, playing an album after a longer queue
  panicked the player (the old queue's output marks were remapped into the new, shorter one:
  index out of bounds), and every later call failed on the poisoned lock, so the desktop went
  silent with no error. Marks are now dropped with the old queue. Test:
  `a_shorter_queue_while_shuffled_keeps_the_player_alive` (failed before the fix with the same
  panic as the user's log).
- Enhanced-LRC singer marks (`v1:`, `v2:`, `bg:`; 596 lines in the cached songs) no longer show.
- Phone album grid: one long title widened its column past the screen (`1fr` won't shrink
  below the nowrap title); now `minmax(0, 1fr)`.
- **Cover colours behind the lyrics** (desktop and phone): three soft blobs in the cover's
  colours drift slowly and fade to the next song's (`palette.mjs`: hue buckets weighted by
  chroma; each colour capped at luminance 0.16 so white text keeps ≥ 5:1 contrast; grey covers
  give greys). Covers now carry `Access-Control-Allow-Origin` so a canvas can read them.
  `npm test` covers the picker; reusable as `<CoverGlow>` for other views later.
- **Covers going blank in the player bar (fixed):** a cover that once failed to load (the
  phone busy or restarting) stayed a placeholder for every later song, since the player bar's
  image stays mounted. `useArt` (api.mjs) forgets failures when the cover changes and retries
  once after 4 s; failed palettes aren't cached either.

**Visualizers (on hold):** seven design studies in `design/visualizers.html` (not committed):
Silk, Aero, Side Bars, Horizon, Phosphor, Halo, Ribbon; voice = centred, pitched energy in
500–4000 Hz, drawn as Horizon's thin waveform line. The user wants more polish before
committing, then the real widget.

U1 cut-downs (as PLAN §8 says): whole-track cache instead of segment files; folder walk instead
of MediaStore notifications (rescan every 5 min, on start, and on "Scan again"); no playlists,
favorites, shuffle or repeat yet; no OS media keys yet.

## Adding songs from the PC (PLAN §13, 2026-12-13)

| Piece | Where | Verified by |
|---|---|---|
| Step 0: the app's own uid can create, rename, overwrite and delete audio files in `Music/` by path; names without an audio extension are refused, so staging is `Music/music-stream/.incoming/<random>.<ext>` | a temporary probe in `android.rs` (removed) | run on the S22 (PLAN §13 has the log) |
| `Put` stream request: the phone checks the switch, duplicates (size + sample, in the index and among songs placed since the last scan), the extension, 2 GiB and free space (1 GiB kept); receives on a blocking thread with BLAKE3, a 60 s stall limit; places by the file's own tags in `Music/music-stream/<album artist>/<album>/`, " (2)" on a clash; deletes the staged file on any failure; cleans staging at start; rescans and publishes 3 s after the last song | `core/src/proto.rs`, `library.rs` (`check_put`, `stage`, `place`), `node/stream.rs` (`serve_put`, `put_track`) | `core/tests/stream.rs` `the_pc_adds_songs_to_the_phone`: byte-exact placement, `AlreadyThere` before any index has it, " (2)", `../../../evil.flac` stays in the inbox, a bad hash and a cancel leave nothing, `.txt` / nearly full / switched off refused before sending, a connection closed mid-song is retried once and the song lands once |
| PC: fingerprint and full hash, skip what its own index already has, send, then copy the file into its track cache when the index lists it (matched by size + sample, re-copied under each new rev for 10 min, since Android changes a new file's rev seconds after it lands) | `core/src/remote.rs` (`add_to_phone`, `plant_seeds`) | same test, including a song touched on the phone after caching (new rev, cached again) |
| Desktop: "Add to phone" in the sidebar (Choose songs… / Choose a folder…; folders walked for audio files); drop files on the window (Linux); a card per direction (progress, Cancel, Try again, "n were already there") | `app/src-tauri/src/downloads.rs`, `app/src/Desktop.jsx`, `platform.mjs` | `folders_expand_to_their_songs`; used by the user on Linux (picker, folder, drop, card, already-there, Cancel): works |
| Phone: "Songs from computers" switch under More, on by default | `android.rs`, `Phone.jsx` | used by the user: works |

Checked on the S22 from Linux through a temporary dev harness (removed): a FLAC, an Opus, a
batch of three (50–75 ms per song), repeats answered `AlreadyThere`, all indexed and cached on
the PC; test songs deleted afterwards. Not built: the phone's "Receiving songs" notification,
a note when the inbox folder is hidden, and visibility in other apps (MediaScanner).

## M0: what's left (PLAN §8; after U1)

1. **Baseline (user):** BubbleUPnP + VLC, phone locked in a pocket, ten tries on Linux, time
   from opening VLC to music playing.
2. **Phone file access:** needs the Android shell (next: copy reader-sync's `app/` Tauri
   shell and Android service with the new identifiers, and add a debug screen that reads 100
   FLACs by path).
3. **FUSE metadata, the decision gate: passed from `adb shell`** (2026-10-29), in a scratch
   folder under `/sdcard/Music/` (removed afterwards). `/storage/emulated` is a FUSE mount.

   | Change (same size throughout) | mtime | ctime | inode |
   |---|---|---|---|
   | in-place edit | new | new | same |
   | `touch -r` back to the old mtime | restored | **new** | same |
   | edit, then `touch -r` | restored | **new** | same |
   | rename-over by a same-size file with the old mtime | restored | new | **new** |
   | plain `touch` | new | new | same |

   Times have nanosecond fields on a 4 ms tick (250 Hz); 300 writes ≥ 20 ms apart all got
   distinct ctimes. Still to confirm: the same from the app's own uid, in step 2.
4. **Throughput in Doze**, 5. **long idle**, 6. **battery:** need the Android shell, the
   service, and a minimal `Read` handler.

**The real library** (MediaStore, 2026-10-29): 398 tracks, 10.1 GB, all on
`external_primary` (no SD card). 357 FLAC, 29 AAC (`audio/mp4`), 7 MP3, 5 Ogg. Track size:
median 24.6 MB, 95th percentile 44.6 MB, largest 141.6 MB. So with the 4 GB default no
track is "oversized" (threshold 1 GB), and the index will be small. **For Track C:** check
whether the 5 Ogg files are Vorbis or Opus. (They were Opus; supported since 2026-11-07.)

## Current state of the user's devices

- **music-stream on the phone** (2026-10-29): release APK installed with `adb install -r
  app/android-dist/music-stream.apk` (build: `npm run android:build` in `app/`). Audio
  permission granted; it serves **375 tracks, 9.9 GB** (2 files unreadable, not yet checked;
  MediaStore's 398 also counts audio under `Android/` and hidden folders, which the scan skips).
- **music-stream on Linux:** installed at `~/.local/share/music-stream/music-stream` with a menu
  entry (`npm run install:linux` in `app/`). Starts cleanly: node ready, output 48 kHz f32.
- **Verified by the user (2026-10-29):** paired, library browsed on Linux, music plays end to
  end, **including with the phone locked**. (Firewall rule for UDP 47120 as below.)
- **Second install (2026-10-29, 15:26):** both devices run the build with Astra's two fixes,
  the phone header, and rescan-on-focus. The phone reconnected to the PC by itself after the
  APK was replaced. (The PC app must be restarted to run the new build.)
- Build settings changed by the user's disk-space session: `[profile.dev]` line-tables-only
  debug info (none for dependencies), and the Tauri lib no longer builds the iOS-only
  `staticlib`. Both builds work with them.

**Library gaps found:**
- 5 `.opus` files (4 songs in `Music/SpotiFLAc`, 1 podcast in `Download`): scanned and
  playable since 2026-11-07 (see Opus).
- 2 files fail to read (lofty) and are only logged at debug level. The scan report should
  carry their paths so the phone screen can name them.

- **Phone (Galaxy S22, SM-S901E, Android 16, `S901EXXSEGZH4`):** this PC is paired for
  wireless debugging (2026-10-29). The connect port changes when wireless debugging restarts:
  `adb mdns services` shows it, then `adb connect <ip:port>`. In fish:
  `set -x ANDROID_SERIAL 192.168.100.4:<port>`.
- **Firewall (when testing):** the user's Linux runs ufw; music-stream needs UDP 47120 from
  the LAN: `sudo ufw allow from 192.168.100.0/24 to any port 47120 proto udp`.

## Known gaps / notes for whoever continues

- Windows builds and releases: `.github/workflows` (the user's PR #1).
- 2026-12-21: songs Get music took from Tidal as DASH showed 0:00 and couldn't be seeked: they
  were saved as fragmented MP4, whose duration field is 0. `core/src/fetch/fmp4.rs` now unwraps
  them to plain FLAC, bit for bit. Checked with the song the user reported (FLAC MD5 passes,
  length 5:45, sample-exact seeks in the player). Installed on the Linux
  PC and the S22 the same day; the user downloaded the song again and it works.
  `.m4a` files downloaded before this stay broken until replaced.
- Since 2026-12-13 Windows has no system title bar either (`decorations: false`): the app's
  own minimize / maximize / close sit in its top bar, as on Linux. Tauri keeps it a normal
  window: native resize edges (its hit-test windows), drag with Aero snap (the OS move loop),
  double-click the top bar to maximize, Win+arrows. Not there: the Windows 11 snap-layout
  flyout on hovering the maximize button (it needs the native button's hit test, which the
  webview covers); dragging to the top of the screen and Win+Z still give snap layouts. To be
  checked by the user. Not yet checked on Windows: media keys and the SMTC panel,
  "Show in folder" for downloads, and whether playlist and queue drag-to-reorder work.
  Since 2026-12-13 `tauri.windows.conf.json` sets `dragDropEnabled: false` (Tauri's docs say
  native file drop blocks HTML5 drag and drop on Windows), so reordering should work there
  and dropping files to add them to the phone doesn't (the picker does). To be checked by the
  user.
- User preferences: no visible system title bars on any OS (window controls in the app's own header; snapping and resizing must keep working);
  OLED black with orange accents; don't re-propose settled decisions; keep this file current
  after each step. Astra reviews progress against PLAN and this file.
