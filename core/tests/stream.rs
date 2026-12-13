//! Phone and PC in one process over real QUIC: the phone serves a library from a folder, the
//! PC browses and reads it through `Remote` (PLAN.md §5–§6).

use std::{
    io::{Read, Seek, SeekFrom},
    path::Path,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

use musicstream_core::{
    Node, NodeConfig,
    library::{Library, Root},
    remote::{Remote, read_all},
};

async fn open(dir: &Path, name: &str, platform: &str) -> Node {
    Node::open(NodeConfig { data_dir: dir.to_owned(), device_name: name.into(), platform: platform.into(), port: 0, mdns: false })
        .await
        .unwrap()
}

async fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !cond() {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A file lofty accepts as FLAC: headers with tags, then `len` bytes of pseudo-random payload.
fn write_flac(path: &Path, title: &str, len: usize, seed: u8) {
    write_flac_with(path, &[format!("TITLE={title}"), "ALBUM=Test".into()], len, seed);
}

fn write_flac_with(path: &Path, comments: &[String], len: usize, seed: u8) {
    let mut f = b"fLaC".to_vec();
    let mut si = vec![0x10, 0x00, 0x10, 0x00, 0, 0, 0, 0, 0, 0];
    si.extend_from_slice(&((44100u64 << 44) | (1u64 << 41) | (15u64 << 36) | 441000).to_be_bytes());
    si.extend_from_slice(&[0; 16]);
    f.push(0x00);
    f.extend_from_slice(&(si.len() as u32).to_be_bytes()[1..]);
    f.extend_from_slice(&si);
    let mut vc = Vec::new();
    vc.extend_from_slice(&4u32.to_le_bytes());
    vc.extend_from_slice(b"test");
    vc.extend_from_slice(&(comments.len() as u32).to_le_bytes());
    for c in comments {
        vc.extend_from_slice(&(c.len() as u32).to_le_bytes());
        vc.extend_from_slice(c.as_bytes());
    }
    f.push(0x84);
    f.extend_from_slice(&(vc.len() as u32).to_be_bytes()[1..]);
    f.extend_from_slice(&vc);
    let mut x: u32 = seed as u32 + 1;
    f.extend((0..len).map(|_| {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x as u8
    }));
    std::fs::write(path, f).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_pc_browses_and_streams_the_phones_library() {
    let dirs: Vec<_> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
    let music = dirs[3].path();
    std::fs::create_dir(music.join("Album")).unwrap();
    write_flac(&music.join("Album/01.flac"), "One", 3_000_000, 1);
    write_flac(&music.join("Album/02.flac"), "Two", 700_000, 2);

    let phone = open(dirs[0].path(), "Phone", "android").await;
    let library = Arc::new(Library::open(dirs[0].path().join("music"), vec![Root { volume: "external_primary".into(), path: music.to_owned() }]).unwrap());
    phone.serve_library(library.clone());
    let pc = open(dirs[1].path(), "PC", "linux").await;
    pc.use_code(&phone.create_invite().unwrap().ticket).await.unwrap();
    let remote = Remote::open(pc.clone(), dirs[2].path().to_owned()).unwrap();
    wait_for("index arrives", || remote.index().tracks.len() == 2).await;
    assert_eq!(remote.status().source.as_deref(), Some("Phone"));

    let index = remote.index();
    let one = index.tracks.iter().find(|t| t.title == "One").unwrap().clone();
    let source_bytes = std::fs::read(music.join("Album/01.flac")).unwrap();

    // Random reads, then everything, match the file; seeks work before anything is cached.
    let no = Arc::new(AtomicBool::new(false));
    let (r1, r2) = {
        let remote = remote.clone();
        let one = one.clone();
        let no = no.clone();
        tokio::task::spawn_blocking(move || {
            let mut a = remote.open_track(&one, no.clone()).unwrap();
            let mut b = remote.open_track(&one, no).unwrap();
            let mut chunk = vec![0; 5000];
            a.seek(SeekFrom::Start(2_500_000)).unwrap();
            a.read_exact(&mut chunk).unwrap();
            let r1 = chunk.clone();
            b.seek(SeekFrom::Start(300_000)).unwrap();
            b.read_exact(&mut chunk).unwrap();
            a.seek(SeekFrom::Start(0)).unwrap();
            let all = read_all(&mut a).unwrap();
            assert_eq!(all.len() as u64, one.size());
            (r1, (chunk, all))
        })
        .await
        .unwrap()
    };
    assert_eq!(r1, source_bytes[2_500_000..2_505_000]);
    assert_eq!(r2.0, source_bytes[300_000..305_000]);
    assert!(r2.1 == source_bytes, "the whole track matches");
    wait_for("track cached", || remote.cached().contains(&(one.id, one.rev))).await;

    // With the phone gone, the cached track still plays.
    phone.shutdown().await;
    let cached = {
        let remote = remote.clone();
        let one = one.clone();
        tokio::task::spawn_blocking(move || read_all(&mut remote.open_track(&one, no).unwrap()).unwrap()).await.unwrap()
    };
    assert!(cached == source_bytes);
    pc.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_file_is_refused_and_a_stalled_read_can_be_interrupted() {
    let dirs: Vec<_> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
    let music = dirs[3].path();
    let path = music.join("a.flac");
    write_flac(&path, "A", 2_000_000, 3);
    let phone = open(dirs[0].path(), "Phone", "android").await;
    phone.serve_library(Arc::new(Library::open(dirs[0].path().join("music"), vec![Root { volume: "v".into(), path: music.to_owned() }]).unwrap()));
    let pc = open(dirs[1].path(), "PC", "linux").await;
    pc.use_code(&phone.create_invite().unwrap().ticket).await.unwrap();
    let remote = Remote::open(pc.clone(), dirs[2].path().to_owned()).unwrap();
    wait_for("index arrives", || remote.index().tracks.len() == 1).await;
    let old = remote.index().tracks[0].clone();

    // Replaced on the phone before the PC reads it: the read fails, the index catches up.
    std::thread::sleep(Duration::from_millis(20));
    write_flac(&path, "A", 2_000_000, 4);
    let err = {
        let remote = remote.clone();
        let old = old.clone();
        tokio::task::spawn_blocking(move || read_all(&mut remote.open_track(&old, Arc::new(AtomicBool::new(false))).unwrap()).unwrap_err()).await.unwrap()
    };
    assert!(format!("{err:#}").contains("changed"), "{err:#}");
    wait_for("new rev in the index", || remote.index().tracks[0].rev != old.rev).await;

    // Phone gone and nothing cached: a read waits, and the player's interrupt releases it.
    phone.shutdown().await;
    let fresh = remote.index().tracks[0].clone();
    let interrupt = Arc::new(AtomicBool::new(false));
    let waiting = {
        let remote = remote.clone();
        let interrupt = interrupt.clone();
        tokio::task::spawn_blocking(move || {
            let mut s = remote.open_track(&fresh, interrupt).unwrap();
            s.read(&mut [0; 10]).unwrap_err().to_string()
        })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!waiting.is_finished(), "the read waits for the phone");
    interrupt.store(true, std::sync::atomic::Ordering::Release);
    let kind = tokio::time::timeout(Duration::from_millis(500), waiting).await.expect("released within 500 ms").unwrap();
    assert_eq!(kind, musicstream_core::remote::INTERRUPTED);
    pc.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn constant_seeking_never_breaks_a_read() {
    let dirs: Vec<_> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
    let music = dirs[3].path();
    write_flac(&music.join("long.flac"), "Long", 12_000_000, 5);
    let phone = open(dirs[0].path(), "Phone", "android").await;
    phone.serve_library(Arc::new(Library::open(dirs[0].path().join("music"), vec![Root { volume: "v".into(), path: music.to_owned() }]).unwrap()));
    let pc = open(dirs[1].path(), "PC", "linux").await;
    pc.use_code(&phone.create_invite().unwrap().ticket).await.unwrap();
    let remote = Remote::open(pc.clone(), dirs[2].path().to_owned()).unwrap();
    wait_for("index arrives", || remote.index().tracks.len() == 1).await;
    let track = remote.index().tracks[0].clone();
    let source = std::fs::read(music.join("long.flac")).unwrap();
    let source = Arc::new(source);

    // Playback reads straight through while a second reader seeks every few milliseconds, so
    // the fetcher is woken again and again while blocks are arriving.
    let run = |seeking: bool| {
        let (remote, track, source) = (remote.clone(), track.clone(), source.clone());
        tokio::task::spawn_blocking(move || {
            let mut s = remote.open_track(&track, Arc::new(AtomicBool::new(false))).unwrap();
            let mut buf = vec![0; 3000];
            let mut x: u64 = 7;
            let started = std::time::Instant::now();
            let mut pos = 0u64;
            while started.elapsed() < Duration::from_secs(4) && pos + 3000 < track.size() {
                if seeking {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    pos = (x >> 33) % (track.size() - 3000);
                    s.seek(SeekFrom::Start(pos)).unwrap();
                    std::thread::sleep(Duration::from_millis(3));
                }
                let t = std::time::Instant::now();
                s.read_exact(&mut buf).unwrap();
                assert!(t.elapsed() < Duration::from_secs(2), "a read took {:?}", t.elapsed());
                assert_eq!(buf[..], source[pos as usize..pos as usize + 3000], "bytes at {pos}");
                if !seeking {
                    pos += 3000;
                }
            }
        })
    };
    let (a, b) = (run(false), run(true));
    a.await.unwrap();
    b.await.unwrap();
    assert_eq!(remote.status().read_errors, 0, "no read broke off mid-frame");
    phone.shutdown().await;
    pc.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_pc_gets_lyrics_and_saves_tracks() {
    let dirs: Vec<_> = (0..5).map(|_| tempfile::tempdir().unwrap()).collect();
    let music = dirs[3].path();
    let tags = |title: &str, extra: &[&str]| -> Vec<String> {
        let mut v = vec![format!("TITLE={title}"), "ALBUM=Test".into()];
        v.extend(extra.iter().map(|s| s.to_string()));
        v
    };
    // Plain text and timed lyrics both in tags: the timed ones win.
    write_flac_with(&music.join("01.flac"), &tags("Tagged", &["UNSYNCEDLYRICS=Hello\nWorld", "LYRICS=[ti:Tagged]\n[00:01.00]Hello\n[00:02.50]World"]), 1_500_000, 1);
    write_flac(&music.join("02.flac"), "Sidecar", 600_000, 2);
    std::fs::write(music.join("02.lrc"), "[00:03.00]From the side").unwrap();
    write_flac(&music.join("03.flac"), "None", 600_000, 3);

    let phone = open(dirs[0].path(), "Phone", "android").await;
    phone.serve_library(Arc::new(Library::open(dirs[0].path().join("music"), vec![Root { volume: "external_primary".into(), path: music.to_owned() }]).unwrap()));
    let pc = open(dirs[1].path(), "PC", "linux").await;
    pc.use_code(&phone.create_invite().unwrap().ticket).await.unwrap();
    let remote = Remote::open(pc.clone(), dirs[2].path().to_owned()).unwrap();
    wait_for("index arrives", || remote.index().tracks.len() == 3).await;
    let index = remote.index();
    let by = |title: &str| index.tracks.iter().find(|t| t.title == title).unwrap().clone();

    let tagged = remote.lyrics(&by("Tagged")).await.unwrap().unwrap();
    assert!(tagged.starts_with("[ti:Tagged]") && tagged.contains("[00:02.50]World"), "{tagged}");
    assert_eq!(remote.lyrics(&by("Sidecar")).await.unwrap().as_deref(), Some("[00:03.00]From the side"));
    assert_eq!(remote.lyrics(&by("None")).await.unwrap(), None);

    // Saving fetches the whole file and leaves no partial file behind.
    let out = dirs[4].path().join("Tagged.flac");
    let (r, t, o) = (remote.clone(), by("Tagged"), out.clone());
    let last = tokio::task::spawn_blocking(move || {
        let last = std::sync::atomic::AtomicU64::new(0);
        r.save_track(&t, &o, &AtomicBool::new(false), |n| last.store(n, std::sync::atomic::Ordering::Relaxed)).unwrap();
        last.into_inner()
    })
    .await
    .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), std::fs::read(music.join("01.flac")).unwrap());
    assert_eq!(last, by("Tagged").size());

    // A cancelled save fails and leaves nothing.
    let out = dirs[4].path().join("None.flac");
    let (r, t, o) = (remote.clone(), by("None"), out.clone());
    let err = tokio::task::spawn_blocking(move || r.save_track(&t, &o, &AtomicBool::new(true), |_| {})).await.unwrap().unwrap_err();
    assert_eq!(err.to_string(), "Cancelled.");
    assert_eq!(std::fs::read_dir(dirs[4].path()).unwrap().count(), 1, "only the saved track");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_pc_adds_songs_to_the_phone() {
    use musicstream_core::{PutReply, library};
    let dirs: Vec<_> = (0..5).map(|_| tempfile::tempdir().unwrap()).collect();
    let (music, local) = (dirs[3].path(), dirs[4].path());
    write_flac(&music.join("old.flac"), "Old", 300_000, 9);
    let tags = |title: &str| vec![format!("TITLE={title}"), "ARTIST=Band".into(), "ALBUM=Record".into()];
    write_flac_with(&local.join("song.flac"), &tags("Song"), 1_200_000, 1);
    std::fs::create_dir(local.join("other")).unwrap();
    write_flac_with(&local.join("other/song.flac"), &tags("Song again"), 500_000, 2);
    write_flac_with(&local.join("evil.flac"), &tags("Evil"), 200_000, 3);
    write_flac_with(&local.join("bad.flac"), &tags("Bad"), 200_000, 4);
    write_flac_with(&local.join("dropped.flac"), &tags("Dropped"), 900_000, 5);
    std::fs::write(local.join("notes.txt"), "not a song").unwrap();

    let phone = open(dirs[0].path(), "Phone", "android").await;
    let lib = Arc::new(Library::open(dirs[0].path().join("music"), vec![Root { volume: "external_primary".into(), path: music.to_owned() }]).unwrap());
    phone.serve_library(lib.clone());
    let pc = open(dirs[1].path(), "PC", "linux").await;
    pc.use_code(&phone.create_invite().unwrap().ticket).await.unwrap();
    let remote = Remote::open(pc.clone(), dirs[2].path().to_owned()).unwrap();
    wait_for("index arrives", || remote.index().tracks.len() == 1).await;
    let add = |path: std::path::PathBuf| {
        let r = remote.clone();
        async move { tokio::task::spawn_blocking(move || r.add_to_phone(&path, &AtomicBool::new(false), |_| {})).await.unwrap() }
    };
    let inbox = music.join("Music/music-stream/Band/Record");

    // Placed by its tags, byte-exact.
    let PutReply::Saved(id, rev) = add(local.join("song.flac")).await.unwrap() else { panic!("not saved") };
    assert_eq!(std::fs::read(inbox.join("song.flac")).unwrap(), std::fs::read(local.join("song.flac")).unwrap());
    // Again before any index has it: the phone itself knows.
    assert_eq!(add(local.join("song.flac")).await.unwrap(), PutReply::AlreadyThere(id));
    // The same name for another song: " (2)".
    let PutReply::Saved(..) = add(local.join("other/song.flac")).await.unwrap() else { panic!("not saved") };
    assert!(inbox.join("song (2).flac").exists());

    // The PC hears of the new index after the batch, and already has the song cached.
    wait_for("index with the added songs", || remote.index().tracks.len() == 3).await;
    assert_eq!(lib.track(&id).map(|t| t.rev), Some(rev));
    wait_for("added song cached", || remote.cached().contains(&(id, rev))).await;
    // Touched on the phone later (as Android does): a new rev, same bytes, cached again.
    std::fs::File::options().write(true).open(inbox.join("song.flac")).unwrap().set_modified(std::time::SystemTime::UNIX_EPOCH).unwrap();
    phone.rescan().await.unwrap();
    wait_for("new rev in the index", || remote.index().tracks.iter().any(|t| t.id == id && t.rev != rev)).await;
    let touched = remote.index().tracks.iter().find(|t| t.id == id).unwrap().rev;
    wait_for("touched song cached again", || remote.cached().contains(&(id, touched))).await;

    // The connection drops partway (as when both sides redial at once): asked again on the
    // next connection, added once.
    let (r, node) = (remote.clone(), pc.clone());
    let path = local.join("dropped.flac");
    let reply = tokio::task::spawn_blocking(move || {
        let once = AtomicBool::new(false);
        r.add_to_phone(&path, &AtomicBool::new(false), |_| {
            if !once.swap(true, std::sync::atomic::Ordering::AcqRel) {
                node.library_peer().unwrap().1.close(0u32.into(), b"test");
            }
        })
    })
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(reply, PutReply::Saved(..)), "{reply:?}");
    assert_eq!(std::fs::read(inbox.join("dropped.flac")).unwrap(), std::fs::read(local.join("dropped.flac")).unwrap());
    assert!(!inbox.join("dropped (2).flac").exists());

    // A name from the PC never picks the folder.
    let file = std::fs::File::open(local.join("evil.flac")).unwrap();
    let fp = library::fingerprint(&file).unwrap();
    let hash = *blake3::hash(&std::fs::read(local.join("evil.flac")).unwrap()).as_bytes();
    let none = AtomicBool::new(false);
    let reply = pc.put_track("../../../evil.flac", fp.size, fp.sample, hash, tokio::fs::File::from_std(file), &none, |_| {}).await.unwrap();
    assert!(matches!(reply, PutReply::Saved(..)));
    assert!(inbox.join("evil.flac").exists());

    // Damaged on the way (the hash doesn't match): refused, and nothing is left.
    let file = std::fs::File::open(local.join("bad.flac")).unwrap();
    let fp = library::fingerprint(&file).unwrap();
    let err = pc.put_track("bad.flac", fp.size, fp.sample, [0; 32], tokio::fs::File::from_std(file), &none, |_| {}).await.unwrap_err();
    assert!(err.to_string().contains("damaged"), "{err:#}");
    assert!(!inbox.join("bad.flac").exists());

    // Cancelled: nothing is left either.
    let path = local.join("bad.flac");
    let r = remote.clone();
    let err = tokio::task::spawn_blocking(move || r.add_to_phone(&path, &AtomicBool::new(true), |_| {})).await.unwrap().unwrap_err();
    assert_eq!(err.to_string(), "Cancelled.");

    // Refused before anything is sent.
    let err = add(local.join("notes.txt")).await.unwrap_err();
    assert!(err.to_string().contains("doesn't play"), "{err:#}");
    // Free space is measured on Unix only (the phone is Android).
    #[cfg(unix)]
    {
        lib.set_free_floor(u64::MAX / 4);
        assert!(add(local.join("bad.flac")).await.unwrap_err().to_string().contains("nearly full"));
        lib.set_free_floor(0);
    }
    lib.set_accepts_songs(false).unwrap();
    assert!(add(local.join("bad.flac")).await.unwrap_err().to_string().contains("switched off"));
    lib.set_accepts_songs(true).unwrap();

    // No half-received files anywhere, and the library ends up with exactly the five songs.
    let staging = music.join("Music/music-stream/.incoming");
    wait_for("staging empty", || std::fs::read_dir(&staging).map_or(true, |d| d.count() == 0)).await;
    wait_for("the last added song indexed", || lib.index().tracks.len() == 5).await;
}
