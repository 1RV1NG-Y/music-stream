//! The stream protocol (PLAN.md §5): the device that owns the library serves its index,
//! cover art and verified byte ranges of tracks; other devices request them.

use std::{
    io::Write,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use iroh::endpoint::{Connection, RecvStream, SendStream};

use super::{Event, Node};
use crate::{
    library::{Library, LibraryStatus, PutCheck, ScanReport, ServeError, TrackId},
    model,
    proto::{self, BLOCK, StreamReq, StreamResp},
};

const MAX_INDEX: u64 = 256 * 1024 * 1024;
const MAX_ART: u64 = 16 * 1024 * 1024;
const MAX_LYRICS: u64 = 1024 * 1024;
/// How often the library is rescanned without a reason (change notifications come later).
const RESCAN_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// After the last song added from a PC, how long before the new index is announced.
const PUBLISH_AFTER_PUT: Duration = Duration::from_secs(3);
/// How long a song's sender may go quiet before the transfer is dropped.
const PUT_STALL: Duration = Duration::from_secs(60);
/// What a PC tells the user when the phone's build can't receive songs.
const PUT_UNSUPPORTED: &str = "Update music-stream on the phone to add songs.";

/// How an added song ended (PLAN.md §13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutReply {
    /// The library already had it.
    AlreadyThere(TrackId),
    /// Added as this track at this rev (0 when it's not known).
    Saved(TrackId, u64),
}

/// The connection to the phone dropped while a song was being added, so it may or may not
/// have arrived: asking again is safe (the phone answers `AlreadyThere` if it did).
#[derive(Debug, Clone, Copy)]
pub struct ConnectionLost;

impl std::fmt::Display for ConnectionLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The connection to the phone dropped.")
    }
}

/// What an index request got.
pub enum IndexReply {
    Same,
    Snapshot { hash: [u8; 32], bytes: Vec<u8> },
}

/// One event of a `Read` (PLAN.md §5).
#[derive(Debug)]
pub enum ReadEvent {
    Block { offset: u64, bytes: Vec<u8> },
    End,
    Changed { rev: u64, size: u64 },
    Missing,
}

/// The responses to one `Read`, as they arrive.
pub struct ReadStream {
    recv: RecvStream,
    _send: SendStream,
}

impl ReadStream {
    pub async fn next(&mut self) -> Result<ReadEvent> {
        match proto::read_msg::<_, StreamResp>(&mut self.recv).await? {
            Some(StreamResp::Block { offset, len }) => {
                if len as u64 > BLOCK {
                    bail!("block too large");
                }
                let mut bytes = vec![0; len as usize];
                self.recv.read_exact(&mut bytes).await?;
                Ok(ReadEvent::Block { offset, bytes })
            }
            Some(StreamResp::End) | None => Ok(ReadEvent::End),
            Some(StreamResp::Changed { rev, size }) => Ok(ReadEvent::Changed { rev, size }),
            Some(StreamResp::Missing) => Ok(ReadEvent::Missing),
            Some(StreamResp::Refused { reason }) => bail!(reason),
            Some(other) => bail!("unexpected answer {other:?}"),
        }
    }
}

impl Node {
    /// Makes this device serve `library` to its paired devices, and keeps it rescanned.
    pub fn serve_library(&self, library: Arc<Library>) {
        let lib = library.clone();
        if self.0.library.set(library).is_ok() {
            tokio::task::spawn_blocking(move || lib.clean_staging());
            tokio::spawn(self.clone().library_loop());
        }
    }

    /// The library this device serves (the phone's own), if any.
    pub fn served_library(&self) -> Option<Arc<Library>> {
        self.0.library.get().cloned()
    }

    pub fn library_status(&self) -> Option<LibraryStatus> {
        self.0.library.get().map(|l| l.status())
    }

