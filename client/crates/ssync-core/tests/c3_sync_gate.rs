//! Independent synthetic disposable C3 fast-sync baseline benchmark and crash-resume gate
//! per `docs/PHASE3_PLAN.md` (`P3-C3` at `7c0131c`).
//!
//! Scope:
//! - Deterministic, disposable 100k-record synthetic benchmark/baseline over both `MemoryRemote`
//!   and loopback HTTP (`TestServer` + `HttpRemote`), covering full sync and checkpoint join.
//! - Crash-safe resume gates covering mid-sync transport drops, abrupt uncheckpointed WAL
//!   snapshots without graceful `Vault` drop, and interrupted checkpoint-join tail replay.
//! - Test/benchmark harness only: establishes the pre-C3 baseline and acceptance gate without
//!   modifying production code or asserting a 5x speedup on the baseline commit.

use ssync_core::{PublishOutcome, ROOT_ID, SsyncError, SyncResult, Vault};
use ssync_format::{
    self as fmt, FileKey, LogRecord, MasterKey, Op, PutNode, RecoveryKey, VaultHeader,
    record::FileInfo,
};
use ssync_net::{
    BlobId, CheckpointTuple, GcCandidatesPage, GcPlanStarted, GcStatus, HttpRemote, LogPage,
    MemoryRemote, PutOutcome, RecordId, Remote, RemoteError, RemoteResult, ServerStats,
    StorageFeatures, VaultHeader as WireVaultHeader,
};
use ssync_testserver::{TEST_TOKEN, TestServer};
use std::{
    fs,
    path::Path,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc,
    },
    time::Instant,
};
use tempfile::TempDir;

const CS: usize = fmt::blob::MIN_CHUNK_SIZE as usize;
const URL: &str = "http://c3-bench.invalid";
const TOKEN: &str = "0123456789abcdef0123456789abcdef";

static SECRETS: LazyLock<(VaultHeader, MasterKey, RecoveryKey)> =
    LazyLock::new(|| VaultHeader::create("c3-synthetic-passphrase").unwrap());

fn id(n: u64) -> fmt::Id {
    u128::from(n).to_be_bytes()
}

fn id_hex(n: u64) -> String {
    hex::encode(id(n))
}

fn dir_op(n: u64, parent: u64, name: &str, mtime_ms: i64) -> Op {
    Op::put(PutNode {
        id: id(n).to_vec(),
        parent_id: id(parent).to_vec(),
        kind: fmt::NodeKind::Dir as i32,
        name: name.into(),
        mtime_ms,
        ..Default::default()
    })
}

fn file_op(n: u64, parent: u64, name: &str, mtime_ms: i64, file: FileInfo) -> Op {
    Op::put(PutNode {
        id: id(n).to_vec(),
        parent_id: id(parent).to_vec(),
        kind: fmt::NodeKind::File as i32,
        name: name.into(),
        mtime_ms,
        file: Some(file),
        ..Default::default()
    })
}

fn remove_op(n: u64, base_seq: u64) -> Op {
    Op::remove(id(n), base_seq)
}

fn deterministic_record_id(seq: u64) -> fmt::Id {
    let hash = blake3::hash(format!("c3-synthetic-rid-{seq}").as_bytes());
    let mut out = [0u8; 16];
    out.copy_from_slice(&hash.as_bytes()[..16]);
    out
}

fn seal_synthetic_file(remote: &MemoryRemote, plain: &[u8]) -> FileInfo {
    let key = FileKey::generate().unwrap();
    let mut ids = Vec::new();
    for (i, chunk) in plain.chunks(CS).enumerate() {
        let blob = fmt::seal_chunk(&key, i as u64, plain.len() as u64, CS as u32, chunk).unwrap();
        let bid = fmt::blob_id(&blob);
        remote.put_blob(&bid, &blob).unwrap();
        ids.extend_from_slice(&bid);
    }
    FileInfo {
        size: plain.len() as u64,
        content_hash: fmt::content_hash(plain).to_vec(),
        file_key: key.as_bytes().to_vec(),
        chunk_size: CS as u32,
        chunk_ids: ids,
        thumb: None,
        media: None,
        // Baseline records stay v1: no format_version, key slots or slot map.
        format_version: 0,
        key_slots: Vec::new(),
        chunk_key_slots: Vec::new(),
        chunk_lengths: Vec::new(),
    }
}

fn append_record(remote: &MemoryRemote, seq: u64, ops: Vec<Op>) {
    let rec = LogRecord {
        device_id: id(99).to_vec(),
        device_counter: seq,
        ops,
        ..Default::default()
    };
    let rid = deterministic_record_id(seq);
    let bytes = fmt::seal_record(&SECRETS.1.log_key(), SECRETS.0.vault_id(), &rid, &rec).unwrap();
    let assigned = remote.append_log(&rid, &bytes, Some(seq - 1)).unwrap();
    assert_eq!(assigned, seq);
}

struct DatasetSummary {
    sample_files: Vec<(u64, Vec<u8>)>,
    sample_search_term: String,
    expected_search_node_id: String,
}

