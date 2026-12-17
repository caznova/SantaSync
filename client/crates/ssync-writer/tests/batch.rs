//! Opt-in small-file batch upload: fewer requests, identical durability and restore.
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

#[allow(dead_code, reason = "shared helpers used by other test binaries")]
mod support;
use ssync_format::{Hash, Id, blob::WRITER_CHUNK_SIZE, open_record, record::op};
use ssync_net::*;
use ssync_writer::{Error, ImportOptions};
use support::*;
use tempfile::tempdir;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Peer {
    Batching,
    /// Plain v1: `batch_blobs` is not advertised.
    Unadvertised,
    /// Advertised, but the route answers `NotFound`.
    Refusing,
    /// The batch is stored, the reply is lost.
    LostReply,
    /// Only the first `n` frames are stored, then the reply is lost. With `false` every
    /// later PUT fails too, so the run ends before any file append.
    PartialLost(usize, bool),
    /// A reply whose counts do not cover the frames.
    BadCounts,
    /// The batch is refused, and so is every later PUT.
    Broken,
    /// The first `n` batches are refused with this code and delay; PUTs always succeed.
    BatchLimited(&'static str, Duration, usize),
    /// Stock reference: no batch; the first `n` PUTs are refused like `BatchLimited`.
    PutLimited(&'static str, Duration, usize),
}

fn limited(code: &str, delay: Duration) -> RemoteError {
    RemoteError::RateLimited {
        code: code.into(),
        retry_after: Some(delay),
    }
}

struct Gate {
    r: MemoryRemote,
    peer: Peer,
    batches: Mutex<Vec<Vec<Hash>>>,
    puts: AtomicUsize,
    refused: AtomicUsize,
    /// Runs once while the first batch request is in flight.
    during_batch: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}
impl Gate {
    fn new(r: MemoryRemote, peer: Peer) -> Self {
        Self {
            r,
            peer,
            batches: Mutex::default(),
            puts: 0.into(),
            refused: 0.into(),
            during_batch: Mutex::default(),
        }
    }
}
impl ssync_writer::SingleAttemptRemote for Gate {}
impl Remote for Gate {
    fn stats(&self) -> RemoteResult<ServerStats> {
        let mut stats = self.r.stats()?;
        if matches!(self.peer, Peer::Unadvertised | Peer::PutLimited(..)) {
            stats.capabilities.retain(|c| c != "batch_blobs");
        }
        Ok(stats)
    }
    fn put_blobs_batch(&self, blobs: &[(Hash, &[u8])]) -> RemoteResult<BatchPutResult> {
        assert!(
            !matches!(self.peer, Peer::Unadvertised | Peer::PutLimited(..)),
            "batch sent to a v1 peer"
        );
        assert!(blobs.len() <= MAX_BATCH_UPLOAD_BLOBS);
        assert!(blobs.iter().all(|(_, b)| b.len() < 64 * 1024));
        self.batches
            .lock()
            .unwrap()
            .push(blobs.iter().map(|b| b.0).collect());
        if let Some(f) = self.during_batch.lock().unwrap().take() {
            f();
        }
        match self.peer {
            Peer::Refusing => Err(RemoteError::NotFound),
            Peer::Broken => Err(RemoteError::InsufficientStorage),
            Peer::BatchLimited(code, delay, n)
                if self.refused.fetch_add(1, Ordering::SeqCst) < n =>
            {
                Err(limited(code, delay))
            }
            Peer::LostReply => {
                self.r.put_blobs_batch(blobs)?;
                Err(RemoteError::Network("lost response".into()))
            }
            Peer::PartialLost(n, _) => {
                let landed = &blobs[..n.min(blobs.len())];
                if !landed.is_empty() {
                    self.r.put_blobs_batch(landed)?;
                }
                Err(RemoteError::Network("lost response".into()))
            }
            Peer::BadCounts => Ok(BatchPutResult {
                created: 0,
                existing: 0,
                bytes_stored: 0,
            }),
            _ => self.r.put_blobs_batch(blobs),
        }
    }
    fn put_blob(&self, id: &Hash, b: &[u8]) -> RemoteResult<PutOutcome> {
        self.puts.fetch_add(1, Ordering::SeqCst);
        match self.peer {
            Peer::Broken => return Err(RemoteError::InsufficientStorage),
            Peer::PartialLost(_, false) => return Err(RemoteError::Network("offline".into())),
            Peer::PutLimited(code, delay, n) if self.refused.fetch_add(1, Ordering::SeqCst) < n => {
                return Err(limited(code, delay));
            }
            _ => {}
        }
        self.r.put_blob(id, b)
    }
    fn get_blob(&self, id: &Hash) -> RemoteResult<Vec<u8>> {
        self.r.get_blob(id)
    }
    fn has_blob(&self, id: &Hash) -> RemoteResult<bool> {
        self.r.has_blob(id)
    }
    fn missing_blobs(&self, ids: &[Hash]) -> RemoteResult<Vec<Hash>> {
        self.r.missing_blobs(ids)
    }
    fn get_vault(&self) -> RemoteResult<Option<ssync_net::VaultHeader>> {
        self.r.get_vault()
    }
    fn create_vault(&self, b: &[u8]) -> RemoteResult<()> {
        self.r.create_vault(b)
    }
    fn replace_vault(&self, b: &[u8], etag: &str) -> RemoteResult<()> {
        self.r.replace_vault(b, etag)
    }
    /// Every blob a record names must already be durable when it is appended.
    fn append_log(&self, id: &Id, b: &[u8], head: Option<u64>) -> RemoteResult<u64> {
        let fx = fixture();
        let key = fx
            .header
            .open_with_recovery_key(&fx.recovery)
            .unwrap()
            .log_key();
        let record = open_record(&key, fx.header.vault_id(), id, b).unwrap();
        for op in record.ops {
            let Some(op::Kind::Put(p)) = op.kind else {
                continue;
            };
            if let Some(f) = p.file {
                for i in 0..f.chunk_id_count() {
                    let id = f.chunk_id(i as u64).unwrap();
                    assert!(self.r.has_blob(&id).unwrap(), "append before blob");
                }
            }
        }
        self.r.append_log(id, b, head)
    }
    fn read_log(&self, after: u64, limit: u32, max: u64) -> RemoteResult<LogPage> {
        self.r.read_log(after, limit, max)
    }
    fn log_head(&self) -> RemoteResult<u64> {
        self.r.log_head()
    }
    fn wait_log(&self, after: u64, timeout_s: u32) -> RemoteResult<u64> {
        self.r.wait_log(after, timeout_s)
    }
}

fn opts() -> ImportOptions {
    ImportOptions {
        thumbnails: false,
        ..Default::default()
    }
}

fn batched() -> ImportOptions {
    ImportOptions {
        batch_small: true,
        ..opts()
    }
}

/// 128 small single-chunk files, one empty file and one multi-chunk file.
fn tree(root: &Path) -> BTreeMap<PathBuf, Item> {
    let mut files = Vec::new();
    for i in 0..128u32 {
        let len = 1 + (i as usize * 389) % 4000;
        let data: Vec<u8> = (0..len)
            .map(|n| (n as u32 ^ i.wrapping_mul(97)) as u8)
            .collect();
        files.push((format!("d{}/f{i:03}.bin", i % 4), data));
    }
    files.push(("empty".into(), Vec::new()));
    let big: Vec<u8> = (0..WRITER_CHUNK_SIZE as usize * 2 + 17)
        .map(|n| (n % 251) as u8)
        .collect();
    files.push(("big.bin".into(), big));
    let mut want = BTreeMap::new();
    for (name, data) in &files {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, data).unwrap();
        want.insert(PathBuf::from("/").join(name), Item::File(data.clone()));
    }
    for d in 0..4 {
        want.insert(PathBuf::from(format!("/d{d}")), Item::Dir);
    }
    want
}

struct Run {
    gate: Gate,
    result: ssync_writer::Result<ssync_writer::ImportReport>,
}
fn run(src: &Path, peer: Peer, options: &ImportOptions) -> Run {
    let gate = Gate::new(server(), peer);
    let state = tempdir().unwrap();
    let result = writer(&gate).import(src, state.path(), options, |_| {});
    Run { gate, result }
}

fn assert_restores(r: &Run, want: &BTreeMap<PathBuf, Item>) {
    let report = r.result.as_ref().unwrap();
    assert!(report.is_success(), "{:?}", report.failed);
    assert_eq!(report.imported_files, 130);
    assert_eq!(&snapshot(&r.gate.r), want, "byte-exact restore");
}

/// No request names two blobs of one file (FORMAT §1).
fn assert_unlinked(r: &Run) {
    let mut owner = std::collections::HashMap::new();
    for (_, rec) in records(&r.gate.r) {
        for op in rec.ops {
            if let Some(op::Kind::Put(p)) = op.kind
                && let Some(f) = p.file
            {
                for i in 0..f.chunk_id_count() {
                    owner.insert(f.chunk_id(i as u64).unwrap(), p.id.clone());
                }
            }
        }
    }
    for batch in r.gate.batches.lock().unwrap().iter() {
        let mut files = HashSet::new();
        for id in batch {
            let file = owner.get(id).expect("batched blob is referenced");
            assert!(
                files.insert(file.clone()),
                "two blobs of one file in a batch"
            );
        }
    }
}

#[test]
fn batch_small_cuts_requests_and_restores_byte_exact() {
    let src = tempdir().unwrap();
    let want = tree(src.path());
    let plain = run(src.path(), Peer::Batching, &opts());
    let fast = run(src.path(), Peer::Batching, &batched());
    assert_restores(&plain, &want);
    assert_restores(&fast, &want);
    assert_unlinked(&fast);
    let (p, f) = (&plain.gate, &fast.gate);
    let batches = f.batches.lock().unwrap().len();
    let batched_blobs: usize = f.batches.lock().unwrap().iter().map(Vec::len).sum();
    eprintln!(
        "plain: put={} batch=0 append={}; batched: put={} batch={batches} blobs={batched_blobs} append={}",
        p.r.call_count(CallKind::PutBlob),
        p.r.call_count(CallKind::AppendLog),
        f.r.call_count(CallKind::PutBlob),
        f.r.call_count(CallKind::AppendLog),
    );
    // Default is off: the plain run never batches even though it is advertised.
    assert!(p.batches.lock().unwrap().is_empty());
    // 128 single-chunk files move into batches; the empty file has no chunk; big.bin's 3 don't.
    assert_eq!(p.r.call_count(CallKind::PutBlob), 131);
    assert_eq!(f.r.call_count(CallKind::PutBlob), 3);
    assert_eq!(batched_blobs, 128);
    assert!(batches <= 4, "{batches}");
    // Same records: batching changes no append.
    assert_eq!(
        p.r.call_count(CallKind::AppendLog),
        f.r.call_count(CallKind::AppendLog)
    );
    assert_eq!(p.r.blob_ids().len(), f.r.blob_ids().len());
}

#[test]
fn batch_small_falls_back_on_unsupported_or_failed_batches() {
    let src = tempdir().unwrap();
    let want = tree(src.path());
    let plain_appends = {
        let r = run(src.path(), Peer::Batching, &opts());
        r.gate.r.call_count(CallKind::AppendLog)
    };
    for peer in [
        Peer::Unadvertised,
        Peer::Refusing,
        Peer::LostReply,
        Peer::BadCounts,
    ] {
        let r = run(src.path(), peer, &batched());
        assert_restores(&r, &want);
        let batches = r.gate.batches.lock().unwrap().len();
        // One failed attempt disables batching for the rest of the run.
        assert_eq!(batches, usize::from(peer != Peer::Unadvertised));
        assert_eq!(r.gate.puts.load(Ordering::SeqCst), 131);
        // No append is replayed or added by the fallback.
        assert_eq!(r.gate.r.call_count(CallKind::AppendLog), plain_appends);
        assert_unlinked(&r);
    }
}

#[test]
fn batch_small_failure_publishes_nothing_and_resumes() {
    let src = tempdir().unwrap();
    let want = tree(src.path());
    let state = tempdir().unwrap();
    let broken = Gate::new(server(), Peer::Broken);
    let err = writer(&broken)
        .import(src.path(), state.path(), &batched(), |_| {})
        .unwrap_err();
    assert!(
        matches!(err, Error::Remote(RemoteError::InsufficientStorage)),
        "{err:?}"
    );
    // Folders may be published first; no file record without durable blobs.
    assert!(broken.r.blob_ids().is_empty());
    assert!(
        snapshot(&broken.r)
            .values()
            .all(|item| matches!(item, Item::Dir))
    );
    // The same state directory then finishes on a healthy peer of the same vault.
    let healed = Gate::new(broken.r, Peer::Batching);
    let report = writer(&healed)
        .import(src.path(), state.path(), &batched(), |_| {})
        .unwrap();
    assert!(report.is_success(), "{:?}", report.failed);
    assert_eq!(snapshot(&healed.r), want);
    assert_unlinked(&Run {
        gate: healed,
        result: Ok(report),
    });
}

#[test]
fn batch_small_rerun_is_unchanged_without_uploads() {
    let src = tempdir().unwrap();
    let want = tree(src.path());
    let gate = Gate::new(server(), Peer::Batching);
    let state = tempdir().unwrap();
    let w = writer(&gate);
    w.import(src.path(), state.path(), &batched(), |_| {})
        .unwrap();
    let (puts, batches, appends) = (
        gate.r.call_count(CallKind::PutBlob),
        gate.r.call_count(CallKind::BatchPut),
        gate.r.call_count(CallKind::AppendLog),
    );
    let again = w
        .import(src.path(), state.path(), &batched(), |_| {})
        .unwrap();
    assert_eq!(again.unchanged_files, 130);
    assert_eq!(gate.r.call_count(CallKind::PutBlob), puts);
    assert_eq!(gate.r.call_count(CallKind::BatchPut), batches);
    assert_eq!(gate.r.call_count(CallKind::AppendLog), appends);
    assert_eq!(snapshot(&gate.r), want);
}

/// Small single-chunk files only, so every blob is deferred into a batch.
fn small_tree(root: &Path) -> BTreeMap<PathBuf, Item> {
    let mut want = BTreeMap::new();
    for i in 0..8u8 {
        let data = vec![i; 100 + usize::from(i)];
        std::fs::write(root.join(format!("s{i}")), &data).unwrap();
        want.insert(PathBuf::from(format!("/s{i}")), Item::File(data));
    }
    want
}

fn refused(r: &Run) -> (String, Duration) {
    match &r.result {
        Err(Error::Remote(RemoteError::RateLimited {
            code,
            retry_after: Some(delay),
        })) => (code.clone(), *delay),
        other => panic!("expected the original refusal, got {other:?}"),
    }
}

/// Nothing a refused run leaves behind may be a file: no blob, no PUT, no file append.
fn assert_nothing_published(r: &Run) {
    assert_eq!(r.gate.puts.load(Ordering::SeqCst), 0, "fallback PUT");
    assert!(r.gate.r.blob_ids().is_empty());
    assert!(
        snapshot(&r.gate.r)
            .values()
            .all(|item| matches!(item, Item::Dir)),
        "file appended after a refusal"
    );
}

/// A rate refusal is an answer about this endpoint and credential, not about the batch
/// route: a single PUT that would succeed must not mask it. Ordinary `rate_limited` is
/// never retried and an `upload_busy` delay beyond the wait limit ends the run, exactly
/// as for an individual PUT, with the server's own code and delay.
#[test]
fn batch_rate_refusal_is_reported_not_masked_by_fallback() {
    let src = tempdir().unwrap();
    small_tree(src.path());
    for (code, delay, attempts) in [
        ("rate_limited", Duration::from_millis(10), 1),
        ("rate_limited", Duration::from_secs(60), 1),
        ("upload_busy", Duration::from_secs(60), 1),
        // Short busy is retried like a PUT, then exhausted.
        ("upload_busy", Duration::from_millis(10), 3),
    ] {
        let r = run(
            src.path(),
            Peer::BatchLimited(code, delay, usize::MAX),
            &batched(),
        );
        assert_eq!(refused(&r), (code.to_owned(), delay), "{code} {delay:?}");
        assert_eq!(r.gate.batches.lock().unwrap().len(), attempts, "{code}");
        assert_nothing_published(&r);
        // Stock reference: the same refusal of a single PUT (one worker, so one request
        // is in flight when the refusal arrives, as for the one batch request).
        let serial = ImportOptions { jobs: 1, ..opts() };
        let stock = run(
            src.path(),
            Peer::PutLimited(code, delay, usize::MAX),
            &serial,
        );
        assert_eq!(refused(&stock), (code.to_owned(), delay), "stock {code}");
        let puts = stock.gate.puts.load(Ordering::SeqCst);
        if code == "upload_busy" {
            assert_eq!(puts, attempts, "stock {code}");
        } else {
            // Each file of the group is refused once and never retried.
            assert!((1..=8).contains(&puts), "stock {code}: {puts}");
        }
        assert!(stock.gate.r.blob_ids().is_empty());
    }
}

/// A short `upload_busy` is waited out and the same batch is sent again; no PUT.
#[test]
fn batch_short_busy_retries_the_batch_and_restores() {
    let src = tempdir().unwrap();
    let want = small_tree(src.path());
    for n in [1, 2] {
        let r = run(
            src.path(),
            Peer::BatchLimited("upload_busy", Duration::from_millis(30), n),
            &batched(),
        );
        let report = r.result.as_ref().unwrap();
        assert!(report.is_success(), "{:?}", report.failed);
        assert_eq!(snapshot(&r.gate.r), want, "byte-exact restore");
        assert_eq!(r.gate.puts.load(Ordering::SeqCst), 0);
        let batches = r.gate.batches.lock().unwrap();
        assert_eq!(batches.len(), n + 1);
        assert!(
            batches.windows(2).all(|w| w[0] == w[1]),
            "same frames resent"
        );
    }
}

/// Fresh reader: every authenticated record of the log, each file named once, decrypted.
fn restore(r: &MemoryRemote) -> (BTreeMap<PathBuf, Item>, HashSet<Hash>) {
    let mut out = BTreeMap::new();
    let mut referenced = HashSet::new();
    for (_, rec) in records(r) {
        for op in rec.ops {
            let Some(op::Kind::Put(p)) = op.kind else {
                panic!("not a put")
            };
            let f = p.file.expect("flat tree of files");
            for i in 0..f.chunk_id_count() {
                referenced.insert(f.chunk_id(i as u64).unwrap());
            }
            let path = PathBuf::from("/").join(&p.name);
            assert!(
                out.insert(path, Item::File(decrypt(r, &f))).is_none(),
                "file appended twice: {}",
                p.name
            );
        }
    }
    (out, referenced)
}

/// A source changes while its batch is in flight; the server stores only a prefix of the
/// frames and the reply is lost. Either the fallback PUTs cannot run (the run ends before
/// any append and a later run resumes from the same state) or they succeed (the changed
/// file is withheld from the append and picked up by the next run). In every case a fresh
/// reader restores the final bytes, every file is appended exactly once, landed blobs of
/// unchanged files are reused rather than re-sent, and the only unreferenced blob is the
/// changed file's superseded ciphertext.
#[test]
fn batch_partial_landing_lost_reply_and_source_change_resume_exactly() {
    for puts_ok in [false, true] {
        for landed in [0, 3, 8] {
            let case = format!("landed={landed} puts_ok={puts_ok}");
            let src = tempdir().unwrap();
            let mut want = small_tree(src.path());
            let changed = src.path().join("s3");
            let edit = vec![0xEE; 103];
            want.insert(PathBuf::from("/s3"), Item::File(edit.clone()));
            let state = tempdir().unwrap();

            let cut = Gate::new(server(), Peer::PartialLost(landed, puts_ok));
            *cut.during_batch.lock().unwrap() = Some(Box::new(move || {
                std::fs::write(&changed, &edit).unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(&changed)
                    .unwrap()
                    .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000))
                    .unwrap();
            }));
            let first = writer(&cut).import(src.path(), state.path(), &batched(), |_| {});
            let sent: Vec<Hash> = {
                let batches = cut.batches.lock().unwrap();
                assert_eq!(batches.len(), 1, "{case}: batching disabled after the loss");
                batches[0].clone()
            };
            assert_eq!(sent.len(), 8, "{case}");
            let at_cut: HashSet<Hash> = cut.r.blob_ids().into_iter().collect();
            if puts_ok {
                let report = first.unwrap();
                assert_eq!(report.imported_files, 7, "{case}");
                let failed: Vec<_> = report.failed.iter().collect();
                assert_eq!(failed.len(), 1, "{case}: {failed:?}");
                assert!(failed[0].path.ends_with("s3"), "{case}: {failed:?}");
                assert_eq!(failed[0].reason, "source changed before append", "{case}");
                assert_eq!(cut.puts.load(Ordering::SeqCst), 8, "{case}: fallback PUTs");
                assert_eq!(at_cut, sent.iter().copied().collect(), "{case}");
                assert_eq!(cut.r.call_count(CallKind::AppendLog), 1, "{case}");
            } else {
                assert!(
                    matches!(first, Err(Error::Remote(RemoteError::Network(_)))),
                    "{case}: {first:?}"
                );
                assert_eq!(
                    cut.puts.load(Ordering::SeqCst),
                    1,
                    "{case}: first PUT ends it"
                );
                assert_eq!(at_cut.len(), landed, "{case}: stored prefix");
                assert!(at_cut.iter().all(|id| sent.contains(id)), "{case}");
                // Nothing was proposed, so nothing can be replayed as a commit.
                assert_eq!(cut.r.call_count(CallKind::AppendLog), 0, "{case}");
                assert_eq!(cut.r.log_head().unwrap(), 0, "{case}");
                let pending: usize = writer_db(state.path())
                    .query_row("SELECT count(*) FROM pending", [], |r| r.get(0))
                    .unwrap();
                assert_eq!(pending, 0, "{case}: no pending record");
            }
            let appends_at_cut = cut.r.call_count(CallKind::AppendLog);

            let healed = Gate::new(cut.r, Peer::Batching);
            let w = writer(&healed);
            let report = w
                .import(src.path(), state.path(), &batched(), |_| {})
                .unwrap();
            assert!(report.is_success(), "{case}: {:?}", report.failed);
            assert_eq!(report.imported_files, if puts_ok { 1 } else { 8 }, "{case}");
            assert_eq!(
                report.unchanged_files,
                if puts_ok { 7 } else { 0 },
                "{case}"
            );
            assert_eq!(
                healed.r.call_count(CallKind::AppendLog),
                appends_at_cut + 1,
                "{case}: one committing append"
            );
            let (got, referenced) = restore(&healed.r);
            assert_eq!(got, want, "{case}: byte-exact restore");
            assert_eq!(referenced.len(), 8, "{case}");

            // Every blob that landed before the cut is either named by the log or is the
            // changed file's superseded ciphertext: at most one orphan, never a referenced
            // blob missing. It is certainly stored when all frames or the PUTs landed.
            let stored: HashSet<Hash> = healed.r.blob_ids().into_iter().collect();
            assert!(referenced.is_subset(&stored), "{case}: missing referenced");
            let orphans: HashSet<Hash> = stored.difference(&referenced).copied().collect();
            assert!(orphans.is_subset(&at_cut), "{case}: orphan made by resume");
            assert!(orphans.len() <= 1, "{case}: orphans {orphans:?}");
            if puts_ok || landed == 8 {
                assert_eq!(orphans.len(), 1, "{case}");
            }

            // Resume sends only what is not already durable: never a landed blob again.
            let resent: Vec<Hash> = healed.batches.lock().unwrap().concat();
            assert_eq!(healed.puts.load(Ordering::SeqCst), 0, "{case}");
            let resent_set: HashSet<Hash> = resent.iter().copied().collect();
            assert_eq!(resent_set.len(), resent.len(), "{case}: blob sent twice");
            let expected: HashSet<Hash> = referenced.difference(&at_cut).copied().collect();
            assert_eq!(resent_set, expected, "{case}: resume upload set");

            // A further run is a no-op: no upload, no append, same restore.
            let calls = |g: &Gate| {
                (
                    g.r.call_count(CallKind::AppendLog),
                    g.r.call_count(CallKind::PutBlob),
                    g.r.call_count(CallKind::BatchPut),
                )
            };
            let before = calls(&healed);
            let again = w
                .import(src.path(), state.path(), &batched(), |_| {})
                .unwrap();
            assert_eq!(again.unchanged_files, 8, "{case}");
            assert_eq!(calls(&healed), before, "{case}");
            assert_eq!(restore(&healed.r).0, want, "{case}");
        }
    }
}