    /// Rescans the served library now (blocking work runs off the async threads).
    pub async fn rescan(&self) -> Result<ScanReport> {
        let library = self.0.library.get().cloned().context("This device doesn't serve a library.")?;
        let _ = self.0.events.send(Event::StatusChanged);
        let lib = library.clone();
        let report = tokio::task::spawn_blocking(move || lib.scan()).await?;
        // Tell the other devices, through the replicated document, that there's a new index.
        let head = crate::library::hex(&library.snapshot().0);
        if model::read_library_head(&self.0.state.lock().unwrap().doc).as_deref() != Some(head.as_str()) {
            if let Err(e) = self.mutate(move |doc| model::write_library_head(doc, &head).map(|_| ())).await {
                tracing::warn!("could not publish the library head: {e:#}");
            }
        }
        let _ = self.0.events.send(Event::StatusChanged);
        let _ = self.0.events.send(Event::LibraryChanged);
        report
    }

    async fn library_loop(self) {
        let mut closing = self.0.closing.subscribe();
        let mut last_scan: Option<tokio::time::Instant> = None;
        loop {
            if last_scan.is_none_or(|t| t.elapsed() >= RESCAN_INTERVAL) {
                last_scan = Some(tokio::time::Instant::now());
                if let Err(e) = self.rescan().await {
                    tracing::warn!("library scan failed: {e:#}");
                }
            }
            if let Some(library) = self.0.library.get() {
                library.close_idle();
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                _ = self.0.rescan_now.notified() => last_scan = None,
                _ = closing.wait_for(|c| *c) => return,
            }
        }
    }

    /// Answers one request stream from a paired device.
    pub(super) async fn serve_stream(&self, mut send: SendStream, mut recv: RecvStream) -> Result<()> {
        let req = proto::read_msg::<_, StreamReq>(&mut recv).await?.context("empty request")?;
        let Some(library) = self.0.library.get().cloned() else {
            proto::write_msg(&mut send, &StreamResp::Refused { reason: "This device doesn't serve a library.".into() }).await?;
            send.finish()?;
            return Ok(());
        };
        match req {
            StreamReq::Index { have } => {
                let (hash, bytes) = library.snapshot();
                if have == Some(hash) {
                    proto::write_msg(&mut send, &StreamResp::Same).await?;
                } else {
                    proto::write_msg(&mut send, &StreamResp::Snapshot { hash, len: bytes.len() as u64 }).await?;
                    send.write_all(&bytes).await?;
                }
            }
            StreamReq::Art { hash } => match tokio::fs::read(library.art_path(&hash)).await {
                Ok(bytes) => {
                    proto::write_msg(&mut send, &StreamResp::Have { len: bytes.len() as u64 }).await?;
                    send.write_all(&bytes).await?;
                }
                Err(_) => proto::write_msg(&mut send, &StreamResp::Missing).await?,
            },
            StreamReq::Read { track, rev, start, end } => self.serve_read(&library, &mut send, track, rev, start, end).await?,
            StreamReq::Put { name, size, sample, hash } => {
                self.serve_put(&library, &mut send, &mut recv, name, size, sample, hash).await?;
            }
            StreamReq::Lyrics { track } => {
                let lib = library.clone();
                match tokio::task::spawn_blocking(move || lib.lyrics(&track)).await? {
                    Some(text) => {
                        proto::write_msg(&mut send, &StreamResp::Have { len: text.len() as u64 }).await?;
                        send.write_all(text.as_bytes()).await?;
                    }
                    None => proto::write_msg(&mut send, &StreamResp::Missing).await?,
                }
            }
        }
        send.finish()?;
        let _ = tokio::time::timeout(Duration::from_secs(5), send.stopped()).await;
        Ok(())
    }

    async fn serve_read(&self, library: &Arc<Library>, send: &mut SendStream, track: [u8; 16], rev: u64, start: u64, end: u64) -> Result<()> {
        let lib = library.clone();
        let opened = tokio::task::spawn_blocking(move || lib.open_for_serving(&track, rev)).await?;
        let served = match opened {
            Ok(served) => Arc::new(served),
            Err(e) => return self.refuse_read(send, e).await,
        };
        let size = served.fp.size;
        if start % BLOCK != 0 || start > end || end > size {
            proto::write_msg(send, &StreamResp::Refused { reason: "range out of bounds".into() }).await?;
            return Ok(());
        }
        let mut offset = start;
        while offset < end {
            let len = (end - offset).min(BLOCK) as usize;
            let s = served.clone();
            let block = tokio::task::spawn_blocking(move || {
                let mut buf = vec![0; len];
                s.read_block(offset, &mut buf).map(|()| buf)
            })
            .await?;
            match block {
                Ok(bytes) => {
                    proto::write_msg(send, &StreamResp::Block { offset, len: len as u32 }).await?;
                    send.write_all(&bytes).await?;
                }
                Err(e) => return self.refuse_read(send, e).await,
            }
            offset += len as u64;
        }
        proto::write_msg(send, &StreamResp::End).await
    }