/// Populate `record_count` real authenticated encrypted log records (1 op/record, `head_seq == record_count`).
///
/// The mix includes top-level folders, real encrypted files with blobs, child directories,
/// periodic renames/mtime updates, and periodic removals so the reducer exercises non-trivial
/// state transitions while keeping the 100k-record `CheckpointState` within `MAX_CHECKPOINT_BYTES`.
fn populate_synthetic_log(remote: &MemoryRemote, record_count: u64) -> DatasetSummary {
    assert!(record_count >= 100, "need at least 100 records");
    let folders = 100u64;
    for folder in 1..=folders {
        append_record(
            remote,
            folder,
            vec![dir_op(
                folder,
                0,
                &format!("folder-{folder:03}"),
                folder as i64 * 1000,
            )],
        );
    }

    let mut sample_files = Vec::new();
    let mut created_dirs = Vec::new();
    let mut removed_idx = 0usize;
    let mut renamed_idx = 0usize;
    let mut last_search_target = (1u64, "folder-001".to_string());

    for seq in (folders + 1)..=record_count {
        let parent = (seq % folders) + 1;
        let mtime = seq as i64 * 1000;
        if seq % 20 == 0 {
            let plain = format!("c3-synthetic-file-{seq:06}").into_bytes();
            let info = seal_synthetic_file(remote, &plain);
            let name = format!("doc-{seq:06}.bin");
            append_record(remote, seq, vec![file_op(seq, parent, &name, mtime, info)]);
            if sample_files.is_empty()
                || seq == (record_count / 2 / 20) * 20
                || seq + 20 > record_count
            {
                sample_files.push((seq, plain));
            }
            last_search_target = (seq, name);
        } else if seq % 10 == 0 && renamed_idx < created_dirs.len() {
            let (target_id, target_parent) = created_dirs[renamed_idx];
            renamed_idx += 1;
            let name = format!("renamed-{target_id:06}");
            append_record(
                remote,
                seq,
                vec![dir_op(target_id, target_parent, &name, mtime)],
            );
        } else if seq % 25 == 0 && removed_idx + 10 < created_dirs.len() {
            let (target_id, _) = created_dirs[removed_idx];
            removed_idx += 1;
            // Avoid removing a dir that was already renamed as a check target.
            if renamed_idx <= removed_idx {
                renamed_idx = removed_idx;
            }
            append_record(remote, seq, vec![remove_op(target_id, target_id)]);
        } else {
            let name = format!("dir-{seq:06}");
            append_record(remote, seq, vec![dir_op(seq, parent, &name, mtime)]);
            created_dirs.push((seq, parent));
        }
    }

    assert_eq!(remote.log_head().unwrap(), record_count);
    DatasetSummary {
        sample_files,
        sample_search_term: last_search_target.1,
        expected_search_node_id: id_hex(last_search_target.0),
    }
}

fn populate_files(remote: &MemoryRemote) -> DatasetSummary {
    let mut sample_files = Vec::new();
    for seq in 1..=100_000 {
        let name = format!("doc-{seq:06}.bin");
        let bytes = format!("c3-file-{seq:06}").into_bytes();
        let info = seal_synthetic_file(remote, &bytes);
        append_record(remote, seq, vec![file_op(seq, 0, &name, seq as i64, info)]);
        if matches!(seq, 1 | 50_000 | 100_000) {
            sample_files.push((seq, bytes));
        }
    }
    DatasetSummary {
        sample_files,
        sample_search_term: "doc-100000.bin".into(),
        expected_search_node_id: id_hex(100_000),
    }
}

/// Append `tail_count` post-checkpoint records including real files and directories.
fn append_tail_records(
    remote: &MemoryRemote,
    base_seq: u64,
    tail_count: u64,
) -> Vec<(u64, Vec<u8>)> {
    let mut tail_files = Vec::new();
    for offset in 1..=tail_count {
        let seq = base_seq + offset;
        let parent = (seq % 100) + 1;
        let mtime = seq as i64 * 1000;
        if offset % 16 == 0 || offset == tail_count {
            let plain = format!("c3-tail-file-{seq:06}").into_bytes();
            let info = seal_synthetic_file(remote, &plain);
            let name = format!("tail-{seq:06}.bin");
            append_record(remote, seq, vec![file_op(seq, parent, &name, mtime, info)]);
            if offset == 16 || offset == tail_count {
                tail_files.push((seq, plain));
            }
        } else {
            let name = format!("tail-dir-{seq:06}");
            append_record(remote, seq, vec![dir_op(seq, parent, &name, mtime)]);
        }
    }
    assert_eq!(remote.log_head().unwrap(), base_seq + tail_count);
    tail_files
}

fn checkpoint_features() -> StorageFeatures {
    StorageFeatures {
        checkpoint: true,
        max_checkpoint_bytes: Some(ssync_net::MAX_CHECKPOINT_BYTES as u64),
        gc: None,
    }
}

/// Shared metrics and deterministic fault/pause controls for [`MetricsRemote`].
struct RemoteMetrics {
    read_log_calls: AtomicU64,
    read_log_entries: AtomicU64,
    read_log_payload_bytes: AtomicU64,
    min_read_log_limit: AtomicU32,
    max_read_log_limit: AtomicU32,
    get_checkpoint_calls: AtomicU64,
    put_checkpoint_calls: AtomicU64,
    /// If non-zero, fail the `read_log` call once `read_log_entries` has reached or exceeded this
    /// threshold (i.e., after at least this many entries were already delivered to the caller).
    fail_once_at_entries: AtomicU64,
    /// If non-zero, fail the Nth `read_log` call (1-based) once.
    fail_once_at_call: AtomicU64,
    /// Optional pause hook triggered BEFORE serving a `read_log` once `read_log_entries >= threshold`.
    pause_gate: Mutex<Option<(u64, mpsc::Sender<mpsc::Sender<()>>)>>,
    paused_once: AtomicBool,
}

impl Default for RemoteMetrics {
    fn default() -> Self {
        Self {
            read_log_calls: AtomicU64::new(0),
            read_log_entries: AtomicU64::new(0),
            read_log_payload_bytes: AtomicU64::new(0),
            min_read_log_limit: AtomicU32::new(u32::MAX),
            max_read_log_limit: AtomicU32::new(0),
            get_checkpoint_calls: AtomicU64::new(0),
            put_checkpoint_calls: AtomicU64::new(0),
            fail_once_at_entries: AtomicU64::new(0),
            fail_once_at_call: AtomicU64::new(0),
            pause_gate: Mutex::new(None),
            paused_once: AtomicBool::new(false),
        }
    }
}

impl RemoteMetrics {
    fn snapshot(&self) -> MetricsSnapshot {
        let min_limit = self.min_read_log_limit.load(Ordering::Acquire);
        MetricsSnapshot {
            read_log_calls: self.read_log_calls.load(Ordering::Acquire),
            read_log_entries: self.read_log_entries.load(Ordering::Acquire),
            read_log_payload_bytes: self.read_log_payload_bytes.load(Ordering::Acquire),
            min_read_log_limit: if min_limit == u32::MAX { 0 } else { min_limit },
            max_read_log_limit: self.max_read_log_limit.load(Ordering::Acquire),
            get_checkpoint_calls: self.get_checkpoint_calls.load(Ordering::Acquire),
            put_checkpoint_calls: self.put_checkpoint_calls.load(Ordering::Acquire),
        }
    }

    fn arm_fail_once_at_entries(&self, delivered_entries: u64) {
        self.fail_once_at_entries
            .store(delivered_entries, Ordering::Release);
    }

    fn arm_fail_once_at_call(&self, call_num: u64) {
        self.fail_once_at_call.store(call_num, Ordering::Release);
    }

