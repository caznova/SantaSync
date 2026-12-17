//! GC declaration and exact discard versus a *real* background-sync scope
//! change: `sync_now` on another thread publishes a new vault header (which
//! moves the GC journal scope) while a declaration or discard sits at a named
//! latch between its validation and its action. Every wait is a bounded
//! channel handshake on a cut point in the production path; no sleep and no
//! daemon queue decides the interleaving.
use super::*;
use ssync_net::{
    BlobId, CallKind, GcCandidatesPage, GcMode, GcPlanStarted, GcStatus, LogPage, MemoryRemote,
    PutOutcome, RecordId, StorageFeatures,
};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

const BOUND: Duration = Duration::from_secs(10);

type Hook = (PathBuf, &'static str, Box<dyn FnOnce() + Send>);
static HOOKS: Mutex<Vec<Hook>> = Mutex::new(Vec::new());

/// Production cut point: runs (once) the hook armed for this journal's data
/// directory and this point. Unarmed points cost one uncontended lock.
pub(crate) fn cut(journal: &Path, point: &str) {
    let dir = journal.parent().map(Path::to_path_buf);
    let hook = {
        let mut hooks = HOOKS.lock().unwrap_or_else(|e| e.into_inner());
        hooks
            .iter()
            .position(|(d, p, _)| Some(d) == dir.as_ref() && *p == point)
            .map(|i| hooks.remove(i).2)
    };
    if let Some(hook) = hook {
        hook();
    }
}

/// Arm `point` for `dir`: the caller thread signals `reached` there and
/// blocks until `release` is sent (or dropped).
pub(crate) fn latch(dir: &Path, point: &'static str) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (reached_tx, reached) = mpsc::channel();
    let (release, release_rx) = mpsc::channel::<()>();
    HOOKS.lock().unwrap().push((
        dir.to_path_buf(),
        point,
        Box::new(move || {
            reached_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(BOUND);
        }),
    ));
    (reached, release)
}

/// The peer: a memory server whose GC create can be refused (a lost send that
/// leaves the frozen identity pending) or stalled before the server sees it.
/// Every create records the vault etag it carried.
type Stall = Arc<Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>>;
#[derive(Clone)]
struct Peer {
    mem: MemoryRemote,
    fail_create: Arc<AtomicBool>,
    stall_create: Stall,
    creates: Arc<Mutex<Vec<String>>>,
}
impl Peer {
    fn new(mem: MemoryRemote) -> Self {
        Self {
            mem,
            fail_create: Default::default(),
            stall_create: Default::default(),
            creates: Default::default(),
        }
    }
    fn stall_next_create(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (reached_tx, reached) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        *self.stall_create.lock().unwrap() = Some((reached_tx, release_rx));
        (reached, release)
    }
}
impl Remote for Peer {
    fn stats(&self) -> RemoteResult<ssync_net::ServerStats> {
        self.mem.stats()
    }
    fn put_blob(&self, id: &BlobId, bytes: &[u8]) -> RemoteResult<PutOutcome> {
        self.mem.put_blob(id, bytes)
    }
    fn get_blob(&self, id: &BlobId) -> RemoteResult<Vec<u8>> {
        self.mem.get_blob(id)
    }
    fn has_blob(&self, id: &BlobId) -> RemoteResult<bool> {
        self.mem.has_blob(id)
    }
    fn missing_blobs(&self, ids: &[BlobId]) -> RemoteResult<Vec<BlobId>> {
        self.mem.missing_blobs(ids)
    }
    fn get_vault(&self) -> RemoteResult<Option<ssync_net::VaultHeader>> {
        self.mem.get_vault()
    }
    fn create_vault(&self, bytes: &[u8]) -> RemoteResult<()> {
        self.mem.create_vault(bytes)
    }
    fn replace_vault(&self, bytes: &[u8], if_match_etag: &str) -> RemoteResult<()> {
        self.mem.replace_vault(bytes, if_match_etag)
    }
    fn append_log(&self, id: &RecordId, payload: &[u8], head: Option<u64>) -> RemoteResult<u64> {
        self.mem.append_log(id, payload, head)
    }
    fn read_log(&self, after: u64, limit: u32, max_bytes: u64) -> RemoteResult<LogPage> {
        self.mem.read_log(after, limit, max_bytes)
    }
    fn log_head(&self) -> RemoteResult<u64> {
        self.mem.log_head()
    }
    fn wait_log(&self, after: u64, timeout_s: u32) -> RemoteResult<u64> {
        self.mem.wait_log(after, timeout_s)
    }
    fn storage_features(&self) -> RemoteResult<StorageFeatures> {
        self.mem.storage_features()
    }
    fn gc_create_plan(
        &self,
        request_id: &str,
        head: u64,
        vault_etag: &str,
        coverage: &str,
    ) -> RemoteResult<GcPlanStarted> {
        self.creates.lock().unwrap().push(vault_etag.to_owned());
        if self.fail_create.swap(false, Ordering::SeqCst) {
            return Err(RemoteError::Network("lost create".into()));
        }
        let stall = self.stall_create.lock().unwrap().take();
        if let Some((reached, release)) = stall {
            reached.send(()).unwrap();
            let _ = release.recv_timeout(BOUND);
        }
        self.mem
            .gc_create_plan(request_id, head, vault_etag, coverage)
    }
    fn gc_put_marks(&self, plan: &str, page: u64, ids: &[BlobId]) -> RemoteResult<()> {
        self.mem.gc_put_marks(plan, page, ids)
    }
    fn gc_seal_plan(
        &self,
        plan: &str,
        pages: u64,
        ids: u64,
        digest_hex: &str,
    ) -> RemoteResult<GcStatus> {
        self.mem.gc_seal_plan(plan, pages, ids, digest_hex)
    }
    fn gc_plan_status(&self, plan: &str) -> RemoteResult<GcStatus> {
        self.mem.gc_plan_status(plan)
    }
    fn gc_candidates(
        &self,
        plan: &str,
        after: Option<&str>,
        limit: u32,
    ) -> RemoteResult<GcCandidatesPage> {
        self.mem.gc_candidates(plan, after, limit)
    }
}

struct Setup {
    _tmp: tempfile::TempDir,
    mem: MemoryRemote,
    peer: Peer,
    v: Vault,
    data: PathBuf,
}
const PASSWORD: &str = "pass phrase";

fn setup() -> Setup {
    let tmp = tempfile::tempdir().unwrap();
    let mem = MemoryRemote::new();
    mem.set_storage_features(Some(StorageFeatures {
        checkpoint: false,
        max_checkpoint_bytes: None,
        gc: Some(GcMode::Plan),
    }));
    let peer = Peer::new(mem.clone());
    let v = Vault::open_with_remote(
        tmp.path().join("data").display().to_string(),
        tmp.path().join("cache").display().to_string(),
        Box::new(peer.clone()),
    )
    .unwrap();
    v.create_vault("memory".into(), "token".into(), "d".into(), PASSWORD.into())
        .unwrap();
    v.sync_now().unwrap();
    let data = journal(&v).parent().unwrap().to_path_buf();
    Setup {
        _tmp: tmp,
        mem,
        peer,
        v,
        data,
    }
}

/// The current configuration's journal path (it names the scope).
fn journal(v: &Vault) -> PathBuf {
    v.gc_journal_for_test().unwrap().0
}

/// Every GC journal file (and sidecar) in the data directory, byte for byte.
fn journals(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("gc-declare")
        })
        .map(|p| {
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                fs::read(&p).unwrap(),
            )
        })
        .collect()
}