    /// Receives one song from a PC (PLAN.md §13): checked, written to staging while hashed,
    /// verified, then placed and indexed. A failure leaves nothing behind.
    #[allow(clippy::too_many_arguments)]
    async fn serve_put(&self, library: &Arc<Library>, send: &mut SendStream, recv: &mut RecvStream, name: String, size: u64, sample: [u8; 32], hash: [u8; 32]) -> Result<()> {
        let _one = library.put_lock.lock().await;
        let lib = library.clone();
        let n = name.clone();
        match tokio::task::spawn_blocking(move || lib.check_put(&n, size, &sample)).await? {
            PutCheck::Go => {}
            PutCheck::AlreadyThere(track) => return proto::write_msg(send, &StreamResp::AlreadyThere { track }).await,
            PutCheck::Refused(reason) => return proto::write_msg(send, &StreamResp::Refused { reason }).await,
        }
        let lib = library.clone();
        let n = name.clone();
        let (file, staged) = match tokio::task::spawn_blocking(move || lib.stage(&n)).await? {
            Ok(staged) => staged,
            Err(e) => return proto::write_msg(send, &StreamResp::Failed { reason: format!("{e:#}") }).await,
        };
        proto::write_msg(send, &StreamResp::Ready).await?;
        let result = async {
            let got = receive_into(recv, file, size).await?;
            if got != hash {
                bail!("The song arrived damaged; try again.");
            }
            let lib = library.clone();
            let staged = staged.clone();
            tokio::task::spawn_blocking(move || lib.place(&staged, &name, size, sample)).await?
        }
        .await;
        match result {
            Ok((track, rev)) => {
                tracing::info!("song added from a PC");
                self.publish_soon(library);
                proto::write_msg(send, &StreamResp::Saved { track, rev }).await
            }
            Err(e) => {
                let _ = std::fs::remove_file(&staged);
                tracing::warn!("receiving a song failed: {e:#}");
                // The sender may be gone already; saying why is best effort.
                let _ = proto::write_msg(send, &StreamResp::Failed { reason: format!("{e:#}") }).await;
                Ok(())
            }
        }
    }

    /// Announces the new index once songs stop arriving, so a batch is one refresh on the PCs.
    fn publish_soon(&self, library: &Arc<Library>) {
        let count = library.put_count.fetch_add(1, Ordering::AcqRel) + 1;
        let (node, library) = (self.clone(), library.clone());
        tokio::spawn(async move {
            tokio::time::sleep(PUBLISH_AFTER_PUT).await;
            if library.put_count.load(Ordering::Acquire) == count
                && let Err(e) = node.rescan().await
            {
                tracing::warn!("publishing the index after added songs: {e:#}");
            }
        });
    }

    async fn refuse_read(&self, send: &mut SendStream, e: ServeError) -> Result<()> {
        let resp = match e {
            ServeError::Changed { rev, size } => {
                // The index is out of date: rescan so the requester can catch up.
                self.0.rescan_now.notify_one();
                StreamResp::Changed { rev, size }
            }
            ServeError::Missing => {
                self.0.rescan_now.notify_one();
                StreamResp::Missing
            }
        };
        proto::write_msg(send, &resp).await
    }

    // ---- Requesting ------------------------------------------------------------------------