    fn arm_pause_at_entries(&self, delivered_entries: u64) -> mpsc::Receiver<mpsc::Sender<()>> {
        let (tx, rx) = mpsc::channel();
        self.paused_once.store(false, Ordering::Release);
        *self.pause_gate.lock().unwrap() = Some((delivered_entries, tx));
        rx
    }
}

#[derive(Debug, Clone, Copy)]
struct MetricsSnapshot {
    read_log_calls: u64,
    read_log_entries: u64,
    read_log_payload_bytes: u64,
    min_read_log_limit: u32,
    max_read_log_limit: u32,
    get_checkpoint_calls: u64,
    put_checkpoint_calls: u64,
}

struct MetricsRemote<R> {
    inner: R,
    metrics: Arc<RemoteMetrics>,
}

impl<R> MetricsRemote<R> {
    fn new(inner: R, metrics: Arc<RemoteMetrics>) -> Self {
        Self { inner, metrics }
    }
}

impl<R: Remote> Remote for MetricsRemote<R> {
    fn stats(&self) -> RemoteResult<ServerStats> {
        self.inner.stats()
    }
    fn put_blob(&self, id: &BlobId, bytes: &[u8]) -> RemoteResult<PutOutcome> {
        self.inner.put_blob(id, bytes)
    }
    fn get_blob(&self, id: &BlobId) -> RemoteResult<Vec<u8>> {
        self.inner.get_blob(id)
    }
    fn has_blob(&self, id: &BlobId) -> RemoteResult<bool> {
        self.inner.has_blob(id)
    }
    fn missing_blobs(&self, ids: &[BlobId]) -> RemoteResult<Vec<BlobId>> {
        self.inner.missing_blobs(ids)
    }
    fn get_vault(&self) -> RemoteResult<Option<WireVaultHeader>> {
        self.inner.get_vault()
    }
    fn create_vault(&self, bytes: &[u8]) -> RemoteResult<()> {
        self.inner.create_vault(bytes)
    }
    fn replace_vault(&self, bytes: &[u8], if_match_etag: &str) -> RemoteResult<()> {
        self.inner.replace_vault(bytes, if_match_etag)
    }
    fn append_log(
        &self,
        record_id: &RecordId,
        payload: &[u8],
        expect_head: Option<u64>,
    ) -> RemoteResult<u64> {
        self.inner.append_log(record_id, payload, expect_head)
    }
    fn read_log(&self, after: u64, limit: u32, max_bytes: u64) -> RemoteResult<LogPage> {
        static DELAY: LazyLock<u64> = LazyLock::new(|| {
            std::env::var("C3_PAGE_DELAY_MS")
                .ok()
                .and_then(|x| x.parse().ok())
                .unwrap_or(0)
        });
        if *DELAY != 0 {
            std::thread::sleep(std::time::Duration::from_millis(*DELAY));
        }
        let call_num = self.metrics.read_log_calls.fetch_add(1, Ordering::AcqRel) + 1;
        self.metrics
            .min_read_log_limit
            .fetch_min(limit, Ordering::AcqRel);
        self.metrics
            .max_read_log_limit
            .fetch_max(limit, Ordering::AcqRel);

        let delivered = self.metrics.read_log_entries.load(Ordering::Acquire);

        // Optional pause hook for abrupt WAL crash-snapshot tests.
        let pause_tx = {
            let guard = self.metrics.pause_gate.lock().unwrap();
            guard
                .as_ref()
                .filter(|(threshold, _)| {
                    delivered >= *threshold
                        && !self.metrics.paused_once.swap(true, Ordering::AcqRel)
                })
                .map(|(_, tx)| tx.clone())
        };
        if let Some(tx) = pause_tx {
            let (go_tx, go_rx) = mpsc::channel();
            tx.send(go_tx).unwrap();
            let _ = go_rx.recv();
        }

        // Deterministic fault injection by call number.
        let fail_call = self.metrics.fail_once_at_call.load(Ordering::Acquire);
        if fail_call != 0
            && call_num >= fail_call
            && self
                .metrics
                .fail_once_at_call
                .compare_exchange(fail_call, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            return Err(RemoteError::Network(format!(
                "injected mid-sync transport drop at read_log call {call_num} (after={after})"
            )));
        }

        // Deterministic fault injection by delivered entry count (page-size agnostic).
        let fail_entries = self.metrics.fail_once_at_entries.load(Ordering::Acquire);
        if fail_entries != 0
            && delivered >= fail_entries
            && self
                .metrics
                .fail_once_at_entries
                .compare_exchange(fail_entries, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            return Err(RemoteError::Network(format!(
                "injected mid-sync transport drop after {delivered} entries (after={after})"
            )));
        }

        let page = self.inner.read_log(after, limit, max_bytes)?;
        let bytes: u64 = page.entries.iter().map(|e| e.payload.len() as u64).sum();
        self.metrics
            .read_log_entries
            .fetch_add(page.entries.len() as u64, Ordering::AcqRel);
        self.metrics
            .read_log_payload_bytes
            .fetch_add(bytes, Ordering::AcqRel);
        Ok(page)
    }
    fn log_head(&self) -> RemoteResult<u64> {
        self.inner.log_head()
    }
    fn wait_log(&self, after: u64, timeout_s: u32) -> RemoteResult<u64> {
        self.inner.wait_log(after, timeout_s)
    }
    fn storage_features(&self) -> RemoteResult<StorageFeatures> {
        self.inner.storage_features()
    }
    fn get_checkpoint(&self) -> RemoteResult<Option<CheckpointTuple>> {
        self.metrics
            .get_checkpoint_calls
            .fetch_add(1, Ordering::AcqRel);
        self.inner.get_checkpoint()
    }
    fn put_checkpoint(
        &self,
        bytes: &[u8],
        seq: u64,
        vault_etag: &str,
        prefix_hex: &str,
        replace: Option<&str>,
    ) -> RemoteResult<String> {
        self.metrics
            .put_checkpoint_calls
            .fetch_add(1, Ordering::AcqRel);
        self.inner
            .put_checkpoint(bytes, seq, vault_etag, prefix_hex, replace)
    }
    fn gc_create_plan(
        &self,
        request_id: &str,
        head: u64,
        vault_etag: &str,
        coverage: &str,
    ) -> RemoteResult<GcPlanStarted> {
        self.inner
            .gc_create_plan(request_id, head, vault_etag, coverage)
    }
    fn gc_put_marks(&self, plan: &str, page: u64, ids: &[BlobId]) -> RemoteResult<()> {
        self.inner.gc_put_marks(plan, page, ids)
    }
    fn gc_seal_plan(
        &self,
        plan: &str,
        pages: u64,
        ids: u64,
        digest_hex: &str,
    ) -> RemoteResult<GcStatus> {
        self.inner.gc_seal_plan(plan, pages, ids, digest_hex)
    }
    fn gc_plan_status(&self, plan: &str) -> RemoteResult<GcStatus> {
        self.inner.gc_plan_status(plan)
    }
    fn gc_candidates(
        &self,
        plan: &str,
        after: Option<&str>,
        limit: u32,
    ) -> RemoteResult<GcCandidatesPage> {
        self.inner.gc_candidates(plan, after, limit)
    }
}

