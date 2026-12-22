use super::{
    SECRETS, TOKEN, URL, Vault,
    adaptive_writer::{Generated, info},
    keyed,
    parity::{Progress, req},
};
use ssync_core::{
    ByteSource, CancelToken, ConflictPolicy, SsyncError, TransferState, UploadResult, UploadStatus,
    WriterOptions,
};
use ssync_format::{
    blob::{CHUNK_V2_OVERHEAD, WRITER_CHUNK_SIZE_8M},
    verify_blob_id,
};
use ssync_net::{
    BatchPutResult, BlobId, LogEntry, LogPage, PutOutcome, RecordId, Remote, RemoteError,
    RemoteResult, ServerStats, VaultHeader,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const SIZE: u64 = 10 << 30;
const CHUNK: u64 = WRITER_CHUNK_SIZE_8M as u64;
const CHUNKS: u64 = SIZE / CHUNK;
const EDIT_START: u64 = 512 * CHUNK;
const EDIT_LEN: u64 = SIZE / 100;
const EDIT_CHUNKS: u64 = EDIT_LEN.div_ceil(CHUNK);
const BLOB_LEN: u64 = CHUNK + CHUNK_V2_OVERHEAD as u64;
const LOG_LIMIT: usize = 128 << 10;

struct Source(bool);

impl ByteSource for Source {
    fn len(&self) -> ssync_core::Result<u64> {
        Ok(SIZE)
    }

    fn read(&self, offset: u64, len: u32) -> ssync_core::Result<Vec<u8>> {
        assert!(u64::from(len) <= CHUNK && offset <= SIZE - u64::from(len));
        let mut bytes = vec![0; len as usize];
        let mut xof = blake3::Hasher::new().finalize_xof();
        xof.set_position(offset);
        xof.fill(&mut bytes);
        let end = offset + u64::from(len);
        if self.0 && offset < EDIT_START + EDIT_LEN && end > EDIT_START {
            let lo = EDIT_START.saturating_sub(offset) as usize;
            let hi = ((EDIT_START + EDIT_LEN).min(end) - offset) as usize;
            for byte in &mut bytes[lo..hi] {
                *byte ^= 0x80;
            }
        }
        Ok(bytes)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Bodies {
    count: u64,
    bytes: u64,
}

impl Bodies {
    fn record(&mut self, bytes: usize) {
        self.count += 1;
        self.bytes += bytes as u64;
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Meter {
    attempted: Bodies,
    stored: Bodies,
    acknowledged: Bodies,
}

#[derive(Default)]
struct Trace {
    blob: Meter,
    log: Meter,
    gets: u64,
    probes: u64,
    missing_calls: Vec<(Vec<BlobId>, Vec<BlobId>)>,
    reject_next_blob: bool,
    lose_next_append_ack: bool,
}

#[derive(Clone)]
struct Peer {
    root: PathBuf,
    trace: Arc<Mutex<Trace>>,
    max_puts: u64,
}

fn disk<T>(result: io::Result<T>) -> RemoteResult<T> {
    result.map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => RemoteError::NotFound,
        _ => RemoteError::Protocol(format!("fixture disk I/O: {e}")),
    })
}

fn write_new(path: &Path, parts: &[&[u8]]) -> RemoteResult<()> {
    let mut file = disk(OpenOptions::new().write(true).create_new(true).open(path))?;
    for part in parts {
        disk(file.write_all(part))?;
    }
    disk(file.sync_all())
}

fn read_bounded(path: &Path, max: usize) -> RemoteResult<Vec<u8>> {
    let mut file = disk(File::open(path))?;
    let len = disk(file.metadata())?.len();
    if len > max as u64 {
        return Err(RemoteError::TooLarge);
    }
    let mut bytes = vec![0; len as usize];
    disk(file.read_exact(&mut bytes))?;
    if disk(file.read(&mut [0]))? != 0 {
        return Err(RemoteError::Protocol(
            "fixture file grew during read".into(),
        ));
    }
    Ok(bytes)
}

impl Peer {
    fn open(root: &Path) -> Self {
        Self {
            root: root.into(),
            trace: Arc::default(),
            max_puts: CHUNKS + EDIT_CHUNKS + 1,
        }
    }

    fn blob_path(&self, id: &BlobId) -> PathBuf {
        self.root.join("blobs").join(hex::encode(id))
    }

    fn head(&self) -> RemoteResult<u64> {
        for seq in [2, 1] {
            if disk(self.root.join(format!("log-{seq}")).try_exists())? {
                return Ok(seq);
            }
        }
        Ok(0)
    }

    fn entry(&self, seq: u64) -> RemoteResult<LogEntry> {
        let bytes = read_bounded(
            &self.root.join(format!("log-{seq}")),
            LOG_LIMIT + size_of::<RecordId>(),
        )?;
        let (id, frame) = bytes
            .split_at_checked(size_of::<RecordId>())
            .ok_or_else(|| RemoteError::Protocol("short fixture log entry".into()))?;
        Ok(LogEntry {
            seq,
            record_id: id.try_into().unwrap(),
            payload: frame.to_vec(),
        })
    }
}

impl Remote for Peer {
    fn stats(&self) -> RemoteResult<ServerStats> {
        let _guard = self.trace.lock().unwrap();
        let mut blobs = Bodies::default();
        for entry in disk(fs::read_dir(self.root.join("blobs")))? {
            blobs.record(disk(disk(entry)?.metadata())?.len() as usize);
        }
        let head = self.head()?;
        let mut log = Bodies::default();
        for seq in 1..=head {
            log.record(self.entry(seq)?.payload.len());
        }
        Ok(ServerStats {
            protocol_revision: Some(3),
            capabilities: vec![],
            ops: None,
            waiting_polls: None,
            protocol: 1,
            server_version: "q1-disk-fixture".into(),
            vault_initialized: self.get_vault()?.is_some(),
            blob_count: blobs.count,
            blob_bytes: blobs.bytes,
            log_head: head,
            log_bytes: log.bytes,
            disk_free_bytes: None,
            disk_total_bytes: None,
            disk_warning: None,
            last_scrub_ms: None,
            scrub_corrupt_count: None,
            quota_bytes: None,
            used_bytes: None,
        })
    }

    fn put_blob(&self, id: &BlobId, bytes: &[u8]) -> RemoteResult<PutOutcome> {
        let mut trace = self.trace.lock().unwrap();
        trace.blob.attempted.record(bytes.len());
        if trace.blob.attempted.count > self.max_puts || bytes.len() as u64 != BLOB_LEN {
            return Err(RemoteError::TooLarge);
        }
        verify_blob_id(bytes, id).map_err(|_| RemoteError::HashMismatch)?;
        let path = self.blob_path(id);
        if std::mem::take(&mut trace.reject_next_blob) {
            assert!(!disk(path.try_exists())?);
            return Err(RemoteError::Network("injected before blob storage".into()));
        }
        let outcome = if disk(path.try_exists())? {
            assert_eq!(read_bounded(&path, BLOB_LEN as usize)?, bytes);
            PutOutcome::AlreadyPresent
        } else {
            write_new(&path, &[bytes])?;
            trace.blob.stored.record(bytes.len());
            PutOutcome::Created
        };
        trace.blob.acknowledged.record(bytes.len());
        Ok(outcome)
    }

    fn get_blob(&self, id: &BlobId) -> RemoteResult<Vec<u8>> {
        self.trace.lock().unwrap().gets += 1;
        let bytes = read_bounded(&self.blob_path(id), BLOB_LEN as usize)?;
        verify_blob_id(&bytes, id).map_err(|_| RemoteError::HashMismatch)?;
        Ok(bytes)
    }

    fn has_blob(&self, id: &BlobId) -> RemoteResult<bool> {
        self.trace.lock().unwrap().probes += 1;
        disk(self.blob_path(id).try_exists())
    }

    fn missing_blobs(&self, ids: &[BlobId]) -> RemoteResult<Vec<BlobId>> {
        assert!(ids.len() as u64 <= CHUNKS);
        let mut missing = Vec::new();
        for id in ids {
            if !disk(self.blob_path(id).try_exists())? {
                missing.push(*id);
            }
        }
        self.trace
            .lock()
            .unwrap()
            .missing_calls
            .push((ids.to_vec(), missing.clone()));
        Ok(missing)
    }

    fn get_vault(&self) -> RemoteResult<Option<VaultHeader>> {
        match read_bounded(&self.root.join("header"), ssync_net::MAX_VAULT_HEADER_BYTES) {
            Ok(bytes) => Ok(Some(VaultHeader {
                etag: blake3::hash(&bytes).to_hex().to_string(),
                bytes,
            })),
            Err(RemoteError::NotFound) => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn create_vault(&self, _: &[u8]) -> RemoteResult<()> {
        panic!("unexpected vault creation")
    }

    fn replace_vault(&self, _: &[u8], _: &str) -> RemoteResult<()> {
        panic!("unexpected vault replacement")
    }

    fn put_blobs_batch(&self, _: &[(BlobId, &[u8])]) -> RemoteResult<BatchPutResult> {
        panic!("unexpected batch PUT")
    }

    fn put_checkpoint(
        &self,
        _: &[u8],
        _: u64,
        _: &str,
        _: &str,
        _: Option<&str>,
    ) -> RemoteResult<String> {
        panic!("unexpected checkpoint PUT")
    }

    fn append_log(&self, id: &RecordId, bytes: &[u8], expect: Option<u64>) -> RemoteResult<u64> {
        let mut trace = self.trace.lock().unwrap();
        trace.log.attempted.record(bytes.len());
        if bytes.is_empty() || bytes.len() > LOG_LIMIT || trace.log.attempted.count > 3 {
            return Err(RemoteError::TooLarge);
        }
        let head = self.head()?;
        for seq in 1..=head {
            let entry = self.entry(seq)?;
            if entry.record_id == *id {
                if entry.payload != bytes {
                    return Err(RemoteError::RecordIdConflict);
                }
                trace.log.acknowledged.record(bytes.len());
                return Ok(seq);
            }
        }
        if expect.is_some_and(|n| n != head) {
            return Err(RemoteError::HeadMismatch { head });
        }
        assert!(head < 2);
        write_new(&self.root.join(format!("log-{}", head + 1)), &[id, bytes])?;
        trace.log.stored.record(bytes.len());
        if std::mem::take(&mut trace.lose_next_append_ack) {
            return Err(RemoteError::Network("injected after log storage".into()));
        }
        trace.log.acknowledged.record(bytes.len());
        Ok(head + 1)
    }

    fn read_log(&self, after: u64, limit: u32, max_bytes: u64) -> RemoteResult<LogPage> {
        let _guard = self.trace.lock().unwrap();
        let head = self.head()?;
        let mut entries = Vec::new();
        let mut total = 0;
        for seq in (after.saturating_add(1)..=head).take(limit as usize) {
            let entry = self.entry(seq)?;
            total += entry.payload.len() as u64;
            if !entries.is_empty() && total > max_bytes {
                break;
            }
            entries.push(entry);
        }
        Ok(LogPage {
            entries,
            head_seq: head,
        })
    }

    fn log_head(&self) -> RemoteResult<u64> {
        let _guard = self.trace.lock().unwrap();
        self.head()
    }

    fn wait_log(&self, _: u64, _: u32) -> RemoteResult<u64> {
        panic!("unexpected log wait")
    }
}

fn open_client(root: &Path, peer: Peer, device: &str) -> Vault {
    let vault = Vault::open_with_remote(
        root.join("data").to_str().unwrap().into(),
        root.join("cache").to_str().unwrap().into(),
        Box::new(peer),
    )
    .unwrap();
    vault
        .configure(URL.into(), TOKEN.into(), device.into())
        .unwrap();
    vault
        .unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    vault
}

fn upload(vault: &Vault, source: &Source) -> UploadResult {
    vault
        .upload_stream(
            req(
                "delta-scale.bin",
                SIZE.try_into().unwrap(),
                ConflictPolicy::Overwrite,
            ),
            source,
            &Progress(|_, _| {}),
            &CancelToken::new(),
        )
        .unwrap()
}

#[test]
#[ignore = "use a dedicated sandbox scratch directory"]
fn core_reopen_resumes_through_missing_list() {
    const ACKED: u64 = 66;
    const COUNT: u64 = ACKED + 2;
    const LOST: [usize; 2] = [0, ACKED as usize - 1];
    let scratch = std::env::var_os("SSYNC_Q1_CORE_DELTA_SCRATCH").unwrap();
    let tmp = tempfile::tempdir_in(&scratch).unwrap();
    let root = tmp.path().join("peer");
    fs::create_dir_all(root.join("blobs")).unwrap();
    write_new(&root.join("header"), &[&SECRETS.0.to_json().unwrap()]).unwrap();
    let mut peer = Peer::open(&root);
    peer.max_puts = COUNT + LOST.len() as u64;
    let client = tmp.path().join("writer");
    let writer = open_client(&client, peer.clone(), "writer");
    writer
        .set_writer_options(WriterOptions {
            compression: false,
            delta: false,
        })
        .unwrap();
    let source = Generated {
        size: COUNT * CHUNK,
        edit_chunks: 0,
        chunk: CHUNK,
    };
    let job = writer
        .transfer_enqueue(req(
            "resume.bin",
            source.size as usize,
            ConflictPolicy::Skip,
        ))
        .unwrap();
    // ponytail: cancel after a committed window; use an owned child only for a crash-durability test.
    let stop = CancelToken::new();
    assert!(matches!(
        writer.transfer_run(
            job,
            &source,
            &Progress(|done, _| {
                if done == ACKED * CHUNK {
                    stop.cancel();
                }
            }),
            &stop,
        ),
        Err(SsyncError::Cancelled)
    ));
    let before = writer.transfer_list(0, 1).unwrap().pop().unwrap();
    assert_eq!(before.id, job);
    assert_eq!(before.state, TransferState::Queued);
    assert_eq!(before.bytes_done, ACKED * CHUNK);
    assert_eq!(peer.stats().unwrap().log_head, 0);
    writer.lock().unwrap();
    drop(writer);

    let db_path = client.join("data/store.db");
    let journal: Vec<BlobId> = keyed(&db_path, &SECRETS.1)
        .prepare("SELECT blob FROM transfer_chunks WHERE job=?1 ORDER BY idx")
        .unwrap()
        .query_map([job], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(journal.len() as u64, ACKED);
    assert!(journal.iter().all(|id| peer.blob_path(id).is_file()));
    let acked = Bodies {
        count: ACKED,
        bytes: ACKED * BLOB_LEN,
    };
    let initial = peer.trace.lock().unwrap().blob;
    assert_eq!(initial.attempted, acked);
    assert_eq!(initial.stored, acked);
    assert_eq!(initial.acknowledged, acked);
    for i in LOST {
        fs::remove_file(peer.blob_path(&journal[i])).unwrap();
    }

    let writer = Vault::open_with_remote(
        client.join("data").to_str().unwrap().into(),
        client.join("cache").to_str().unwrap().into(),
        Box::new(peer.clone()),
    )
    .unwrap();
    writer
        .unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    assert_eq!(
        writer.transfer_list(0, 1).unwrap(),
        std::slice::from_ref(&before)
    );
    let done = writer
        .transfer_run(job, &source, &Progress(|_, _| {}), &CancelToken::new())
        .unwrap();
    assert_eq!(done.state, TransferState::Done);
    assert_eq!(done.node_id, before.node_id);
    assert_eq!(done.bytes_done, source.size);
    let manifest = info(&writer, &done.node_id);
    assert_eq!(
        (manifest.size, manifest.chunk_size, manifest.format_version),
        (source.size, CHUNK as u32, 2)
    );
    let mut reused = 0usize;
    for (i, id) in journal.iter().enumerate() {
        if !LOST.contains(&i) {
            assert_eq!(manifest.chunk_id(i as u64).as_ref().unwrap(), id);
            reused += 1;
        }
    }
    let stats = peer.stats().unwrap();
    assert_eq!((stats.blob_count, stats.log_head), (COUNT, 1));
    let journal_len = journal.len();
    let (missing_count, resume_puts) = {
        let trace = peer.trace.lock().unwrap();
        assert_eq!(trace.missing_calls.len(), 1);
        assert_eq!(
            trace.missing_calls[0].1.as_slice(),
            [journal[0], journal[65]]
        );
        assert_eq!(trace.missing_calls[0].0, journal);
        assert_eq!(trace.probes, 0);
        let new = COUNT - ACKED + LOST.len() as u64;
        let sent = Bodies {
            count: new,
            bytes: new * BLOB_LEN,
        };
        let attempted = delta(trace.blob.attempted, initial.attempted);
        let stored = delta(trace.blob.stored, initial.stored);
        let acknowledged = delta(trace.blob.acknowledged, initial.acknowledged);
        assert_eq!(attempted, sent);
        assert_eq!(stored, sent);
        assert_eq!(acknowledged, sent);
        (trace.missing_calls[0].1.len(), acknowledged.count)
    };
    writer.lock().unwrap();
    drop(writer);
    assert_eq!(
        keyed(&db_path, &SECRETS.1)
            .query_row(
                "SELECT (SELECT count(*) FROM transfer_chunks WHERE job=?1),
                        (SELECT count(*) FROM transfer_attempts WHERE job=?1), length(key)
                 FROM transfer_jobs WHERE id=?1",
                [job],
                |r| Ok((
                    r.get::<_, u64>(0)?,
                    r.get::<_, u64>(1)?,
                    r.get::<_, u64>(2)?
                )),
            )
            .unwrap(),
        (0, 0, 0)
    );

    let reader = open_client(&tmp.path().join("reader"), peer.clone(), "reader");
    reader.sync_now().unwrap();
    let file = reader.open_file(done.node_id).unwrap();
    for i in 0..COUNT {
        assert!(
            file.read_next(CHUNK as u32).unwrap() == source.read(i * CHUNK, CHUNK as u32).unwrap(),
            "chunk {i}"
        );
    }
    assert!(file.read_next(1).unwrap().is_empty());
    assert_eq!(peer.trace.lock().unwrap().gets, COUNT);
    drop(file);
    reader.lock().unwrap();
    drop(reader);
    let path = tmp.path().to_owned();
    tmp.close().unwrap();
    assert!(!path.exists() && Path::new(&scratch).is_dir());
    println!(
        "journal={journal_len} missing={missing_count} reused={reused} resume_puts={resume_puts} fresh_chunks={} fresh_bytes={} cleanup=ok",
        stats.blob_count, done.bytes_done
    );
}

fn delta(after: Bodies, before: Bodies) -> Bodies {
    Bodies {
        count: after.count - before.count,
        bytes: after.bytes - before.bytes,
    }
}

#[test]
#[ignore = "10 GiB; use the macOS Q1 sandbox/watchdog runner"]
fn core_10gib_contiguous_overwrite() {
    let scratch = std::env::var_os("SSYNC_Q1_CORE_DELTA_SCRATCH")
        .expect("use the Q1 sandbox/watchdog runner");
    let tmp = tempfile::tempdir_in(scratch).unwrap();
    let root = tmp.path().join("peer");
    fs::create_dir_all(root.join("blobs")).unwrap();
    write_new(&root.join("header"), &[&SECRETS.0.to_json().unwrap()]).unwrap();
    let peer = Peer::open(&root);
    let writer = open_client(tmp.path().join("writer").as_path(), peer.clone(), "writer");
    writer
        .set_writer_options(WriterOptions {
            compression: false,
            delta: true,
        })
        .unwrap();
    writer.set_cdc_chunking(false).unwrap();
    let baseline = upload(&writer, &Source(false));
    assert_eq!(baseline.status, UploadStatus::Uploaded);
    let id = baseline.node.id;
    let original = info(&writer, &id);
    assert_eq!(
        (original.size, original.chunk_size, original.format_version),
        (SIZE, CHUNK as u32, 2)
    );
    let before = peer.stats().unwrap();
    let (blob_before, log_before) = {
        let mut trace = peer.trace.lock().unwrap();
        let initial_blob = Bodies {
            count: CHUNKS,
            bytes: CHUNKS * BLOB_LEN,
        };
        assert_eq!(trace.blob.attempted, initial_blob);
        assert_eq!(trace.blob.stored, initial_blob);
        assert_eq!(trace.blob.acknowledged, initial_blob);
        assert_eq!(
            (before.blob_count, before.blob_bytes, before.log_head),
            (CHUNKS, initial_blob.bytes, 1)
        );
        let initial_log = Bodies {
            count: 1,
            bytes: before.log_bytes,
        };
        assert_eq!(trace.log.attempted, initial_log);
        assert_eq!(trace.log.stored, initial_log);
        assert_eq!(trace.log.acknowledged, initial_log);
        trace.reject_next_blob = true;
        trace.lose_next_append_ack = true;
        (trace.blob, trace.log)
    };
    println!(
        "baseline_blob_count={} baseline_blob_bytes={} baseline_log_bytes={}",
        before.blob_count, before.blob_bytes, before.log_bytes
    );

    let source = Source(true);
    let edited = upload(&writer, &source);
    assert_eq!(edited.status, UploadStatus::Overwritten);
    assert_eq!(edited.node.id, id);
    let updated = info(&writer, &id);
    assert_eq!(
        (updated.size, updated.chunk_size, updated.format_version),
        (SIZE, CHUNK as u32, 2)
    );
    assert_ne!(original.content_hash, updated.content_hash);
    for i in 0..CHUNKS {
        assert_eq!(
            original.chunk_id(i).unwrap() != updated.chunk_id(i).unwrap(),
            (EDIT_START / CHUNK..EDIT_START / CHUNK + EDIT_CHUNKS).contains(&i),
            "chunk {i}"
        );
    }
    let after = peer.stats().unwrap();
    let trace = peer.trace.lock().unwrap();
    assert!(!trace.reject_next_blob && !trace.lose_next_append_ack);
    let blob = delta(trace.blob.stored, blob_before.stored);
    let log = delta(trace.log.stored, log_before.stored);
    let blob_attempts = delta(trace.blob.attempted, blob_before.attempted);
    let log_attempts = delta(trace.log.attempted, log_before.attempted);
    assert_eq!(
        blob,
        Bodies {
            count: EDIT_CHUNKS,
            bytes: EDIT_CHUNKS * BLOB_LEN
        }
    );
    assert_eq!(
        blob,
        Bodies {
            count: after.blob_count - before.blob_count,
            bytes: after.blob_bytes - before.blob_bytes
        }
    );
    assert_eq!(
        blob,
        delta(trace.blob.acknowledged, blob_before.acknowledged)
    );
    assert_eq!(
        blob_attempts,
        Bodies {
            count: blob.count + 1,
            bytes: blob.bytes + BLOB_LEN
        }
    );
    assert_eq!(
        log,
        Bodies {
            count: after.log_head - before.log_head,
            bytes: after.log_bytes - before.log_bytes
        }
    );
    assert_eq!(log.count, 1);
    assert!(log.bytes > 0);
    assert_eq!(log, delta(trace.log.acknowledged, log_before.acknowledged));
    assert_eq!(
        log_attempts,
        Bodies {
            count: 2,
            bytes: 2 * log.bytes
        }
    );
    assert!((blob_attempts.bytes + log_attempts.bytes) * 100 < SIZE * 2);
    drop(trace);
    println!(
        "accepted_blob={blob:?} accepted_log={log:?} attempted_blob={blob_attempts:?} attempted_log={log_attempts:?}"
    );
    writer.lock().unwrap();
    drop(writer);
    drop(peer);

    let peer = Peer::open(&root);
    let reader = open_client(tmp.path().join("reader").as_path(), peer.clone(), "reader");
    reader.sync_now().unwrap();
    assert_eq!(info(&reader, &id), updated);
    let file = reader.open_file(id).unwrap();
    let mut compared = 0;
    while compared < SIZE {
        let restored = file.read_next(CHUNK as u32).unwrap();
        assert!(
            restored == source.read(compared, CHUNK as u32).unwrap(),
            "mismatch at {compared}"
        );
        compared += restored.len() as u64;
    }
    assert_eq!(compared, SIZE);
    assert!(file.read_next(1).unwrap().is_empty());
    assert_eq!(peer.trace.lock().unwrap().gets, CHUNKS);

    println!(
        "source_bytes={SIZE} changed_bytes={EDIT_LEN} edit_offset={EDIT_START} compared_bytes={compared} reused_chunks={}/{CHUNKS}",
        CHUNKS - EDIT_CHUNKS
    );
    println!(
        "accepted_payload_percent={:.6} attempted_payload_percent={:.6} (not wire)",
        (blob.bytes + log.bytes) as f64 * 100.0 / SIZE as f64,
        (blob_attempts.bytes + log_attempts.bytes) as f64 * 100.0 / SIZE as f64
    );
}
