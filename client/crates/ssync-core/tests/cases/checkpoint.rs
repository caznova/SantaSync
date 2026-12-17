//! Checkpoint publication, bootstrap equivalence and fallback; GC plan
//! declaration. A checkpoint is a hint: every failure path below must leave
//! a catalog identical to a full replay, and no code path may ever sweep.
use super::*;
use ssync_core::{GcInspection, PublishOutcome, SsyncError};
use ssync_net::{
    BlobId, CallKind, CheckpointTuple, GcCandidatesPage, GcMode, GcPlanStarted, GcStatus, LogPage,
    PutOutcome, RecordId, RemoteError, StorageFeatures, VaultHeader as WireVaultHeader,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[path = "checkpoint_snapshot.rs"]
mod snapshot;

/// A remote wrapper that serves a corrupted tail page to the bootstrap client.
struct BrokenTail {
    inner: MemoryRemote,
    /// The `after` value whose page is served with a broken frame order.
    break_at: AtomicU64,
}
impl BrokenTail {
    fn new(inner: MemoryRemote, break_at: u64) -> Self {
        Self {
            inner,
            break_at: AtomicU64::new(break_at),
        }
    }
}
impl Clone for BrokenTail {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            break_at: AtomicU64::new(self.break_at.load(Ordering::Acquire)),
        }
    }
}
impl Remote for BrokenTail {
    fn stats(&self) -> ssync_net::RemoteResult<ssync_net::ServerStats> {
        self.inner.stats()
    }
    fn put_blob(&self, id: &BlobId, bytes: &[u8]) -> ssync_net::RemoteResult<PutOutcome> {
        self.inner.put_blob(id, bytes)
    }
    fn get_blob(&self, id: &BlobId) -> ssync_net::RemoteResult<Vec<u8>> {
        self.inner.get_blob(id)
    }
    fn has_blob(&self, id: &BlobId) -> ssync_net::RemoteResult<bool> {
        self.inner.has_blob(id)
    }
    fn missing_blobs(&self, ids: &[BlobId]) -> ssync_net::RemoteResult<Vec<BlobId>> {
        self.inner.missing_blobs(ids)
    }
    fn get_vault(&self) -> ssync_net::RemoteResult<Option<WireVaultHeader>> {
        self.inner.get_vault()
    }
    fn create_vault(&self, bytes: &[u8]) -> ssync_net::RemoteResult<()> {
        self.inner.create_vault(bytes)
    }
    fn replace_vault(&self, bytes: &[u8], if_match_etag: &str) -> ssync_net::RemoteResult<()> {
        self.inner.replace_vault(bytes, if_match_etag)
    }
    fn append_log(
        &self,
        record_id: &RecordId,
        payload: &[u8],
        expect_head: Option<u64>,
    ) -> ssync_net::RemoteResult<u64> {
        self.inner.append_log(record_id, payload, expect_head)
    }
    fn read_log(&self, after: u64, limit: u32, max_bytes: u64) -> ssync_net::RemoteResult<LogPage> {
        let limit = if after == 0 { limit } else { limit.min(1) };
        let page = self.inner.read_log(after, limit, max_bytes)?;
        if self.break_at.load(Ordering::Acquire) == after && !page.entries.is_empty() {
            // A page that violates the gapless frame contract: the replay
            // must refuse it as a protocol error, not skip frames.
            let mut entries = page.entries;
            entries[0].seq = entries[0].seq.wrapping_add(1);
            return Ok(LogPage {
                entries,
                head_seq: page.head_seq,
            });
        }
        Ok(page)
    }
    fn log_head(&self) -> ssync_net::RemoteResult<u64> {
        self.inner.log_head()
    }
    fn wait_log(&self, after: u64, timeout_s: u32) -> ssync_net::RemoteResult<u64> {
        self.inner.wait_log(after, timeout_s)
    }
    fn storage_features(&self) -> ssync_net::RemoteResult<StorageFeatures> {
        self.inner.storage_features()
    }
    fn get_checkpoint(&self) -> ssync_net::RemoteResult<Option<CheckpointTuple>> {
        self.inner.get_checkpoint()
    }
    fn put_checkpoint(
        &self,
        bytes: &[u8],
        seq: u64,
        vault_etag: &str,
        prefix_hex: &str,
        replace: Option<&str>,
    ) -> ssync_net::RemoteResult<String> {
        self.inner
            .put_checkpoint(bytes, seq, vault_etag, prefix_hex, replace)
    }
    fn gc_create_plan(
        &self,
        request_id: &str,
        head: u64,
        vault_etag: &str,
        coverage: &str,
    ) -> ssync_net::RemoteResult<GcPlanStarted> {
        self.inner
            .gc_create_plan(request_id, head, vault_etag, coverage)
    }
    fn gc_put_marks(&self, plan: &str, page: u64, ids: &[BlobId]) -> ssync_net::RemoteResult<()> {
        self.inner.gc_put_marks(plan, page, ids)
    }
    fn gc_seal_plan(
        &self,
        plan: &str,
        pages: u64,
        ids: u64,
        digest_hex: &str,
    ) -> ssync_net::RemoteResult<GcStatus> {
        self.inner.gc_seal_plan(plan, pages, ids, digest_hex)
    }
    fn gc_plan_status(&self, plan: &str) -> ssync_net::RemoteResult<GcStatus> {
        self.inner.gc_plan_status(plan)
    }
    fn gc_candidates(
        &self,
        plan: &str,
        after: Option<&str>,
        limit: u32,
    ) -> ssync_net::RemoteResult<GcCandidatesPage> {
        self.inner.gc_candidates(plan, after, limit)
    }
}