fn open_configured_vault(
    root: &Path,
    name: &str,
    url: &str,
    token: &str,
    remote: impl Remote + 'static,
) -> Vault {
    let data = root.join(format!("{name}-data"));
    let cache = root.join(format!("{name}-cache"));
    let v = Vault::open_with_remote(
        data.to_str().unwrap().into(),
        cache.to_str().unwrap().into(),
        Box::new(remote),
    )
    .unwrap();
    v.configure(url.into(), token.into(), name.into()).unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    v
}

fn reopen_vault_with_session(
    root: &Path,
    name: &str,
    session_key: &[u8],
    remote: impl Remote + 'static,
) -> Vault {
    let data = root.join(format!("{name}-data"));
    let cache = root.join(format!("{name}-cache"));
    let v = Vault::open_with_remote(
        data.to_str().unwrap().into(),
        cache.to_str().unwrap().into(),
        Box::new(remote),
    )
    .unwrap();
    v.unlock_with_session_key(session_key.to_vec()).unwrap();
    v
}

fn open_keyed_db(data_dir: &Path) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(data_dir.join("store.db")).unwrap();
    db.execute_batch(&format!(
        "PRAGMA key = \"x'{}'\"; PRAGMA cipher_page_size=16384; PRAGMA temp_store=MEMORY;",
        hex::encode(SECRETS.1.local_key().as_bytes())
    ))
    .unwrap();
    db
}

fn cursor_of(data_dir: &Path) -> u64 {
    let db = open_keyed_db(data_dir);
    db.query_row("SELECT cursor FROM config", [], |r| r.get(0))
        .unwrap()
}

/// Compute a deterministic BLAKE3 digest over the full logical SQLCipher catalog tables
/// (`config.cursor`, `nodes`, `chunks`, `seen`, `counters`) so equivalence checks stay
/// constant-memory even at 100,000 records.
fn catalog_digest(data_dir: &Path) -> (u64, u64, u64, u64, [u8; 32]) {
    let db = open_keyed_db(data_dir);
    let mut h = blake3::Hasher::new();

    let cursor: u64 = db
        .query_row("SELECT cursor FROM config", [], |r| r.get(0))
        .unwrap();
    h.update(b"cursor:");
    h.update(&cursor.to_be_bytes());

    let mut node_count = 0u64;
    {
        let mut stmt = db
            .prepare(
                "SELECT id,parent,name,display,folded,kind,mtime,seq,created,removed,visible,
                        src,op,size,mime,width,height,duration,taken,thumb
                 FROM nodes ORDER BY id",
            )
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        h.update(b"|nodes:");
        while let Some(r) = rows.next().unwrap() {
            node_count += 1;
            let id_b: Vec<u8> = r.get(0).unwrap();
            let parent_b: Vec<u8> = r.get(1).unwrap();
            let name: String = r.get(2).unwrap();
            let display: String = r.get(3).unwrap();
            let folded: String = r.get(4).unwrap();
            let kind: i32 = r.get(5).unwrap();
            let mtime: i64 = r.get(6).unwrap();
            let seq: u64 = r.get(7).unwrap();
            let created: u64 = r.get(8).unwrap();
            let removed: bool = r.get(9).unwrap();
            let visible: bool = r.get(10).unwrap();
            let src: Option<u64> = r.get(11).unwrap();
            let op: Option<u32> = r.get(12).unwrap();
            let size: u64 = r.get(13).unwrap();
            let mime: String = r.get(14).unwrap();
            let width: u32 = r.get(15).unwrap();
            let height: u32 = r.get(16).unwrap();
            let duration: i64 = r.get(17).unwrap();
            let taken: i64 = r.get(18).unwrap();
            let thumb: Option<Vec<u8>> = r.get(19).unwrap();

            h.update(&id_b);
            h.update(&parent_b);
            h.update(&(name.len() as u32).to_be_bytes());
            h.update(name.as_bytes());
            h.update(&(display.len() as u32).to_be_bytes());
            h.update(display.as_bytes());
            h.update(&(folded.len() as u32).to_be_bytes());
            h.update(folded.as_bytes());
            h.update(&kind.to_be_bytes());
            h.update(&mtime.to_be_bytes());
            h.update(&seq.to_be_bytes());
            h.update(&created.to_be_bytes());
            h.update(&[removed as u8, visible as u8]);
            h.update(&src.unwrap_or(u64::MAX).to_be_bytes());
            h.update(&op.unwrap_or(u32::MAX).to_be_bytes());
            h.update(&size.to_be_bytes());
            h.update(mime.as_bytes());
            h.update(&width.to_be_bytes());
            h.update(&height.to_be_bytes());
            h.update(&duration.to_be_bytes());
            h.update(&taken.to_be_bytes());
            if let Some(t) = thumb {
                h.update(&[1]);
                h.update(&t);
            } else {
                h.update(&[0]);
            }
        }
    }

    let mut chunk_count = 0u64;
    {
        let mut stmt = db
            .prepare("SELECT node,idx,blob,plain_len FROM chunks ORDER BY node, idx")
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        h.update(b"|chunks:");
        while let Some(r) = rows.next().unwrap() {
            chunk_count += 1;
            let node: Vec<u8> = r.get(0).unwrap();
            let idx: u32 = r.get(1).unwrap();
            let blob: Vec<u8> = r.get(2).unwrap();
            let plain_len: u64 = r.get(3).unwrap();
            h.update(&node);
            h.update(&idx.to_be_bytes());
            h.update(&blob);
            h.update(&plain_len.to_be_bytes());
        }
    }

    let mut seen_count = 0u64;
    {
        let mut stmt = db
            .prepare("SELECT seq,rid,payload FROM seen ORDER BY seq")
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        h.update(b"|seen:");
        while let Some(r) = rows.next().unwrap() {
            seen_count += 1;
            let seq: u64 = r.get(0).unwrap();
            let rid: Vec<u8> = r.get(1).unwrap();
            let payload: Option<Vec<u8>> = r.get(2).unwrap();
            h.update(&seq.to_be_bytes());
            h.update(&rid);
            if let Some(p) = payload {
                h.update(&[1]);
                h.update(&(p.len() as u32).to_be_bytes());
                h.update(&p);
            } else {
                h.update(&[0]);
            }
        }
    }

    {
        let mut stmt = db
            .prepare("SELECT device,highest FROM counters ORDER BY device")
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        h.update(b"|counters:");
        while let Some(r) = rows.next().unwrap() {
            let device: Vec<u8> = r.get(0).unwrap();
            let highest: Vec<u8> = r.get(1).unwrap();
            h.update(&device);
            h.update(&highest);
        }
    }

    (
        cursor,
        node_count,
        chunk_count,
        seen_count,
        *h.finalize().as_bytes(),
    )
}