    /// The connected device that serves the library: the phone, else any connected device.
    pub fn library_peer(&self) -> Option<(String, Connection)> {
        let st = self.0.state.lock().unwrap();
        let devices = model::read_devices(&st.doc);
        let sessions = self.0.sessions.lock().unwrap();
        let mut best: Option<(bool, String, Connection)> = None;
        for (id, s) in sessions.iter() {
            let Some((_, record)) = devices.iter().find(|(d, _)| *d == id.to_string()) else { continue };
            let phone = record.platform == "android";
            if best.as_ref().is_none_or(|(p, _, _)| phone && !p) {
                best = Some((phone, record.name.clone(), s.conn.clone()));
            }
        }
        best.map(|(_, name, conn)| (name, conn))
    }

    async fn request(&self, req: &StreamReq) -> Result<(SendStream, RecvStream)> {
        let (_, conn) = self.library_peer().ok_or_else(|| anyhow!("The phone isn't connected."))?;
        let (mut send, recv) = conn.open_bi().await?;
        proto::write_msg(&mut send, req).await?;
        Ok((send, recv))
    }

    pub async fn fetch_index(&self, have: Option<[u8; 32]>) -> Result<IndexReply> {
        let (_send, mut recv) = self.request(&StreamReq::Index { have }).await?;
        match proto::read_msg::<_, StreamResp>(&mut recv).await?.context("no answer")? {
            StreamResp::Same => Ok(IndexReply::Same),
            StreamResp::Snapshot { hash, len } => {
                if len > MAX_INDEX {
                    bail!("index too large");
                }
                let mut bytes = vec![0; len as usize];
                recv.read_exact(&mut bytes).await?;
                Ok(IndexReply::Snapshot { hash, bytes })
            }
            StreamResp::Refused { reason } => bail!(reason),
            other => bail!("unexpected answer {other:?}"),
        }
    }

    pub async fn fetch_art(&self, hash: [u8; 32]) -> Result<Option<Vec<u8>>> {
        let (_send, mut recv) = self.request(&StreamReq::Art { hash }).await?;
        match proto::read_msg::<_, StreamResp>(&mut recv).await?.context("no answer")? {
            StreamResp::Have { len } if len <= MAX_ART => {
                let mut bytes = vec![0; len as usize];
                recv.read_exact(&mut bytes).await?;
                Ok(Some(bytes))
            }
            StreamResp::Missing => Ok(None),
            StreamResp::Refused { reason } => bail!(reason),
            other => bail!("unexpected answer {other:?}"),
        }
    }

    pub async fn fetch_lyrics(&self, track: [u8; 16]) -> Result<Option<String>> {
        let (_send, mut recv) = self.request(&StreamReq::Lyrics { track }).await?;
        match proto::read_msg::<_, StreamResp>(&mut recv).await?.context("no answer")? {
            StreamResp::Have { len } if len <= MAX_LYRICS => {
                let mut bytes = vec![0; len as usize];
                recv.read_exact(&mut bytes).await?;
                Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
            }
            StreamResp::Missing => Ok(None),
            StreamResp::Refused { reason } => bail!(reason),
            other => bail!("unexpected answer {other:?}"),
        }
    }

    /// Sends a song to the phone's library (PLAN.md §13), reading it from `file`. `sample`
    /// and `hash` are its sample hash and whole-file BLAKE3. Stops on `cancel`, or when the
    /// phone takes nothing for a minute; `progress` gets the bytes sent so far.
    #[allow(clippy::too_many_arguments)]
    pub async fn put_track(&self, name: &str, size: u64, sample: [u8; 32], hash: [u8; 32], file: tokio::fs::File, cancel: &AtomicBool, progress: impl Fn(u64)) -> Result<PutReply> {
        let (_, conn) = self.library_peer().ok_or_else(|| anyhow!("The phone isn't connected."))?;
        let result = self.put_on(&conn, name, size, sample, hash, file, cancel, progress).await;
        // A connection replaced by a newer one (both sides redialling) or cut off.
        result.map_err(|e| if conn.close_reason().is_some() && !cancel.load(Ordering::Acquire) { e.context(ConnectionLost) } else { e })
    }