/// A remote wrapper that loses exactly one scripted GC reply — after the
/// inner server committed the write — the way a dropped connection in the
/// reply flight behaves: the create reply (the plan stays admitted, the
/// client never hears of it) or the seal reply (the plan stays sealed). It
/// also records every GC identity the client put on the wire, so a test can
/// prove a resume repeats the frozen request id, page split and declaration.
/// Clones share the arms and the records, so tests can arm and observe the
/// wrapper the vault actually holds.
struct LostGcReply {
    shared: Arc<LostGcShared>,
    inner: MemoryRemote,
}
struct LostGcShared {
    arm_create: AtomicBool,
    arm_seal: AtomicBool,
    creates: Mutex<Vec<String>>,
    marks: Mutex<Vec<BlobId>>,
    seals: Mutex<Vec<(u64, u64, String)>>,
    created: Mutex<Option<GcPlanStarted>>,
}
impl LostGcReply {
    fn new(inner: MemoryRemote) -> Self {
        Self {
            shared: Arc::new(LostGcShared {
                arm_create: AtomicBool::new(false),
                arm_seal: AtomicBool::new(false),
                creates: Mutex::new(Vec::new()),
                marks: Mutex::new(Vec::new()),
                seals: Mutex::new(Vec::new()),
                created: Mutex::new(None),
            }),
            inner,
        }
    }
    fn arm_create(&self) {
        self.shared.arm_create.store(true, Ordering::SeqCst);
    }
    fn arm_seal(&self) {
        self.shared.arm_seal.store(true, Ordering::SeqCst);
    }
    fn creates(&self) -> Vec<String> {
        self.shared.creates.lock().unwrap().clone()
    }
    /// Every mark id put on the wire, in call order across pages.
    fn marks(&self) -> Vec<BlobId> {
        self.shared.marks.lock().unwrap().clone()
    }
    fn seals(&self) -> Vec<(u64, u64, String)> {
        self.shared.seals.lock().unwrap().clone()
    }
    /// The plan the inner server admitted before its reply was lost.
    fn created(&self) -> Option<GcPlanStarted> {
        self.shared.created.lock().unwrap().clone()
    }
}
impl Clone for LostGcReply {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            inner: self.inner.clone(),
        }
    }
}
impl Remote for LostGcReply {
    fn stats(&self) -> ssync_net::RemoteResult<ssync_net::ServerStats> {
        self.inner.stats()
    }
    fn put_blob(&self, id: &BlobId, bytes: &[u8]) -> ssync_net::RemoteResult<PutOutcome> {
        self.inner.put_blob(id, bytes)
    }
    fn get_blob(&self, id: &BlobId) -> ssync_net::RemoteResult<Vec<u8>> {
        self.inner.get_blob(id)
    }
    fn has_blob(&self, id: &BlobId) -> ssync_net::RemoteResult<bool> {
        self.inner.has_blob(id)
    }
    fn missing_blobs(&self, ids: &[BlobId]) -> ssync_net::RemoteResult<Vec<BlobId>> {
        self.inner.missing_blobs(ids)
    }
    fn get_vault(&self) -> ssync_net::RemoteResult<Option<WireVaultHeader>> {
        self.inner.get_vault()
    }
    fn create_vault(&self, bytes: &[u8]) -> ssync_net::RemoteResult<()> {
        self.inner.create_vault(bytes)
    }
    fn replace_vault(&self, bytes: &[u8], if_match_etag: &str) -> ssync_net::RemoteResult<()> {
        self.inner.replace_vault(bytes, if_match_etag)
    }
    fn append_log(
        &self,
        record_id: &RecordId,
        payload: &[u8],
        expect_head: Option<u64>,
    ) -> ssync_net::RemoteResult<u64> {
        self.inner.append_log(record_id, payload, expect_head)
    }
    fn read_log(&self, after: u64, limit: u32, max_bytes: u64) -> ssync_net::RemoteResult<LogPage> {
        self.inner.read_log(after, limit, max_bytes)
    }
    fn log_head(&self) -> ssync_net::RemoteResult<u64> {
        self.inner.log_head()
    }
    fn wait_log(&self, after: u64, timeout_s: u32) -> ssync_net::RemoteResult<u64> {
        self.inner.wait_log(after, timeout_s)
    }
    fn storage_features(&self) -> ssync_net::RemoteResult<StorageFeatures> {
        self.inner.storage_features()
    }
    fn get_checkpoint(&self) -> ssync_net::RemoteResult<Option<CheckpointTuple>> {
        self.inner.get_checkpoint()
    }
    fn put_checkpoint(
        &self,
        bytes: &[u8],
        seq: u64,
        vault_etag: &str,
        prefix_hex: &str,
        replace: Option<&str>,
    ) -> ssync_net::RemoteResult<String> {
        self.inner
            .put_checkpoint(bytes, seq, vault_etag, prefix_hex, replace)
    }
    fn gc_create_plan(
        &self,
        request_id: &str,
        head: u64,
        vault_etag: &str,
        coverage: &str,
    ) -> ssync_net::RemoteResult<GcPlanStarted> {
        let shared = &self.shared;
        shared.creates.lock().unwrap().push(request_id.to_owned());
        let started = self
            .inner
            .gc_create_plan(request_id, head, vault_etag, coverage);
        if shared.arm_create.swap(false, Ordering::SeqCst) {
            // The server admitted the plan; the reply is lost in flight.
            if let Ok(started) = &started {
                *shared.created.lock().unwrap() = Some(started.clone());
            }
            return Err(RemoteError::Network("create reply lost".into()));
        }
        started
    }
    fn gc_put_marks(&self, plan: &str, page: u64, ids: &[BlobId]) -> ssync_net::RemoteResult<()> {
        self.shared.marks.lock().unwrap().extend_from_slice(ids);
        self.inner.gc_put_marks(plan, page, ids)
    }
    fn gc_seal_plan(
        &self,
        plan: &str,
        pages: u64,
        ids: u64,
        digest_hex: &str,
    ) -> ssync_net::RemoteResult<GcStatus> {
        self.shared
            .seals
            .lock()
            .unwrap()
            .push((pages, ids, digest_hex.to_owned()));
        let sealed = self.inner.gc_seal_plan(plan, pages, ids, digest_hex);
        if self.shared.arm_seal.swap(false, Ordering::SeqCst) {
            // The plan sealed; the reply is lost in flight.
            return Err(RemoteError::Network("seal reply lost".into()));
        }
        sealed
    }
    fn gc_plan_status(&self, plan: &str) -> ssync_net::RemoteResult<GcStatus> {
        self.inner.gc_plan_status(plan)
    }
    fn gc_candidates(
        &self,
        plan: &str,
        after: Option<&str>,
        limit: u32,
    ) -> ssync_net::RemoteResult<GcCandidatesPage> {
        self.inner.gc_candidates(plan, after, limit)
    }
}

/// A separate store directory sharing the fixture's server.
fn open_store<R: Remote + Clone + 'static>(f: &Fixture, remote: &R, name: &str) -> Vault {
    let v = Vault::open_with_remote(
        f.tmp
            .path()
            .join(name)
            .join("data")
            .to_str()
            .unwrap()
            .into(),
        f.tmp
            .path()
            .join(name)
            .join("cache")
            .to_str()
            .unwrap()
            .into(),
        Box::new(remote.clone()),
    )
    .unwrap();
    v.configure(URL.into(), TOKEN.into(), name.into()).unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    v
}
fn store_db(f: &Fixture, name: &str) -> rusqlite::Connection {
    keyed(&f.tmp.path().join(name).join("data/store.db"), &SECRETS.1)
}
fn catalog(f: &Fixture, name: &str) -> Vec<(String, String, String, i64, u64, i64, i64)> {
    let db = store_db(f, name);
    let mut stmt = db
        .prepare("SELECT hex(id),hex(parent),name,kind,seq,removed,visible FROM nodes ORDER BY id")
        .unwrap();
    stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, u64>(4)?,
            r.get::<_, i64>(5)?,
            r.get::<_, i64>(6)?,
        ))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}
fn chunk_rows(f: &Fixture, name: &str) -> Vec<(String, i64, String, u64)> {
    let db = store_db(f, name);
    let mut stmt = db
        .prepare("SELECT hex(node),idx,hex(blob),plain_len FROM chunks ORDER BY node,idx")
        .unwrap();
    stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, u64>(3)?,
        ))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}
fn seen_rows(f: &Fixture, name: &str) -> Vec<(u64, String)> {
    let db = store_db(f, name);
    let mut stmt = db
        .prepare("SELECT seq,hex(rid) FROM seen ORDER BY seq")
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}
fn cursor_of(f: &Fixture, name: &str) -> u64 {
    store_db(f, name)
        .query_row("SELECT cursor FROM config", [], |r| r.get(0))
        .unwrap()
}

fn storage(checkpoint: bool, gc: bool) -> Option<StorageFeatures> {
    Some(StorageFeatures {
        checkpoint,
        max_checkpoint_bytes: checkpoint.then_some(16 * 1024 * 1024),
        gc: gc.then_some(GcMode::Plan),
    })
}