fn verify_vault_samples(v: &Vault, summary: &DatasetSummary, extra_files: &[(u64, Vec<u8>)]) {
    for (node_id, expected) in summary.sample_files.iter().chain(extra_files.iter()) {
        let got = v
            .read_file(id_hex(*node_id), 0, (expected.len() + 64) as u32)
            .unwrap();
        assert_eq!(got, *expected, "file content mismatch for node {node_id}");
    }
    let hits = v.search(summary.sample_search_term.clone(), 0, 10).unwrap();
    assert!(
        hits.iter().any(|n| n.id == summary.expected_search_node_id),
        "expected search hit {} for term {}",
        summary.expected_search_node_id,
        summary.sample_search_term
    );
}

fn has_bootstrap_scratch(data_dir: &Path) -> bool {
    fs::read_dir(data_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".ssync-bootstrap-")
        })
}

fn store_db_bytes(data_dir: &Path) -> u64 {
    let mut total = 0u64;
    for name in ["store.db", "store.db-wal"] {
        if let Ok(m) = fs::metadata(data_dir.join(name)) {
            total += m.len();
        }
    }
    total
}

// ============================================================================
// Fast, Non-Ignored C3 Crash-Resume Gates
// ============================================================================

/// Multi-crash mid-sync resume gate: injects two separate transport drops across
/// a multi-page log (> 4,096 records so it spans multiple pages both at the 256-record
/// baseline and after C3 raises pages to 4,096), dropping and reopening `Vault` from
/// disk between failures. Verifies monotonic cursor persistence, zero rejected records,
/// and exact catalog equivalence with an uninterrupted full sync.
#[test]
fn c3_crash_resume_mid_sync_transport_drop_and_reopen() {
    let tmp = TempDir::new().unwrap();
    let remote = MemoryRemote::new();
    remote.create_vault(&SECRETS.0.to_json().unwrap()).unwrap();
    let summary = populate_synthetic_log(&remote, 9_000);

    // Uninterrupted reference vault.
    let ref_v = open_configured_vault(tmp.path(), "ref", URL, TOKEN, remote.clone());
    let ref_sync = ref_v.sync_now().unwrap();
    assert_eq!(ref_sync.head_seq, 9_000);
    assert_eq!(ref_sync.applied_records, 9_000);
    assert_eq!(ref_sync.rejected_records, 0);
    let ref_stats = ref_v.folder_stats(ROOT_ID.into()).unwrap();
    verify_vault_samples(&ref_v, &summary, &[]);
    drop(ref_v);

    // Crash-resume vault: crash #1 after >= 1,000 entries delivered, crash #2 after >= 4,200 entries.
    let metrics = Arc::new(RemoteMetrics::default());
    metrics.arm_fail_once_at_entries(1_000);

    let v = open_configured_vault(
        tmp.path(),
        "resume",
        URL,
        TOKEN,
        MetricsRemote::new(remote.clone(), metrics.clone()),
    );
    let session = v.export_session_key().unwrap();
    let err1 = v.sync_now().unwrap_err();
    assert!(
        matches!(err1, SsyncError::Network(_)),
        "expected network error on crash #1, got {err1:?}"
    );
    drop(v);

    let cursor_after_crash1 = cursor_of(&tmp.path().join("resume-data"));
    assert!(
        (1_000..9_000).contains(&cursor_after_crash1),
        "expected committed prefix after crash #1, got cursor={cursor_after_crash1}"
    );

    // Reopen from disk, arm crash #2 after >= 4,200 total entries delivered.
    metrics.arm_fail_once_at_entries(4_200);
    let v = reopen_vault_with_session(
        tmp.path(),
        "resume",
        &session,
        MetricsRemote::new(remote.clone(), metrics.clone()),
    );
    let err2 = v.sync_now().unwrap_err();
    assert!(
        matches!(err2, SsyncError::Network(_)),
        "expected network error on crash #2, got {err2:?}"
    );
    drop(v);

    let cursor_after_crash2 = cursor_of(&tmp.path().join("resume-data"));
    assert!(
        cursor_after_crash2 > cursor_after_crash1 && cursor_after_crash2 < 9_000,
        "expected monotonic cursor progress after crash #2: {cursor_after_crash1} -> {cursor_after_crash2}"
    );

    // Final reopen and resume to completion.
    let v = reopen_vault_with_session(
        tmp.path(),
        "resume",
        &session,
        MetricsRemote::new(remote.clone(), metrics.clone()),
    );
    let final_sync = v.sync_now().unwrap();
    assert_eq!(final_sync.head_seq, 9_000);
    assert_eq!(final_sync.applied_records, 9_000);
    assert_eq!(final_sync.rejected_records, 0);
    assert!(final_sync.changed);

    // Follow-up sync must be an idempotent no-op.
    assert_eq!(
        v.sync_now().unwrap(),
        SyncResult {
            head_seq: 9_000,
            applied_records: 0,
            rejected_records: 0,
            changed: false,
        }
    );
    assert_eq!(v.folder_stats(ROOT_ID.into()).unwrap(), ref_stats);
    verify_vault_samples(&v, &summary, &[]);
    drop(v);

    assert_eq!(
        catalog_digest(&tmp.path().join("resume-data")),
        catalog_digest(&tmp.path().join("ref-data")),
        "resumed catalog diverged from uninterrupted full sync"
    );
}