fn gc_calls(mem: &MemoryRemote) -> [usize; 5] {
    use CallKind::*;
    [GcCreate, GcMarks, GcSeal, GcStatus, GcCandidates].map(|k| mem.call_count(k))
}

/// The actual scope change: another valid header for this vault is published
/// server-side and a real `sync_now` (the background sync entry) installs it.
/// Returns the new journal path; it must differ from the old one.
fn background_header_change(s: &Setup, old: &Path) -> PathBuf {
    let current = s.mem.get_vault().unwrap().unwrap();
    let changed = VaultHeader::from_json(&current.bytes)
        .unwrap()
        .change_password(PASSWORD, "changed phrase")
        .unwrap()
        .to_json()
        .unwrap();
    s.mem.replace_vault(&changed, &current.etag).unwrap();
    let v = s.v.clone();
    let sync = std::thread::spawn(move || v.sync_now());
    sync.join().unwrap().unwrap();
    let new = journal(&s.v);
    assert_ne!(new, old, "the sync moved the GC scope");
    new
}

/// Neither the vault (shell) mutex nor the writer lane is held by the caller
/// parked at a latch or a stalled peer.
fn vault_locks_free(v: &Vault) {
    assert!(v.inner.try_lock().is_ok(), "vault mutex held");
    assert!(v.lane.try_lock().is_ok(), "writer lane held");
}