/// A history with a moved-then-tombstoned folder, a renamed file and a
/// conflict copy: exactly the shapes bootstrap equivalence must preserve.
fn seeded_history(f: &Fixture) {
    f.append(vec![dir(1, 0, "Reports")]);
    f.append(vec![file(
        2,
        1,
        "a.png",
        f.info(b"first bytes", Some(JPEG)),
    )]);
    f.append(vec![dir(3, 0, "Scratch")]);
    f.append(vec![dir(3, 1, "Scratch")]); // move under Reports
    f.append(vec![Op::remove(id(3), 4)]); // tombstone
    f.append(vec![{
        let mut p = PutNode {
            id: id(2).to_vec(),
            parent_id: id(1).to_vec(),
            kind: fmt::NodeKind::File as i32,
            name: "a-renamed.png".into(),
            ..Default::default()
        };
        p.file = Some(f.info(b"first bytes", Some(JPEG)));
        Op::put(p)
    }]);
    let mut p = PutNode {
        id: id(9).to_vec(),
        parent_id: id(1).to_vec(),
        kind: fmt::NodeKind::File as i32,
        name: "a.png".into(),
        ..Default::default()
    };
    p.file = Some(f.info(b"conflicting bytes", None));
    f.append(vec![Op::put(p)]);
}

#[test]
fn bounded_slot_compact_publish_and_trusted_join() {
    use fmt::checkpoint as ck;

    let f = Fixture::new();
    let slot = |bytes| {
        f.remote.set_storage_features(Some(StorageFeatures {
            checkpoint: true,
            max_checkpoint_bytes: Some(bytes),
            gc: None,
        }));
    };
    let w = open_store(&f, &f.remote, "writer");
    f.append(vec![dir(1, 0, "Café")]);
    let mut info = f.info(b"photo", Some(JPEG));
    info.media = Some(fmt::record::Media {
        mime: "image/jpeg".into(),
        ..Default::default()
    });
    f.append(vec![file(2, 1, "猫.jpg", info)]);
    w.sync_now().unwrap();
    let digest = blake3::hash(&f.remote.get_vault().unwrap().unwrap().bytes);
    let publish = |limit| {
        slot(limit);
        assert!(matches!(
            w.publish_checkpoint().unwrap(),
            PublishOutcome::Published { seq: 2, .. }
        ));
        let t = f.remote.get_checkpoint().unwrap().unwrap();
        assert!(t.bytes.len() as u64 <= limit);
        let aad = ck::envelope_aad(SECRETS.0.vault_id(), t.seq, &t.prefix, digest.as_bytes());
        let plain = ck::open(&SECRETS.1.checkpoint_key(), &aad, &t.bytes).unwrap();
        let (state, compact) = ck::decode_bootstrap_state(&plain).unwrap();
        if compact {
            let len = u32::from_be_bytes(plain[1..5].try_into().unwrap());
            assert_eq!(len as usize, ck::encode_state(&state).len());
        }
        (t.bytes.len() as u64, state, compact)
    };
    let (full, mut state, compact) = publish(4096);
    assert!(!compact);
    assert_eq!(state.nodes[1].mime, "image/jpeg");
    let payload = state.seen[1].payload.take().unwrap();
    let strings = state
        .nodes
        .iter()
        .map(|n| n.name.len() + n.display.len() + n.mime.len())
        .sum::<usize>();
    assert_eq!(
        ck::exact_rows_bytes(
            ck::min_rows_bytes(2, 1, 2, 1).unwrap(),
            strings as u64,
            1,
            1,
            1,
            payload.len() as u64
        ),
        Some((
            ck::encode_state(&state).len() as u64,
            full - ck::ENVELOPE_OVERHEAD
        ))
    );
    let (small, rows, compact) = publish(full - 1);
    assert!(compact);
    assert!(rows == state);
    let boot = open_store(&f, &f.remote, "boot");
    boot.set_checkpoint_trust(true);
    assert_eq!(boot.sync_now().unwrap().applied_records, 0);
    assert_eq!(cursor_of(&f, "boot"), 2);
    assert_eq!(catalog(&f, "boot"), catalog(&f, "writer"));
    assert_eq!(chunk_rows(&f, "boot"), chunk_rows(&f, "writer"));
    assert_eq!(seen_rows(&f, "boot"), seen_rows(&f, "writer"));
    let restored: Vec<u8> = store_db(&f, "boot")
        .query_row("SELECT payload FROM seen WHERE seq=2", [], |r| r.get(0))
        .unwrap();
    assert!(restored == payload);

    let saved = f.remote.checkpoint_slot();
    let puts = f.remote.call_count(CallKind::PutCheckpoint);
    slot(small - 1);
    assert_eq!(w.publish_checkpoint().unwrap(), PublishOutcome::TooLarge);
    assert_eq!(f.remote.call_count(CallKind::PutCheckpoint), puts);
    assert_eq!(f.remote.checkpoint_slot(), saved);
}

#[test]
fn bounded_slot_compact_refuses_live_divergence() {
    let f = Fixture::new();
    f.remote.set_storage_features(Some(StorageFeatures {
        checkpoint: true,
        max_checkpoint_bytes: Some(512),
        gc: None,
    }));
    let w = open_store(&f, &f.remote, "writer");
    seeded_history(&f);
    w.sync_now().unwrap();
    let db = store_db(&f, "writer");
    let mut payload: Vec<u8> = db
        .query_row("SELECT payload FROM seen WHERE seq=7", [], |r| r.get(0))
        .unwrap();
    payload[0] ^= 1;
    db.execute("UPDATE seen SET payload=? WHERE seq=7", [&payload])
        .unwrap();
    assert_eq!(w.publish_checkpoint().unwrap(), PublishOutcome::Diverged);
    payload[0] ^= 1;
    db.execute("UPDATE seen SET payload=? WHERE seq=7", [&payload])
        .unwrap();
    assert_eq!(
        db.execute(
            "UPDATE nodes SET name='Changed' WHERE id=?",
            [id(1).as_slice()]
        )
        .unwrap(),
        1
    );
    assert_eq!(w.publish_checkpoint().unwrap(), PublishOutcome::Diverged);
    assert_eq!(f.remote.call_count(CallKind::PutCheckpoint), 0);
    assert!(f.remote.checkpoint_slot().is_none());
}

#[test]
fn bounded_slot_broken_second_tail_page_replays_from_zero() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, false));
    let w = open_store(&f, &f.remote, "writer");
    f.append(vec![dir(1, 0, "Base")]);
    w.sync_now().unwrap();
    assert!(matches!(
        w.publish_checkpoint().unwrap(),
        PublishOutcome::Published { seq: 1, .. }
    ));
    f.append(vec![file(2, 1, "a.png", f.info(b"tail", None))]);
    f.append(vec![dir(3, 1, "Last")]);
    w.sync_now().unwrap();
    let boot = open_store(&f, &BrokenTail::new(f.remote.clone(), 2), "boot");
    boot.set_checkpoint_trust(true);
    let reads = f.remote.call_count(CallKind::ReadLog);
    assert_eq!(boot.sync_now().unwrap().applied_records, 3);
    assert_eq!(f.remote.call_count(CallKind::ReadLog) - reads, 4);
    assert_eq!(cursor_of(&f, "boot"), 3);
    assert_eq!(catalog(&f, "boot"), catalog(&f, "writer"));
    assert_eq!(chunk_rows(&f, "boot"), chunk_rows(&f, "writer"));
    assert_eq!(seen_rows(&f, "boot"), seen_rows(&f, "writer"));
}