/// Abrupt crash-snapshot gate: pauses a live `sync_now()` mid-flight after at least
/// 1,000 records have been committed into WAL, copies `header`, `store.db`, and
/// `store.db-wal` WITHOUT dropping or closing the original `Vault`, then opens a
/// fresh `Vault` on that crash-snapshot directory and resumes to `head_seq`.
#[test]
fn c3_crash_resume_abrupt_wal_snapshot_without_drop() {
    let tmp = TempDir::new().unwrap();
    let remote = MemoryRemote::new();
    remote.create_vault(&SECRETS.0.to_json().unwrap()).unwrap();
    let summary = populate_synthetic_log(&remote, 9_000);

    // Uninterrupted reference vault.
    let ref_v = open_configured_vault(tmp.path(), "ref", URL, TOKEN, remote.clone());
    ref_v.sync_now().unwrap();
    let ref_stats = ref_v.folder_stats(ROOT_ID.into()).unwrap();
    drop(ref_v);

    let metrics = Arc::new(RemoteMetrics::default());
    let paused_rx = metrics.arm_pause_at_entries(5_000);

    let live_v = open_configured_vault(
        tmp.path(),
        "live",
        URL,
        TOKEN,
        MetricsRemote::new(remote.clone(), metrics.clone()),
    );
    let session = live_v.export_session_key().unwrap();

    let live_data = tmp.path().join("live-data");
    let crashed_data = tmp.path().join("crashed-data");
    fs::create_dir_all(&crashed_data).unwrap();

    std::thread::scope(|s| {
        let sync_thread = s.spawn(|| live_v.sync_now().unwrap());
        let resume_live = paused_rx.recv().unwrap();

        // Snapshot disk state while `live_v` is still open and mid-sync (no graceful Drop/close).
        for name in ["header", "store.db", "store.db-wal", "store.db-shm"] {
            let src = live_data.join(name);
            if src.exists() {
                fs::copy(&src, crashed_data.join(name)).unwrap();
            }
        }
        // Let the live thread finish cleanly so the scope exits without hanging.
        resume_live.send(()).unwrap();
        sync_thread.join().unwrap();
    });
    drop(live_v);

    // Verify the crash snapshot captured an intermediate committed prefix.
    let snap_cursor = cursor_of(&crashed_data);
    assert!(
        (1_000..9_000).contains(&snap_cursor),
        "expected intermediate WAL-committed cursor in crash snapshot, got {snap_cursor}"
    );

    // Open a brand new Vault on the crash snapshot directory and resume.
    let crashed_v = reopen_vault_with_session(tmp.path(), "crashed", &session, remote.clone());
    let resumed = crashed_v.sync_now().unwrap();
    assert_eq!(resumed.head_seq, 9_000);
    assert_eq!(resumed.applied_records, 9_000);
    assert_eq!(resumed.rejected_records, 0);
    assert_eq!(crashed_v.folder_stats(ROOT_ID.into()).unwrap(), ref_stats);
    verify_vault_samples(&crashed_v, &summary, &[]);
    drop(crashed_v);

    assert_eq!(
        catalog_digest(&crashed_data),
        catalog_digest(&tmp.path().join("ref-data")),
        "abrupt WAL crash-snapshot resume diverged from uninterrupted full sync"
    );
}

/// Checkpoint-join interrupted mid-tail-replay gate over real loopback HTTP (`TestServer` + `HttpRemote`):
/// verifies atomic rollback of the private scratch bootstrap DB on transport failure, zero leaked
/// `.ssync-bootstrap-*` files, and clean checkpoint-join + tail-replay completion on retry.
#[test]
fn c3_crash_resume_checkpoint_join_interrupted_tail_and_http() {
    let tmp = TempDir::new().unwrap();
    let remote = MemoryRemote::new();
    remote.create_vault(&SECRETS.0.to_json().unwrap()).unwrap();
    remote.set_storage_features(Some(checkpoint_features()));

    let summary = populate_synthetic_log(&remote, 1_500);
    let server = TestServer::with_store(TEST_TOKEN, remote.clone()).unwrap();

    // Publisher syncs and publishes checkpoint at seq = 1,500 over real HTTP.
    let pub_v = open_configured_vault(
        tmp.path(),
        "publisher",
        server.url(),
        TEST_TOKEN,
        HttpRemote::new(server.url(), TEST_TOKEN).unwrap(),
    );
    pub_v.sync_now().unwrap();
    let published = pub_v.publish_checkpoint().unwrap();
    assert!(
        matches!(published, PublishOutcome::Published { seq: 1_500, .. }),
        "expected checkpoint publication at 1500, got {published:?}"
    );
    drop(pub_v);

    // Append 600 tail records (spans >2 pages at limit=256) after the checkpoint.
    let tail_files = append_tail_records(&remote, 1_500, 600);
    let final_head = 2_100u64;

    // Reference full-replay vault (no checkpoint trust) over HTTP.
    let ref_v = open_configured_vault(
        tmp.path(),
        "ref",
        server.url(),
        TEST_TOKEN,
        HttpRemote::new(server.url(), TEST_TOKEN).unwrap(),
    );
    let ref_sync = ref_v.sync_now().unwrap();
    assert_eq!(ref_sync.head_seq, final_head);
    assert_eq!(ref_sync.applied_records, final_head);
    drop(ref_v);

    // Joining vault: fail on the 2nd `read_log` call (mid-tail-replay during bootstrap!).
    let metrics = Arc::new(RemoteMetrics::default());
    metrics.arm_fail_once_at_call(2);
    let join_v = open_configured_vault(
        tmp.path(),
        "join",
        server.url(),
        TEST_TOKEN,
        MetricsRemote::new(
            HttpRemote::new(server.url(), TEST_TOKEN).unwrap(),
            metrics.clone(),
        ),
    );
    let session = join_v.export_session_key().unwrap();
    join_v.set_checkpoint_trust(true);
    let err = join_v.sync_now().unwrap_err();
    assert!(
        matches!(err, SsyncError::Network(_)),
        "expected network error mid-tail-replay, got {err:?}"
    );
    drop(join_v);

    let join_data = tmp.path().join("join-data");
    assert_eq!(
        cursor_of(&join_data),
        0,
        "interrupted checkpoint bootstrap must leave live store at cursor 0"
    );
    assert!(
        !has_bootstrap_scratch(&join_data),
        "interrupted checkpoint bootstrap must not leave .ssync-bootstrap-* files behind"
    );

    // Reopen joining vault, re-enable session-scoped trust, and complete checkpoint join.
    let retry_metrics = Arc::new(RemoteMetrics::default());
    let join_v = reopen_vault_with_session(
        tmp.path(),
        "join",
        &session,
        MetricsRemote::new(
            HttpRemote::new(server.url(), TEST_TOKEN).unwrap(),
            retry_metrics.clone(),
        ),
    );
    join_v.set_checkpoint_trust(true);
    let joined = join_v.sync_now().unwrap();
    assert_eq!(joined.head_seq, final_head);
    assert_eq!(
        joined.applied_records, 600,
        "checkpoint join should replay only the 600 tail records"
    );
    assert_eq!(joined.rejected_records, 0);
    let snap = retry_metrics.snapshot();
    assert!(
        snap.get_checkpoint_calls >= 1,
        "expected checkpoint GET on retry"
    );
    assert!(
        snap.read_log_entries >= 600,
        "expected tail replay entries fetched on checkpoint join, got {}",
        snap.read_log_entries
    );
    verify_vault_samples(&join_v, &summary, &tail_files);
    drop(join_v);

    assert_eq!(
        catalog_digest(&join_data),
        catalog_digest(&tmp.path().join("ref-data")),
        "checkpoint-joined catalog diverged from full replay"
    );
}