/// A fresh declaration validated under scope A, then a background sync moves
/// the scope to B before the freeze: nothing may be frozen into either
/// journal, no journal file may appear, and nothing is sent.
fn fresh_declare_vs_sync_at(point: &'static str) {
    let s = setup();
    let a = journal(&s.v);
    let disk = journals(&s.data);
    let calls = gc_calls(&s.mem);
    let (reached, release) = latch(&s.data, point);
    let v = s.v.clone();
    let declare = std::thread::spawn(move || v.gc_declare());
    reached
        .recv_timeout(BOUND)
        .expect("declaration reached the latch");
    vault_locks_free(&s.v);
    let b = background_header_change(&s, &a);
    release.send(()).unwrap();
    let result = declare.join().unwrap();
    assert!(
        matches!(result, Err(SsyncError::Conflict(_) | SsyncError::Cancelled)),
        "{point}: a scope change before the freeze fails closed: {result:?}"
    );
    assert_eq!(
        journals(&s.data),
        disk,
        "{point}: no journal write in A or B"
    );
    assert!(!a.exists() && !b.exists(), "{point}: no journal created");
    assert_eq!(gc_calls(&s.mem), calls, "{point}: nothing sent");
    assert!(s.peer.creates.lock().unwrap().is_empty());
    assert_eq!(s.v.gc_declare_pending().unwrap(), None);
    // The vault is not wedged: a declaration under B now completes, and its
    // create carries B's header.
    assert!(matches!(s.v.gc_declare(), Ok(GcInspection::Done(_))));
    let etag = blake3::hash(&s.mem.get_vault().unwrap().unwrap().bytes)
        .to_hex()
        .to_string();
    assert_eq!(*s.peer.creates.lock().unwrap(), vec![etag]);
}

#[test]
fn fresh_declare_validated_then_sync_moves_scope() {
    fresh_declare_vs_sync_at("declare-validated");
}

#[test]
fn fresh_declare_freeze_entry_then_sync_moves_scope() {
    fresh_declare_vs_sync_at("freeze-action");
}

/// The create of a fresh declaration stalls at the peer. No vault lock is
/// held across the stall (a real sync completes during it). After the scope
/// moved, nothing further is recorded or sent for the old declaration, and
/// the new scope's journal is never written.
#[test]
fn stalled_create_holds_no_vault_lock_and_fences_scope_change() {
    let s = setup();
    let a = journal(&s.v);
    let (reached, release) = s.peer.stall_next_create();
    let v = s.v.clone();
    let declare = std::thread::spawn(move || v.gc_declare());
    reached
        .recv_timeout(BOUND)
        .expect("create reached the peer");
    vault_locks_free(&s.v);
    let frozen = journals(&s.data);
    assert_eq!(frozen.len(), 1, "identity committed before the send");
    let b = background_header_change(&s, &a);
    release.send(()).unwrap();
    let result = declare.join().unwrap();
    assert!(
        matches!(result, Err(SsyncError::Conflict(ref m)) if m.contains("header")),
        "{result:?}"
    );
    assert_eq!(journals(&s.data), frozen, "no plan recorded, B untouched");
    assert!(!b.exists());
    assert_eq!(
        gc_calls(&s.mem),
        [1, 0, 0, 0, 0],
        "only the in-flight create"
    );
    assert_eq!(s.peer.creates.lock().unwrap().len(), 1);
    assert_eq!(
        s.v.gc_declare_pending().unwrap(),
        None,
        "B has nothing pending"
    );
}