#[test]
fn bootstrap_from_checkpoint_equals_full_replay() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, false));
    let w = open_store(&f, &f.remote, "writer");
    seeded_history(&f);
    w.sync_now().unwrap();
    let head = f.remote.log_head().unwrap();
    assert_eq!(
        w.publish_checkpoint().unwrap(),
        PublishOutcome::Published {
            seq: head,
            etag: f.remote.get_checkpoint().unwrap().unwrap().etag,
        }
    );

    // A fresh store that opted into trusting the publisher bootstraps from
    // the checkpoint and replays only the tail.
    let boot = open_store(&f, &f.remote, "boot");
    boot.set_checkpoint_trust(true);
    let boot_sync = boot.sync_now().unwrap();
    assert_eq!(boot_sync.applied_records, 0); // the tail was empty
    assert_eq!(boot_sync.head_seq, head);
    assert_eq!(cursor_of(&f, "boot"), head);

    // Another fresh store that never consents replays everything from zero
    // (and never reads the checkpoint slot) and must land on an identical
    // catalog.
    f.remote.set_storage_features(storage(false, false));
    let probed = f.remote.call_count(CallKind::GetCheckpoint);
    let full = open_store(&f, &f.remote, "full");
    let full_sync = full.sync_now().unwrap();
    f.remote.set_storage_features(storage(true, false));
    assert_eq!(f.remote.call_count(CallKind::GetCheckpoint), probed);
    assert_eq!(full_sync.applied_records, 7);
    assert_eq!(cursor_of(&f, "full"), head);
    assert_eq!(catalog(&f, "boot"), catalog(&f, "full"));
    assert_eq!(chunk_rows(&f, "boot"), chunk_rows(&f, "full"));
    assert_eq!(seen_rows(&f, "boot"), seen_rows(&f, "full"));
    assert_eq!(seen_rows(&f, "boot").len(), 7);
    // Tombstones stay tombstoned; the conflict copy coexists by display rank.
    assert_eq!(
        catalog(&f, "boot")
            .iter()
            .filter(|(_, _, _, _, _, removed, _)| *removed == 1)
            .count(),
        1
    );
    let names: Vec<String> = catalog(&f, "boot")
        .iter()
        .map(|(_, _, n, ..)| n.clone())
        .collect();
    assert!(names.contains(&"a-renamed.png".to_string()));
    assert!(names.contains(&"a.png".to_string()));
}

#[test]
fn damaged_checkpoint_falls_back_to_a_full_replay() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, false));
    let w = open_store(&f, &f.remote, "writer");
    seeded_history(&f);
    w.sync_now().unwrap();
    let head = f.remote.log_head().unwrap();
    assert!(matches!(
        w.publish_checkpoint().unwrap(),
        PublishOutcome::Published { .. }
    ));
    // A disk flip under the stored object: the server detects the damage and
    // the bootstrap must treat it as "no usable checkpoint".
    let mut bytes = f.remote.get_checkpoint().unwrap().unwrap().bytes;
    let at = bytes.len() / 2;
    bytes[at] ^= 0x40;
    f.remote.damage_checkpoint(bytes);

    let boot = open_store(&f, &f.remote, "boot");
    boot.set_checkpoint_trust(true);
    boot.sync_now().unwrap();
    assert_eq!(cursor_of(&f, "boot"), head);
    assert_eq!(seen_rows(&f, "boot").len(), 7);
    assert_eq!(catalog(&f, "boot"), catalog(&f, "writer"));
}

#[test]
fn stale_and_rebound_checkpoints_are_ignored() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, false));
    let w = open_store(&f, &f.remote, "writer");
    f.append(vec![dir(1, 0, "Reports")]);
    w.sync_now().unwrap();
    let head = f.remote.log_head().unwrap();
    assert!(matches!(
        w.publish_checkpoint().unwrap(),
        PublishOutcome::Published { .. }
    ));
    // A rewrap after publication invalidates the stored header binding.
    f.remote.relabel_checkpoint(
        head,
        blake3::hash(b"a different header").to_hex().to_string(),
    );
    let boot = open_store(&f, &f.remote, "boot");
    boot.set_checkpoint_trust(true);
    boot.sync_now().unwrap();
    assert_eq!(cursor_of(&f, "boot"), head);
    assert_eq!(seen_rows(&f, "boot").len(), 1);
}

#[test]
fn checkpoint_is_not_consulted_without_explicit_trust() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, false));
    let w = open_store(&f, &f.remote, "writer");
    seeded_history(&f);
    w.sync_now().unwrap();
    let head = f.remote.log_head().unwrap();
    assert!(matches!(
        w.publish_checkpoint().unwrap(),
        PublishOutcome::Published { .. }
    ));

    // A shared bearer is not a publisher to trust: without this session's
    // explicit consent the checkpoint slot is never even read, and the sync
    // is a full replay.
    let boot = open_store(&f, &f.remote, "boot");
    assert!(!boot.checkpoint_trust());
    let probed = f.remote.call_count(CallKind::GetCheckpoint);
    let r = boot.sync_now().unwrap();
    assert_eq!(f.remote.call_count(CallKind::GetCheckpoint), probed);
    assert_eq!(r.applied_records, 7);
    assert_eq!(cursor_of(&f, "boot"), head);

    // With consent, an empty catalog bootstraps from the publication and
    // lands on the same catalog after replaying just the tail.
    let fast = open_store(&f, &f.remote, "fast");
    fast.set_checkpoint_trust(true);
    let r = fast.sync_now().unwrap();
    assert_eq!(f.remote.call_count(CallKind::GetCheckpoint), probed + 1);
    assert_eq!(r.applied_records, 0); // the tail was empty
    assert_eq!(r.head_seq, head);
    assert_eq!(catalog(&f, "fast"), catalog(&f, "boot"));
    assert_eq!(chunk_rows(&f, "fast"), chunk_rows(&f, "boot"));

    // Consent is session-scoped: locking resets it.
    fast.lock().unwrap();
    assert!(!fast.checkpoint_trust());
}

#[test]
fn broken_tail_after_bootstrap_replays_from_zero() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, false));
    let w = open_store(&f, &f.remote, "writer");
    f.append(vec![dir(1, 0, "Reports")]);
    f.append(vec![file(2, 1, "a.png", f.info(b"payload", None))]);
    w.sync_now().unwrap();
    let head = f.remote.log_head().unwrap();
    assert!(matches!(
        w.publish_checkpoint().unwrap(),
        PublishOutcome::Published { .. }
    ));
    // Records after the checkpoint arrive over a corrupted tail.
    f.append(vec![dir(4, 0, "Later")]);
    let broken = BrokenTail::new(f.remote.clone(), head);
    let boot = open_store(&f, &broken, "boot");
    boot.set_checkpoint_trust(true);
    boot.sync_now().unwrap();
    // The fallback rebuilt the catalog from zero and synced to the head.
    assert_eq!(cursor_of(&f, "boot"), head + 1);
    assert_eq!(seen_rows(&f, "boot").len(), 3);
    let names: Vec<String> = catalog(&f, "boot")
        .iter()
        .map(|(_, _, n, ..)| n.clone())
        .collect();
    assert!(names.contains(&"Later".to_string()));
    assert!(names.contains(&"a.png".to_string()));
    assert_eq!(chunk_rows(&f, "boot").len(), 1);
}