// ============================================================================
// Release-Mode 100k-Record C3 Baseline Benchmarks & 100k Crash-Resume Gate
// ============================================================================

fn run_100k_baseline(transport: &str, use_http: bool) {
    assert!(
        !std::hint::black_box(cfg!(debug_assertions)),
        "run with cargo test --release"
    );

    let tmp = TempDir::new().unwrap();
    let remote = MemoryRemote::new();
    remote.create_vault(&SECRETS.0.to_json().unwrap()).unwrap();
    remote.set_storage_features(Some(checkpoint_features()));

    let gen_start = Instant::now();
    let workload = std::env::var("C3_WORKLOAD").unwrap_or_else(|_| "mixed".into());
    let summary = match workload.as_str() {
        "files" => populate_files(&remote),
        "mixed" => populate_synthetic_log(&remote, 100_000),
        _ => panic!("unknown C3 workload"),
    };
    let gen_ms = gen_start.elapsed().as_millis();

    let server = use_http.then(|| TestServer::with_store(TEST_TOKEN, remote.clone()).unwrap());
    let (url, token): (&str, &str) = match &server {
        Some(s) => (s.url(), TEST_TOKEN),
        None => (URL, TOKEN),
    };

    let make_remote = |m: Arc<RemoteMetrics>| -> Box<dyn Remote> {
        match &server {
            Some(s) => Box::new(MetricsRemote::new(
                HttpRemote::new(s.url(), TEST_TOKEN).unwrap(),
                m,
            )),
            None => Box::new(MetricsRemote::new(remote.clone(), m)),
        }
    };

    // 1. Full 100k-record sync baseline.
    let sync_metrics = Arc::new(RemoteMetrics::default());
    let full_v = Vault::open_with_remote(
        tmp.path().join("full-data").to_str().unwrap().into(),
        tmp.path().join("full-cache").to_str().unwrap().into(),
        make_remote(sync_metrics.clone()),
    )
    .unwrap();
    full_v
        .configure(url.into(), token.into(), "c3-full".into())
        .unwrap();
    full_v
        .unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();

    let sync_start = Instant::now();
    let full_res = full_v.sync_now().unwrap();
    let full_sync_elapsed = sync_start.elapsed();
    assert_eq!(full_res.head_seq, 100_000);
    assert_eq!(full_res.applied_records, 100_000);
    assert_eq!(full_res.rejected_records, 0);
    let sync_snap = sync_metrics.snapshot();

    if std::env::var_os("C3_SYNC_ONLY").is_some() {
        println!(
            "C3_SYNC_JSON={}",
            serde_json::json!({
                "workload": workload,
                "transport": transport,
                "page_delay_ms": std::env::var("C3_PAGE_DELAY_MS").unwrap_or_else(|_| "0".into()),
                "full_sync_ms": sync_start.elapsed().as_secs_f64() * 1000.0,
                "read_log_calls": sync_snap.read_log_calls,
                "read_log_payload_bytes": sync_snap.read_log_payload_bytes,
                "page_limit": sync_snap.max_read_log_limit,
            })
        );
        return;
    }

    // 2. Publish checkpoint at seq = 100,000.
    let pub_start = Instant::now();
    let pub_outcome = full_v.publish_checkpoint().unwrap();
    let pub_elapsed = pub_start.elapsed();
    assert!(
        matches!(pub_outcome, PublishOutcome::Published { seq: 100_000, .. }),
        "expected 100k checkpoint publication to succeed, got {pub_outcome:?}"
    );
    let checkpoint_bytes = remote.get_checkpoint().unwrap().unwrap().bytes.len();

    // 3. Append 128 tail records and bring full_v up to 100,128 for equivalence comparison.
    let tail_records = if workload == "files" { 0 } else { 128 };
    let tail_files = append_tail_records(&remote, 100_000, tail_records);
    let tail_sync = full_v.sync_now().unwrap();
    assert_eq!(tail_sync.head_seq, 100_000 + tail_records);
    assert_eq!(tail_sync.applied_records, tail_records);
    let full_stats = full_v.folder_stats(ROOT_ID.into()).unwrap();
    verify_vault_samples(&full_v, &summary, &tail_files);
    drop(full_v);

    // 4. Fresh device checkpoint join (100k snapshot + 128 tail records).
    let join_metrics = Arc::new(RemoteMetrics::default());
    let join_v = Vault::open_with_remote(
        tmp.path().join("join-data").to_str().unwrap().into(),
        tmp.path().join("join-cache").to_str().unwrap().into(),
        make_remote(join_metrics.clone()),
    )
    .unwrap();
    join_v
        .configure(url.into(), token.into(), "c3-join".into())
        .unwrap();
    join_v
        .unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    join_v.set_checkpoint_trust(true);

    let join_start = Instant::now();
    let join_res = join_v.sync_now().unwrap();
    let join_elapsed = join_start.elapsed();
    assert_eq!(join_res.head_seq, 100_000 + tail_records);
    assert_eq!(join_res.applied_records, tail_records);
    assert_eq!(join_res.rejected_records, 0);
    assert_eq!(join_v.folder_stats(ROOT_ID.into()).unwrap(), full_stats);
    verify_vault_samples(&join_v, &summary, &tail_files);
    let join_snap = join_metrics.snapshot();
    assert!(join_snap.get_checkpoint_calls >= 1);
    assert!(join_snap.read_log_entries >= tail_records);
    drop(join_v);

    // 5. Verify exact SQLCipher catalog equivalence at 100,128 records.
    let full_digest = catalog_digest(&tmp.path().join("full-data"));
    let join_digest = catalog_digest(&tmp.path().join("join-data"));
    assert_eq!(
        join_digest, full_digest,
        "100k checkpoint-joined catalog diverged from full replay"
    );

    let full_sync_ms = full_sync_elapsed.as_secs_f64() * 1000.0;
    let records_per_sec = 100_000.0 / full_sync_elapsed.as_secs_f64();
    let pub_ms = pub_elapsed.as_secs_f64() * 1000.0;
    let join_ms = join_elapsed.as_secs_f64() * 1000.0;
    let store_bytes = store_db_bytes(&tmp.path().join("full-data"));

    let report = serde_json::json!({
        "suite": "c3_baseline_100k",
        "workload": workload,
        "transport": transport,
        "record_count": 100_000,
        "tail_records": tail_records,
        "fixture_gen_ms": gen_ms,
        "full_sync_ms": (full_sync_ms * 100.0).round() / 100.0,
        "records_per_sec": (records_per_sec * 10.0).round() / 10.0,
        "read_log_calls": sync_snap.read_log_calls,
        "read_log_payload_bytes": sync_snap.read_log_payload_bytes,
        "min_page_limit": sync_snap.min_read_log_limit,
        "max_page_limit": sync_snap.max_read_log_limit,
        "checkpoint_publish_ms": (pub_ms * 100.0).round() / 100.0,
        "checkpoint_put_calls": sync_metrics.snapshot().put_checkpoint_calls,
        "checkpoint_bytes": checkpoint_bytes,
        "checkpoint_join_ms": (join_ms * 100.0).round() / 100.0,
        "checkpoint_join_read_log_calls": join_snap.read_log_calls,
        "checkpoint_join_read_log_entries": join_snap.read_log_entries,
        "live_files": full_stats.file_count,
        "live_dirs": full_stats.dir_count,
        "store_db_bytes": store_bytes,
        "catalog_nodes": full_digest.1,
        "catalog_chunks": full_digest.2,
        "catalog_seen": full_digest.3,
    });
    println!("C3_BASELINE_JSON={report}");
}