    #[allow(clippy::too_many_arguments)]
    async fn put_on(&self, conn: &Connection, name: &str, size: u64, sample: [u8; 32], hash: [u8; 32], mut file: tokio::fs::File, cancel: &AtomicBool, progress: impl Fn(u64)) -> Result<PutReply> {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        file.seek(std::io::SeekFrom::Start(0)).await?;
        let (mut send, mut recv) = conn.open_bi().await?;
        proto::write_msg(&mut send, &StreamReq::Put { name: name.to_owned(), size, sample, hash }).await?;
        // An older phone can't decode `Put` and closes the stream.
        match proto::read_msg::<_, StreamResp>(&mut recv).await {
            Ok(Some(StreamResp::Ready)) => {}
            Ok(Some(StreamResp::AlreadyThere { track })) => return Ok(PutReply::AlreadyThere(track)),
            Ok(Some(StreamResp::Refused { reason })) => bail!(reason),
            Ok(Some(StreamResp::Failed { reason })) => bail!(reason),
            Ok(Some(other)) => bail!("unexpected answer {other:?}"),
            Err(e) if conn.close_reason().is_some() => return Err(e),
            Ok(None) | Err(_) => bail!(PUT_UNSUPPORTED),
        }
        let mut buf = vec![0; BLOCK as usize];
        let mut sent = 0;
        while sent < size {
            if cancel.load(Ordering::Acquire) {
                let _ = send.reset(0u32.into());
                bail!("Cancelled.");
            }
            let n = file.read(&mut buf[..(size - sent).min(BLOCK) as usize]).await?;
            if n == 0 {
                bail!("The file got shorter while it was being sent.");
            }
            tokio::time::timeout(PUT_STALL, send.write_all(&buf[..n])).await.map_err(|_| anyhow!("The phone stopped taking the song."))??;
            sent += n as u64;
            progress(sent);
        }
        send.finish()?;
        // The phone verifies, places and scans the file before answering.
        match tokio::time::timeout(Duration::from_secs(120), proto::read_msg::<_, StreamResp>(&mut recv)).await {
            Ok(Ok(Some(StreamResp::Saved { track, rev }))) => Ok(PutReply::Saved(track, rev)),
            Ok(Ok(Some(StreamResp::Failed { reason }))) => bail!(reason),
            Ok(Ok(other)) => bail!("unexpected answer {other:?}"),
            Ok(Err(e)) => Err(e.context("The phone didn't confirm the song.")),
            Err(_) => bail!("The phone didn't confirm the song."),
        }
    }

    /// Starts reading `start..end` of a track at `rev`. Dropping the stream cancels it.
    pub async fn read_range(&self, track: [u8; 16], rev: u64, start: u64, end: u64) -> Result<ReadStream> {
        let (send, recv) = self.request(&StreamReq::Read { track, rev, start, end }).await?;
        Ok(ReadStream { recv, _send: send })
    }
}

/// Reads `size` bytes from a sender into `file`, writing on a blocking thread, and returns
/// their BLAKE3. Fails if the sender stops early or goes quiet for `PUT_STALL`.
async fn receive_into(recv: &mut RecvStream, file: std::fs::File, size: u64) -> Result<[u8; 32]> {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(4);
    let writer = tokio::task::spawn_blocking(move || -> Result<[u8; 32]> {
        let mut file = file;
        let mut hasher = blake3::Hasher::new();
        let mut written = 0;
        while let Some(chunk) = rx.blocking_recv() {
            hasher.update(&chunk);
            file.write_all(&chunk)?;
            written += chunk.len() as u64;
        }
        if written != size {
            bail!("The PC stopped sending the song.");
        }
        file.sync_all()?;
        Ok(*hasher.finalize().as_bytes())
    });
    let mut left = size;
    let read = async {
        while left > 0 {
            let mut chunk = vec![0; left.min(BLOCK) as usize];
            tokio::time::timeout(PUT_STALL, recv.read_exact(&mut chunk)).await.map_err(|_| anyhow!("The PC stopped sending the song."))??;
            left -= chunk.len() as u64;
            if tx.send(chunk).await.is_err() {
                break;
            }
        }
        anyhow::Ok(())
    }
    .await;
    drop(tx);
    let hash = writer.await?;
    read?;
    hash
}