#[test]
fn auto_checkpoint_publishes_only_when_the_slot_is_far_enough_behind() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(false, false));
    let w = open_store(&f, &f.remote, "writer");
    for n in 1..=3 {
        f.append(vec![dir(n, 0, &format!("d{n}"))]);
    }
    w.sync_now().unwrap();
    // Below the gap, and with checkpoints unsupported: nothing happens.
    assert_eq!(w.auto_checkpoint(4).unwrap(), None);
    assert_eq!(w.auto_checkpoint(2).unwrap(), None);

    f.remote.set_storage_features(storage(true, false));
    assert!(f.remote.get_checkpoint().unwrap().is_none());
    // Empty slot at least `min_gap` behind the local cursor: publish.
    assert!(matches!(
        w.auto_checkpoint(2).unwrap(),
        Some(PublishOutcome::Published { seq: 3, .. })
    ));
    // Slot is current: no republication.
    assert_eq!(w.auto_checkpoint(1).unwrap(), None);
    f.append(vec![dir(4, 0, "d4")]);
    w.sync_now().unwrap();
    assert_eq!(w.auto_checkpoint(2).unwrap(), None);
    assert_eq!(f.remote.get_checkpoint().unwrap().unwrap().seq, 3);
    assert!(matches!(
        w.auto_checkpoint(1).unwrap(),
        Some(PublishOutcome::Published { seq: 4, .. })
    ));
}

#[test]
fn publish_refuses_when_behind_empty_or_unverified() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, false));
    let w = open_store(&f, &f.remote, "writer");
    // Empty vault: nothing to publish.
    assert_eq!(w.publish_checkpoint().unwrap(), PublishOutcome::Empty);
    f.append(vec![dir(1, 0, "Reports")]);
    // The local catalog has not replayed anything yet.
    assert_eq!(w.publish_checkpoint().unwrap(), PublishOutcome::NotCurrent);
    w.sync_now().unwrap();
    let head = f.remote.log_head().unwrap();
    let outcome = w.publish_checkpoint().unwrap();
    assert!(matches!(outcome, PublishOutcome::Published { seq: 1, .. }));
    // Republishing at the same sequence is a legal replace.
    assert!(matches!(
        w.publish_checkpoint().unwrap(),
        PublishOutcome::Published { seq: 1, .. }
    ));

    // An unauthenticated frame in history refuses publication: no prefix may
    // be derived over unverified frames.
    f.remote
        .append_log(&[9; 16], b"garbage bytes", Some(head))
        .unwrap();
    let w2 = open_store(&f, &f.remote, "writer2");
    w2.sync_now().unwrap();
    assert_eq!(w2.publish_checkpoint().unwrap(), PublishOutcome::Unverified);
}

#[test]
fn bootstrap_refuses_a_same_height_fork_of_history() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, false));
    let w = open_store(&f, &f.remote, "writer");
    f.append(vec![dir(1, 0, "Reports")]);
    f.append(vec![dir(2, 0, "Archive")]);
    w.sync_now().unwrap();
    let head = f.remote.log_head().unwrap();
    assert!(matches!(
        w.publish_checkpoint().unwrap(),
        PublishOutcome::Published { .. }
    ));

    // Same vault, same header, same height — different frames at the same
    // sequences. The publication stays valid AEAD bound to this vault, so a
    // consumer that trusted the server tuple alone would install a state the
    // real history never produced.
    let page = f.remote.stored_log_page(0, 10, 1 << 20).unwrap();
    let rid = page.entries[0].record_id;
    let fork = fmt::seal_record(
        &SECRETS.1.log_key(),
        SECRETS.0.vault_id(),
        &rid,
        &LogRecord {
            device_id: id(99).to_vec(),
            device_counter: 1,
            ops: vec![dir(1, 0, "Forked")],
            ..Default::default()
        },
    )
    .unwrap();
    f.remote.store_log_payload_unchecked(1, fork).unwrap();

    let boot = open_store(&f, &f.remote, "boot");
    boot.set_checkpoint_trust(true);
    let r = boot.sync_now().unwrap();
    // The digest recomputed through the sealed sequence did not match the
    // sealed prefix: the hint was refused and the forked history was fully
    // replayed instead.
    assert_eq!(r.applied_records, 2);
    assert_eq!(cursor_of(&f, "boot"), head);
    let names: Vec<String> = catalog(&f, "boot")
        .iter()
        .map(|(_, _, n, ..)| n.clone())
        .collect();
    assert!(names.contains(&"Forked".to_string()));
    assert!(names.contains(&"Archive".to_string()));
    assert!(!names.contains(&"Reports".to_string()));
}

#[test]
fn failed_transport_mid_bootstrap_leaves_the_catalog_empty() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, false));
    let w = open_store(&f, &f.remote, "writer");
    f.append(vec![dir(1, 0, "Reports")]);
    f.append(vec![file(2, 1, "a.png", f.info(b"payload", None))]);
    f.append(vec![dir(3, 0, "Archive")]);
    w.sync_now().unwrap();
    let head = f.remote.log_head().unwrap();
    assert!(matches!(
        w.publish_checkpoint().unwrap(),
        PublishOutcome::Published { .. }
    ));

    // Probe succeeds; the fetch of the frames that bind the hint fails.
    // Calls: get_vault, get_checkpoint, then the first prefix page.
    f.remote
        .fail_after(3, 1, RemoteError::Network("offline".into()));
    let boot = open_store(&f, &f.remote, "boot");
    boot.set_checkpoint_trust(true);
    assert!(matches!(boot.sync_now(), Err(SsyncError::Network(_))));
    // Nothing was installed: the live store is still an empty catalog, not a
    // checkpoint at S awaiting an ambiguous tail.
    assert_eq!(cursor_of(&f, "boot"), 0);
    assert!(seen_rows(&f, "boot").is_empty());
    assert_eq!(catalog(&f, "boot").len(), 0);
    // The next sync retries the bootstrap and succeeds; the catalog is the
    // checkpoint state plus an empty tail, identical to a full replay.
    let r = boot.sync_now().unwrap();
    assert_eq!(r.applied_records, 0); // the tail was empty
    assert_eq!(cursor_of(&f, "boot"), head);
    assert_eq!(catalog(&f, "boot").len(), 3); // Reports, a.png, Archive
}

#[test]
fn ambiguous_publication_replies_are_resolved_exactly() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, false));
    let w = open_store(&f, &f.remote, "writer");
    f.append(vec![dir(1, 0, "Reports")]);
    f.append(vec![dir(2, 0, "Archive")]);
    w.sync_now().unwrap();
    let head = f.remote.log_head().unwrap();

    // A PUT whose reply is lost after the server stored the bytes: the read
    // back returns this exact publication (same ciphertext, sequence, prefix,
    // header binding, ETag), and the client reports it as published instead
    // of blind-retrying or calling it unresolved.
    f.remote
        .script_checkpoint_put_loss(true, RemoteError::Network("reply lost".into()));
    assert!(matches!(
        w.publish_checkpoint().unwrap(),
        PublishOutcome::Published { .. }
    ));
    assert_eq!(f.remote.checkpoint_slot().unwrap().1, head);

    // A PUT that loses the race against another publisher at a newer
    // sequence: never replaced, reported as superseded.
    f.remote
        .script_checkpoint_put_loss(false, RemoteError::PreconditionFailed);
    f.remote.set_checkpoint_view_raw(
        b"another publisher's ciphertext".to_vec(),
        blake3::hash(b"another publisher's ciphertext")
            .to_hex()
            .to_string(),
        head + 1,
        blake3::hash(b"the header").to_hex().to_string(),
        "b".repeat(64),
    );
    assert_eq!(
        w.publish_checkpoint().unwrap(),
        PublishOutcome::Superseded { seq: head + 1 }
    );
    // The other publisher's slot is still exactly what is stored.
    assert_eq!(f.remote.checkpoint_slot().unwrap().1, head); // store untouched by our failed PUT
    f.remote.clear_checkpoint_view();
    assert_eq!(f.remote.checkpoint_slot().unwrap().1, head);

    // A PUT that stored nothing and a slot that is neither ours nor newer:
    // unresolved, and left exactly as it was.
    f.remote
        .script_checkpoint_put_loss(false, RemoteError::Network("reply lost".into()));
    assert_eq!(w.publish_checkpoint().unwrap(), PublishOutcome::Unresolved);
    assert_eq!(f.remote.checkpoint_slot().unwrap().1, head);
}