#[test]
#[ignore = "release-mode 100,000-record C3 fast-sync & checkpoint-join baseline (MemoryRemote)"]
fn c3_baseline_100k_memory_sync_and_checkpoint_join() {
    run_100k_baseline("memory", false);
}

#[test]
#[ignore = "release-mode 100,000-record C3 fast-sync & checkpoint-join baseline (loopback HTTP)"]
fn c3_baseline_100k_http_sync_and_checkpoint_join() {
    run_100k_baseline("http_loopback", true);
}

#[test]
#[ignore = "release-mode 100,000-record C3 crash-resume gate (MemoryRemote)"]
fn c3_gate_100k_crash_resume() {
    assert!(
        !std::hint::black_box(cfg!(debug_assertions)),
        "run with cargo test --release"
    );

    let tmp = TempDir::new().unwrap();
    let remote = MemoryRemote::new();
    remote.create_vault(&SECRETS.0.to_json().unwrap()).unwrap();
    let summary = populate_synthetic_log(&remote, 100_000);

    // Reference full sync.
    let ref_v = open_configured_vault(tmp.path(), "ref", URL, TOKEN, remote.clone());
    let ref_res = ref_v.sync_now().unwrap();
    assert_eq!(ref_res.head_seq, 100_000);
    assert_eq!(ref_res.applied_records, 100_000);
    assert_eq!(ref_res.rejected_records, 0);
    drop(ref_v);

    // Crash at ~50k entries delivered, reopen from disk, and resume to 100k.
    let metrics = Arc::new(RemoteMetrics::default());
    metrics.arm_fail_once_at_entries(50_000);
    let v = open_configured_vault(
        tmp.path(),
        "crash100k",
        URL,
        TOKEN,
        MetricsRemote::new(remote.clone(), metrics.clone()),
    );
    let session = v.export_session_key().unwrap();

    let phase1_start = Instant::now();
    let err = v.sync_now().unwrap_err();
    let phase1_ms = phase1_start.elapsed().as_secs_f64() * 1000.0;
    assert!(
        matches!(err, SsyncError::Network(_)),
        "expected injected transport drop at 50k, got {err:?}"
    );
    drop(v);

    let mid_cursor = cursor_of(&tmp.path().join("crash100k-data"));
    assert!(
        (50_000..100_000).contains(&mid_cursor),
        "expected committed mid-sync cursor in [50000, 100000), got {mid_cursor}"
    );

    let v = reopen_vault_with_session(
        tmp.path(),
        "crash100k",
        &session,
        MetricsRemote::new(remote.clone(), metrics.clone()),
    );
    let phase2_start = Instant::now();
    let resumed = v.sync_now().unwrap();
    let phase2_ms = phase2_start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(resumed.head_seq, 100_000);
    assert_eq!(resumed.applied_records, 100_000);
    assert_eq!(resumed.rejected_records, 0);
    verify_vault_samples(&v, &summary, &[]);
    drop(v);

    let ref_digest = catalog_digest(&tmp.path().join("ref-data"));
    let crash_digest = catalog_digest(&tmp.path().join("crash100k-data"));
    assert_eq!(
        crash_digest, ref_digest,
        "100k crash-resumed catalog diverged from uninterrupted full sync"
    );

    let report = serde_json::json!({
        "suite": "c3_gate_100k_crash_resume",
        "record_count": 100_000,
        "mid_cursor": mid_cursor,
        "phase1_before_crash_ms": (phase1_ms * 100.0).round() / 100.0,
        "phase2_after_resume_ms": (phase2_ms * 100.0).round() / 100.0,
        "total_read_log_calls": metrics.snapshot().read_log_calls,
    });
    println!("C3_CRASH_RESUME_JSON={report}");
}