/// Freeze a pending declaration under the current scope (its create is lost).
fn pending(s: &Setup) -> GcPendingSnapshot {
    s.peer.fail_create.store(true, Ordering::SeqCst);
    assert!(matches!(s.v.gc_declare(), Err(SsyncError::Network(_))));
    s.v.gc_declare_pending().unwrap().unwrap()
}

/// Exact discard parked between its validation (or its session re-check) and
/// the delete, while a background sync moves the scope. The discard holds the
/// writer lane across that window, so the header publication is serialized
/// after it: the discard removes exactly the compared record, the new scope's
/// journal is never created, and nothing is sent.
fn discard_vs_sync_at(point: &'static str) {
    let s = setup();
    let a = journal(&s.v);
    let snapshot = pending(&s);
    let calls = gc_calls(&s.mem);
    let creates = s.peer.creates.lock().unwrap().len();
    let (reached, release) = latch(&s.data, point);
    let v = s.v.clone();
    let expected = snapshot.clone();
    let discard = std::thread::spawn(move || v.gc_declare_discard_if_current(expected));
    reached
        .recv_timeout(BOUND)
        .expect("discard reached the latch");
    // At "discard-action" the session guard is (by design) held over the
    // bounded local delete only; no peer call happens on this path.
    if point == "discard-validated" {
        assert!(s.v.inner.try_lock().is_ok(), "vault mutex free at {point}");
    }
    assert!(
        s.v.lane.try_lock().is_err(),
        "{point}: the writer lane fences header publication"
    );
    // A real sync now races the parked discard: it fetches the new header and
    // queues on the lane.
    let current = s.mem.get_vault().unwrap().unwrap();
    let changed = VaultHeader::from_json(&current.bytes)
        .unwrap()
        .change_password(PASSWORD, "changed phrase")
        .unwrap()
        .to_json()
        .unwrap();
    s.mem.replace_vault(&changed, &current.etag).unwrap();
    let v = s.v.clone();
    let sync = std::thread::spawn(move || v.sync_now());
    release.send(()).unwrap();
    assert_eq!(discard.join().unwrap(), Ok(()), "{point}");
    sync.join().unwrap().unwrap();
    let b = journal(&s.v);
    assert_ne!(a, b);
    assert!(!b.exists(), "{point}: nothing written under the new scope");
    assert_eq!(journals(&s.data).len(), 1, "{point}: only A's journal");
    assert_eq!(gc_calls(&s.mem), calls, "{point}: nothing sent");
    assert_eq!(s.peer.creates.lock().unwrap().len(), creates);
    assert_eq!(s.v.gc_declare_pending().unwrap(), None);
    // The old snapshot is stale now in every dimension: no further change.
    let disk = journals(&s.data);
    assert!(matches!(
        s.v.gc_declare_discard_if_current(snapshot),
        Err(SsyncError::Conflict(_))
    ));
    assert_eq!(journals(&s.data), disk);
}

#[test]
fn exact_discard_validated_vs_sync_scope_change() {
    discard_vs_sync_at("discard-validated");
}

#[test]
fn exact_discard_action_vs_sync_scope_change() {
    discard_vs_sync_at("discard-action");
}

/// Scope change completes first: the exact discard of A's record is refused
/// and neither A's nor B's journal changes.
#[test]
fn exact_discard_after_sync_scope_change_touches_nothing() {
    let s = setup();
    let a = journal(&s.v);
    let snapshot = pending(&s);
    let before = journals(&s.data);
    let calls = gc_calls(&s.mem);
    let b = background_header_change(&s, &a);
    assert!(matches!(
        s.v.gc_declare_discard_if_current(snapshot),
        Err(SsyncError::Conflict(_))
    ));
    assert_eq!(journals(&s.data), before);
    assert!(!b.exists());
    assert_eq!(gc_calls(&s.mem), calls);
}