#[test]
fn publication_without_the_capability_is_unsupported() {
    let f = Fixture::new();
    let w = open_store(&f, &f.remote, "writer");
    assert_eq!(w.publish_checkpoint().unwrap(), PublishOutcome::Unsupported);
    assert_eq!(w.gc_declare().unwrap(), GcInspection::Unsupported);
    f.remote.set_storage_features(storage(false, false));
    assert_eq!(w.publish_checkpoint().unwrap(), PublishOutcome::Unsupported);
    // Checkpoint off but GC on: GC still works, checkpoint stays unsupported.
    f.remote.set_storage_features(storage(false, true));
    assert_eq!(w.publish_checkpoint().unwrap(), PublishOutcome::Unsupported);
    assert_eq!(w.gc_live_preview().unwrap().live_ids, 0);
}

#[test]
fn a_non_publisher_refusal_is_reported_as_unsupported() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, false));
    let w = open_store(&f, &f.remote, "writer");
    f.append(vec![dir(1, 0, "Reports")]);
    w.sync_now().unwrap();
    // 403 on the PUT: this bearer holds the shared credential but the operator
    // has not listed it as a publisher. A definite, per-bearer refusal: reported
    // as unsupported, never retried, and the slot stays untouched. The real
    // server answers 404 for the same refusal; both are typed the same way.
    f.remote
        .script_checkpoint_put_loss(false, RemoteError::Forbidden);
    assert_eq!(w.publish_checkpoint().unwrap(), PublishOutcome::Unsupported);
    assert_eq!(f.remote.checkpoint_slot(), None);
    f.remote
        .script_checkpoint_put_loss(false, RemoteError::NotFound);
    assert_eq!(w.publish_checkpoint().unwrap(), PublishOutcome::Unsupported);
    assert_eq!(f.remote.checkpoint_slot(), None);
}

#[test]
fn gc_declaration_reports_candidates_and_never_sweeps() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let w = open_store(&f, &f.remote, "writer");
    f.append(vec![file(1, 0, "a.bin", f.info(b"kept bytes", Some(JPEG)))]);
    // A blob no record ever referenced: an abandoned upload.
    let key = FileKey::from_bytes(&[3; 32]);
    let abandoned_bytes = fmt::seal_chunk(&key, 0, 5, CS as u32, b"gone!").unwrap();
    let abandoned = fmt::blob_id(&abandoned_bytes);
    f.remote.store_blob_unchecked(abandoned, abandoned_bytes);
    w.sync_now().unwrap();

    // The preview is local-only and covers exactly the referenced blobs.
    let preview = w.gc_live_preview().unwrap();
    assert_eq!(preview.live_ids, 2); // one chunk blob + one thumbnail
    assert_eq!(preview.cursor, f.remote.log_head().unwrap());

    let report = match w.gc_declare().unwrap() {
        GcInspection::Done(report) => report,
        other => panic!("expected a report, got {other:?}"),
    };
    assert!(!report.status.sweepable);
    assert_eq!(report.status.reason.as_deref(), Some("legacy_v1"));
    assert_eq!(report.declared_ids, 2);
    assert_eq!(report.pages, 1);
    assert_eq!(report.candidate_count, 1);
    assert_eq!(report.candidates[0].id, hex::encode(abandoned));
    assert_eq!(
        report.status.manifest_digest.as_deref(),
        Some(report.digest.as_str())
    );
}

/// M14 regression: publication beyond one log page. The sealed prefix must
/// fold *every* served frame continuously (`D_i = BLAKE3(D_{i-1} || frame_i)`
/// from record 1 through the head — the same oracle the server's
/// `compute_prefix` applies), no matter how many 256-entry pages the log
/// spans. 255 and 256 sit inside one page; 257 and 300 cross the page
/// boundary. Replay equivalence: a trusting fresh reader must install the
/// checkpoint itself (zero applied records) and land on a catalog identical
/// to a full replay.
#[test]
fn multipage_publish_binds_the_full_verified_prefix_and_replays_equivalently() {
    for n in [255u64, 256, 257, 300] {
        let f = Fixture::new();
        f.remote.set_storage_features(storage(true, false));
        let w = open_store(&f, &f.remote, "writer");
        for i in 0..n {
            f.append(vec![dir(1, 0, &format!("bulk-{i}"))]);
        }
        let sync = w.sync_now().unwrap();
        assert_eq!(sync.head_seq, n, "head for n={n}");
        assert_eq!(sync.applied_records, n, "applied for n={n}");

        // Independent oracle: fold the whole served log continuously, page
        // by page, exactly the way the server derives its prefix fence.
        let mut expected = fmt::checkpoint::prefix_initial();
        let mut pages = Vec::new();
        let mut after = 0u64;
        loop {
            let page = f.remote.read_log(after, 256, 32 * 1024 * 1024).unwrap();
            assert!(page.entries.len() <= 256, "page bound for n={n}");
            for entry in &page.entries {
                expected = fmt::checkpoint::prefix_next(
                    &expected,
                    &fmt::checkpoint::frame_bytes(entry.seq, &entry.record_id, &entry.payload),
                );
            }
            pages.push(page.entries.len() as u64);
            after = page.entries.last().map(|e| e.seq).unwrap_or(after);
            if after == n {
                break;
            }
        }
        assert_eq!(pages.len() as u64, n.div_ceil(256), "page count for n={n}");
        if n == 257 {
            assert_eq!(pages, vec![256, 1], "deterministic two-page split");
        }

        let outcome = w.publish_checkpoint().unwrap();
        let PublishOutcome::Published { seq, etag: _ } = outcome else {
            panic!("publish at n={n}: {outcome:?}")
        };
        assert_eq!(seq, n);
        let tuple = f.remote.get_checkpoint().unwrap().unwrap();
        assert_eq!(tuple.seq, n);
        assert_eq!(
            tuple.prefix, expected,
            "sealed prefix must fold the whole history at n={n}"
        );

        // Replay equivalence: a trusting fresh reader bootstraps from the
        // slot (zero applied records); an ordinary fresh reader replays the
        // whole log; both land on the identical catalog.
        let boot = open_store(&f, &f.remote, "boot");
        boot.set_checkpoint_trust(true);
        let boot_sync = boot.sync_now().unwrap();
        assert_eq!(boot_sync.head_seq, n);
        assert_eq!(
            boot_sync.applied_records, 0,
            "bootstrap must install the checkpoint at n={n}"
        );
        assert_eq!(cursor_of(&f, "boot"), n);
        let full = open_store(&f, &f.remote, "full");
        let full_sync = full.sync_now().unwrap();
        assert_eq!(full_sync.applied_records, n);
        assert_eq!(catalog(&f, "boot"), catalog(&f, "full"), "catalog n={n}");
        assert_eq!(
            chunk_rows(&f, "boot"),
            chunk_rows(&f, "full"),
            "chunks n={n}"
        );
        assert_eq!(seen_rows(&f, "boot"), seen_rows(&f, "full"), "seen n={n}");
        assert_eq!(seen_rows(&f, "boot").len() as u64, n);
    }
}

#[test]
fn gc_declaration_requires_the_verified_head() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let w = open_store(&f, &f.remote, "writer");
    f.append(vec![dir(1, 0, "Reports")]);
    assert_eq!(w.gc_declare().unwrap(), GcInspection::NotCurrent);
    w.sync_now().unwrap();
    assert!(matches!(w.gc_declare().unwrap(), GcInspection::Done(_)));
}

/// Reopen the same store directory over another remote: the closest a test
/// comes to a fresh process without a second device.
fn reopen_store<R: Remote + 'static>(f: &Fixture, remote: R, name: &str) -> Vault {
    let v = Vault::open_with_remote(
        f.tmp
            .path()
            .join(name)
            .join("data")
            .to_str()
            .unwrap()
            .into(),
        f.tmp
            .path()
            .join(name)
            .join("cache")
            .to_str()
            .unwrap()
            .into(),
        Box::new(remote),
    )
    .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    v
}

/// The exact live-id set an observer with the raw store key sees: the sorted
/// union of chunk and thumbnail blobs, the same oracle the server's marks
/// must carry.
fn live_ids(f: &Fixture, name: &str) -> Vec<BlobId> {
    store_db(f, name)
        .prepare(
            "SELECT id FROM (SELECT blob AS id FROM chunks
             UNION SELECT thumb AS id FROM nodes WHERE thumb IS NOT NULL) ORDER BY id",
        )
        .unwrap()
        .query_map([], |r| r.get::<_, Vec<u8>>(0))
        .unwrap()
        .map(|v| v.unwrap().try_into().unwrap())
        .collect()
}

/// An abandoned upload: a blob on the server no record ever referenced.
fn abandoned_blob(f: &Fixture) -> BlobId {
    let key = FileKey::from_bytes(&[7; 32]);
    let bytes = fmt::seal_chunk(&key, 0, 5, CS as u32, b"gone!").unwrap();
    let id = fmt::blob_id(&bytes);
    f.remote.store_blob_unchecked(id, bytes);
    id
}

/// M05 regression: the declaration is frozen inside SQLCipher before anything
/// is sent, and a create reply lost after the server admitted the plan —
/// across a full vault close and reopen — resumes the exact frozen request
/// id and the exact frozen id set with the exact page split. A second,
/// different declaration under a fresh id would be refused by the server
/// (`busy` or `request_conflict`); the journal exists so it never gets that
/// far.
#[test]
fn declaration_resume_preserves_frozen_ids() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let w = open_store(&f, &lost, "writer");

    // Enough live ids to cross the marks-page boundary: 4097 chunk blobs
    // plus one thumbnail, frozen across two pages (4096 + 2). One file per
    // op, at most the format's ops-per-record bound per frame.
    let mut ops = Vec::new();
    for i in 0..4097u64 {
        let name = format!("bulk-{i}.bin");
        let info = f.info(format!("payload {i}").as_bytes(), (i == 0).then_some(JPEG));
        ops.push(file(i + 1, 0, &name, info));
        if ops.len() == fmt::record::MAX_OPS_PER_RECORD {
            f.append(std::mem::take(&mut ops));
        }
    }
    f.append(ops);
    w.sync_now().unwrap();
    let abandoned = abandoned_blob(&f);
    let live = live_ids(&f, "writer");
    assert_eq!(live.len(), 4098, "fixture precondition: two pages");

    // First attempt: the create is admitted server-side, its reply is lost.
    lost.arm_create();
    assert!(matches!(w.gc_declare(), Err(SsyncError::Network(_))));
    let created = lost.created().expect("the server admitted the plan");
    assert_eq!(lost.creates().len(), 1);
    assert!(lost.marks().is_empty(), "nothing follows a lost create");
    drop(w); // the process is gone; only the journal and the server know

    // A fresh process reopens the same vault and resumes the same
    // declaration — no new request id, no new plan.
    let w = reopen_store(&f, lost.clone(), "writer");
    let report = match w.gc_declare().unwrap() {
        GcInspection::Done(report) => report,
        other => panic!("expected a report, got {other:?}"),
    };
    let creates = lost.creates();
    assert_eq!(creates.len(), 2, "the resume creates once, replaying");
    assert_eq!(creates[1], creates[0], "the frozen request id is reused");
    assert_eq!(report.plan, created.plan, "the server replayed one plan");

    // The sealed plan carries exactly the frozen ids, in the frozen order,
    // with the frozen page split and digest.
    assert_eq!(lost.marks(), live, "marks repeat the frozen rows verbatim");
    assert_eq!(report.declared_ids, 4098);
    assert_eq!(report.pages, 2);
    assert_eq!(report.head, cursor_of(&f, "writer"));
    let mut digest = blake3::Hasher::new();
    for id in &live {
        digest.update(id);
    }
    assert_eq!(report.digest, digest.finalize().to_hex().to_string());

    // The report is the declaration's own: every unreferenced blob, bounded
    // and display-only, and nothing was ever swept.
    assert_eq!(report.candidate_count, 1);
    assert_eq!(report.candidates[0].id, hex::encode(abandoned));
    assert_eq!(report.status.marked_ids, 4098);
    assert!(!report.status.sweepable);
    assert_eq!(report.status.reason.as_deref(), Some("legacy_v1"));

    // The journal settled: the next declaration mints a fresh identity.
    w.gc_declare().unwrap();
    let creates = lost.creates();
    assert_eq!(creates.len(), 3, "a settled journal declares afresh");
    assert_ne!(creates[2], creates[1]);
}

/// The frozen declaration is bound to the vault identity and the head it was
/// frozen at. A catalog that moved past the frozen head must fail closed —
/// an error that sends nothing — and only an explicit local discard frees
/// the journal for a fresh declaration.
#[test]
fn declaration_journal_fails_closed_on_incompatible_identity() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let w = open_store(&f, &lost, "writer");
    f.append(vec![file(1, 0, "a.bin", f.info(b"kept bytes", Some(JPEG)))]);
    w.sync_now().unwrap();

    // Freeze under a lost create reply.
    lost.arm_create();
    assert!(matches!(w.gc_declare(), Err(SsyncError::Network(_))));
    let frozen_creates = lost.creates().len();
    drop(w);

    // The catalog moves past the frozen head; a fresh process must refuse
    // the stale declaration without sending anything.
    let w = reopen_store(&f, lost.clone(), "writer");
    f.append(vec![dir(2, 0, "Later")]);
    w.sync_now().unwrap();
    let err = w.gc_declare().unwrap_err();
    assert!(matches!(err, SsyncError::Conflict(_)), "{err:?}");
    assert_eq!(
        lost.creates().len(),
        frozen_creates,
        "fail closed sends nothing"
    );

    // The discard is local-only: still nothing sent.
    w.gc_declare_discard().unwrap();
    assert_eq!(lost.creates().len(), frozen_creates);

    // A fresh declaration mints a new request id. The abandoned open plan of
    // the lost attempt still holds the server's one-plan slot: the typed
    // `busy` refusal surfaces and the fresh journal waits, unchanged.
    match w.gc_declare() {
        Err(SsyncError::Protocol(e)) => assert!(e.contains("busy"), "{e}"),
        other => panic!("expected the open plan to refuse a redeclare, got {other:?}"),
    }
    let creates = lost.creates();
    assert_eq!(creates.len(), frozen_creates + 1);
    assert_ne!(
        creates[frozen_creates],
        creates[frozen_creates - 1],
        "a fresh declaration mints a new request id"
    );
    assert_eq!(lost.seals().len(), 0, "a refused declaration seals nothing");
}

/// The returned report exposes the exact pair accepted by the explicit
/// retry API; both mismatch dimensions are local refusals with no create.
#[test]
fn gc_retry_requires_exact_displayed_pair_and_never_mints() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let w = open_store(&f, &lost, "writer");
    f.append(vec![file(1, 0, "a.bin", f.info(b"kept bytes", None))]);
    w.sync_now().unwrap();
    lost.arm_create();
    assert!(matches!(w.gc_declare(), Err(SsyncError::Network(_))));
    let pending = w.gc_declare_pending().unwrap().unwrap();
    let request_id = pending.request_id.clone();
    let manifest = pending.manifest.clone();
    assert_eq!(manifest.len(), 64);

    let before = lost.creates().len();
    let remote_before = [
        f.remote.call_count(CallKind::Features),
        f.remote.call_count(CallKind::GcCreate),
        f.remote.call_count(CallKind::GcMarks),
        f.remote.call_count(CallKind::GcSeal),
        f.remote.call_count(CallKind::GcStatus),
        f.remote.call_count(CallKind::GcCandidates),
    ];
    assert!(matches!(
        w.gc_declare_retry(&"0".repeat(64), &request_id),
        Err(SsyncError::Conflict(_))
    ));
    assert!(matches!(
        w.gc_declare_retry(&manifest, &"0".repeat(32)),
        Err(SsyncError::Conflict(_))
    ));
    assert_eq!(lost.creates().len(), before, "mismatches dispatch nothing");
    assert_eq!(
        remote_before,
        [
            f.remote.call_count(CallKind::Features),
            f.remote.call_count(CallKind::GcCreate),
            f.remote.call_count(CallKind::GcMarks),
            f.remote.call_count(CallKind::GcSeal),
            f.remote.call_count(CallKind::GcStatus),
            f.remote.call_count(CallKind::GcCandidates),
        ],
        "mismatches make no remote request"
    );

    let report = match w.gc_declare_retry_if_current(pending).unwrap() {
        GcInspection::Done(report) => report,
        other => panic!("expected retry report, got {other:?}"),
    };
    assert_eq!(report.manifest, manifest);
    assert_eq!(report.request_id, request_id);
    assert_eq!(lost.creates().len(), before + 1);
    let settled = lost.creates().len();
    assert!(matches!(
        w.gc_declare_retry(&manifest, &request_id),
        Err(SsyncError::Conflict(_))
    ));
    assert_eq!(lost.creates().len(), settled, "absent freeze sends nothing");
}

/// Two callers racing the same displayed pair serialize around comparison
/// and dispatch; exactly one can settle it, and neither can mint another id.
#[test]
fn gc_retry_pair_race_dispatches_only_one_resume() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let w = open_store(&f, &lost, "writer");
    f.append(vec![file(1, 0, "a.bin", f.info(b"kept bytes", None))]);
    w.sync_now().unwrap();
    lost.arm_create();
    assert!(matches!(w.gc_declare(), Err(SsyncError::Network(_))));
    let pending = w.gc_declare_pending().unwrap().unwrap();
    let other = pending.clone();
    let a = w.clone();
    let b = w.clone();
    let ta = std::thread::spawn(move || a.gc_declare_retry_if_current(pending));
    let tb = std::thread::spawn(move || b.gc_declare_retry_if_current(other));
    let results = [ta.join().unwrap(), tb.join().unwrap()];
    assert_eq!(
        results
            .iter()
            .filter(|r| matches!(r, Ok(GcInspection::Done(_))))
            .count(),
        1
    );
    assert_eq!(
        results
            .iter()
            .filter(|r| matches!(r, Err(SsyncError::Conflict(_))))
            .count(),
        1
    );
    let creates = lost.creates();
    assert_eq!(creates.len(), 2, "one lost attempt plus one exact replay");
    assert_eq!(
        creates[0], creates[1],
        "resume repeats the existing request"
    );
}

/// A seal reply lost after the plan sealed leaves the journal unsealed but
/// the plan sealed: the resume must neither re-create nor resend marks
/// (marks after the seal are refused) — it verifies the sealed plan against
/// the frozen identity and fetches the same report.
#[test]
fn declaration_resume_after_lost_seal_reads_the_sealed_plan() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let w = open_store(&f, &lost, "writer");
    f.append(vec![file(1, 0, "a.bin", f.info(b"kept bytes", Some(JPEG)))]);
    w.sync_now().unwrap();
    let abandoned = abandoned_blob(&f);
    let live = live_ids(&f, "writer");
    assert_eq!(live.len(), 2);

    lost.arm_seal();
    assert!(matches!(w.gc_declare(), Err(SsyncError::Network(_))));
    assert_eq!(lost.creates().len(), 1);
    assert_eq!(lost.marks().len(), 2);
    assert_eq!(lost.seals().len(), 1);
    let seals = lost.seals();
    drop(w);

    // The resume: same plan, no marks after the seal, no second seal.
    let w = reopen_store(&f, lost.clone(), "writer");
    let report = match w.gc_declare().unwrap() {
        GcInspection::Done(report) => report,
        other => panic!("expected a report, got {other:?}"),
    };
    assert_eq!(lost.creates().len(), 1, "no create after the seal");
    assert_eq!(lost.marks().len(), 2, "no marks after the seal");
    assert_eq!(lost.seals(), seals, "no second seal");
    assert_eq!(lost.marks(), live);
    assert_eq!(report.declared_ids, 2);
    assert_eq!(report.candidate_count, 1);
    assert_eq!(report.candidates[0].id, hex::encode(abandoned));
}

/// The journal is bound to the vault's own key, and it exists before the
/// first byte is on the wire. A journal that no longer authenticates —
/// another vault's file, or damaged bytes — fails closed: an error that
/// sends nothing, never a reset that would hide a lost declaration.
#[test]
fn declaration_journal_fails_closed_when_it_does_not_authenticate() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let w = open_store(&f, &lost, "writer");
    f.append(vec![file(1, 0, "a.bin", f.info(b"kept bytes", None))]);
    w.sync_now().unwrap();

    lost.arm_create();
    assert!(matches!(w.gc_declare(), Err(SsyncError::Network(_))));
    drop(w);
    let journal = std::fs::read_dir(f.tmp.path().join("writer/data"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("gc-declare-scoped-")
                && p.extension().is_some_and(|s| s == "db")
        })
        .unwrap();
    assert!(
        journal.is_file(),
        "the frozen journal exists before any send"
    );
    std::fs::write(&journal, [0x42u8; 16384]).unwrap();

    let w = reopen_store(&f, lost.clone(), "writer");
    let err = w.gc_declare().unwrap_err();
    assert!(matches!(err, SsyncError::Conflict(_)), "{err:?}");
    assert_eq!(lost.creates().len(), 1, "fail closed sends nothing");
}
