use super::*;
use crate::folder_sync::{FolderSyncEngine, Selection};
use std::{
    io::{BufRead, BufReader, Read},
    net::TcpListener,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

type Hook = (&'static str, Box<dyn FnOnce()>);
thread_local! { static HOOK: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) }; }
pub(crate) fn cut(point: &str) {
    if HOOK.with_borrow(|h| h.as_ref().is_some_and(|(p, _)| *p == point)) {
        (HOOK.take().unwrap().1)();
    }
}
fn at(point: &'static str, f: impl FnOnce() + 'static) {
    HOOK.set(Some((point, Box::new(f))));
}

use ssync_net::dial_fixture::{Stage, stall_next};

// The listener stays live across retirement and re-unlock: even a late TCP
// handshake (without an HTTP write) would be observable in its accept queue.
struct PendingDial {
    listener: TcpListener,
    entered: mpsc::Receiver<Option<std::net::SocketAddr>>,
    release: mpsc::Sender<()>,
    stage: Stage,
}
impl PendingDial {
    fn new(stage: Stage) -> (Self, String, impl FnOnce() + Send) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let url = match stage {
            Stage::Resolve => format!("http://localhost:{}", addr.port()),
            Stage::Connect => format!("http://{addr}"),
        };
        let (tx, entered) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        (
            Self {
                listener,
                entered,
                release,
                stage,
            },
            url,
            move || stall_next(stage, tx, gate),
        )
    }
    fn drained(&self, source: Option<std::net::SocketAddr>) {
        if let Some(addr) = source {
            TcpListener::bind(addr).expect("retired dial still owns its socket");
        }
        // Release the system lookup only *after* the session worker returned.
        // A late successful loopback address must never lead to a connection.
        if self.stage == Stage::Resolve {
            self.release.send(()).unwrap();
        }
        assert_eq!(
            self.entered.recv_timeout(LIMIT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        self.listener.set_nonblocking(true).unwrap();
        assert_eq!(
            self.listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

const LIMIT: Duration = Duration::from_secs(2);
const TOKEN: &str = "0123456789abcdef0123456789abcdef";

// The peer consumes headers but never starts its response. EOF (not merely a
// returned worker) proves that retirement reached the actual transport.
fn stall() -> (String, mpsc::Receiver<()>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    let peer = thread::spawn(move || {
        let mut sock = BufReader::new(listener.accept().unwrap().0);
        sock.get_ref().set_read_timeout(Some(3 * LIMIT)).unwrap();
        let mut length = 0;
        loop {
            let mut line = String::new();
            assert_ne!(sock.read_line(&mut line).unwrap(), 0);
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("Content-Length")
            {
                length = value.trim().parse::<usize>().unwrap();
            }
            if line == "\r\n" {
                break;
            }
        }
        sock.read_exact(&mut vec![0; length]).unwrap();
        tx.send(()).unwrap();
        assert_eq!(
            sock.read(&mut [0; 1]).unwrap(),
            0,
            "client left request socket open"
        );
    });
    (url, rx, peer)
}
fn elapsed(label: &str, start: Instant) {
    let actual = start.elapsed();
    eprintln!("{label}: {actual:?} < {LIMIT:?}");
    assert!(actual < LIMIT, "{label}: {actual:?}");
}
fn configured(tmp: &Path) -> (Vault, MemoryRemote, String) {
    let remote = MemoryRemote::new();
    let (h, _, rk) = VaultHeader::create("pw").unwrap();
    remote.create_vault(&h.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(
        tmp.join("data").display().to_string(),
        tmp.join("cache").display().to_string(),
        Box::new(remote.clone()),
    )
    .unwrap();
    v.configure("memory".into(), TOKEN.into(), "test".into())
        .unwrap();
    let key = rk.to_text().to_string();
    v.unlock_with_recovery_key(key.clone()).unwrap();
    (v, remote, key)
}
#[test]
fn lifecycle_interrupts_stalled_folder_refresh() {
    for action in ["lock", "close", "erase"] {
        let tmp = tempfile::tempdir().unwrap();
        let (v, remote, key) = configured(tmp.path());
        let src = tmp.path().join("source");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("sentinel"), b"not published").unwrap();
        let (url, entered, peer) = stall();
        v.unlocked().unwrap().config.as_mut().unwrap().1 =
            Arc::new(HttpRemote::new(&url, TOKEN).unwrap());
        let engine = FolderSyncEngine::open(&v, &src, ROOT_ID, Selection::default()).unwrap();
        thread::scope(|s| {
            let job = s.spawn(|| engine.sync_once(&CancelToken::new()));
            entered.recv_timeout(LIMIT).unwrap();
            let start = Instant::now();
            match action {
                "close" => engine.close(),
                "lock" => v.lock().unwrap(),
                _ => v.reset().unwrap(),
            };
            elapsed(action, start);
            assert!(job.join().unwrap().is_err());
            peer.join().unwrap();
            elapsed("worker and socket drained", start);
        });
        if action == "lock" {
            v.unlock_with_recovery_key(key).unwrap();
        }
        assert!(engine.sync_once(&CancelToken::new()).is_err());
        assert_eq!(remote.log_head().unwrap(), 0);
        if action == "erase" {
            assert!(!tmp.path().join("data/store.db").exists());
        } else {
            assert!(
                !v.unlocked()
                    .unwrap()
                    .db
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='folder_sync_files')",
                        [],
                        |r| r.get::<_, bool>(0)
                    )
                    .unwrap()
            );
        }
    }
}
#[test]
fn injected_nested_retry_folder_run_cancels_stalled_refresh() {
    let tmp = tempfile::tempdir().unwrap();
    let (vault, memory, _) = configured(tmp.path());
    let source = tmp.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("sentinel"), b"not published").unwrap();
    let (url, entered, peer) = stall();
    let leaf = HttpRemote::with_timeouts(&url, TOKEN, LIMIT, 2 * LIMIT).unwrap();
    vault.unlocked().unwrap().config.as_mut().unwrap().1 = Arc::new(ssync_net::RetryRemote::new(
        ssync_net::RetryRemote::new(leaf),
    ));
    let engine = FolderSyncEngine::open(&vault, &source, ROOT_ID, Selection::default()).unwrap();
    let cancel = CancelToken::new();
    thread::scope(|scope| {
        let job = scope.spawn(|| engine.sync_once(&cancel));
        entered.recv_timeout(LIMIT).unwrap();
        let start = Instant::now();
        cancel.cancel();
        assert!(matches!(job.join().unwrap(), Err(SsyncError::Cancelled)));
        peer.join().unwrap();
        elapsed("injected folder worker and socket drained", start);
    });
    assert_eq!(memory.log_head().unwrap(), 0);
}

#[test]
fn managed_shutdown_interrupts_tokenless_send() {
    let tmp = tempfile::tempdir().unwrap();
    let (url, entered, peer) = stall();
    let v = ManagedVault::open(tmp.path().display().to_string(), url, TOKEN.into()).unwrap();
    thread::scope(|s| {
        let job = s.spawn(|| v.preview());
        entered.recv_timeout(LIMIT).unwrap();
        let start = Instant::now();
        v.shutdown();
        elapsed("managed shutdown", start);
        assert!(matches!(job.join().unwrap(), Err(SsyncError::Cancelled)));
        peer.join().unwrap();
        elapsed("managed drained", start);
    });
    assert!(matches!(v.preview(), Err(SsyncError::Cancelled)));
}
#[test]
fn retirement_during_folder_dial() {
    for stage in [Stage::Resolve, Stage::Connect] {
        for action in ["close", "erase", "lock"] {
            let tmp = tempfile::tempdir().unwrap();
            let (v, remote, key) = configured(tmp.path());
            let root = tmp.path().join("source");
            fs::create_dir(&root).unwrap();
            fs::write(root.join("sentinel"), b"not published").unwrap();
            let (pending, url, inject) = PendingDial::new(stage);
            v.unlocked().unwrap().config.as_mut().unwrap().1 =
                Arc::new(HttpRemote::new(&url, TOKEN).unwrap());
            let engine = FolderSyncEngine::open(&v, &root, ROOT_ID, Selection::default()).unwrap();
            thread::scope(|s| {
                let job = s.spawn(|| {
                    inject();
                    engine.sync_once(&CancelToken::new())
                });
                let source = pending.entered.recv_timeout(LIMIT).unwrap();
                let start = Instant::now();
                match action {
                    "lock" => v.lock().unwrap(),
                    "erase" => v.reset().unwrap(),
                    _ => engine.close(),
                };
                elapsed(&format!("folder {stage:?} {action}"), start);
                if action == "lock" {
                    v.unlock_with_recovery_key(key).unwrap();
                }
                assert!(job.join().unwrap().is_err());
                pending.drained(source);
                elapsed("worker and dial drained", start);
            });
            assert!(engine.sync_once(&CancelToken::new()).is_err());
            assert_eq!(remote.log_head().unwrap(), 0);
            if action == "erase" {
                assert!(!tmp.path().join("data/store.db").exists());
            } else {
                assert!(!v.unlocked().unwrap().db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='folder_sync_files')", [], |r| r.get::<_, bool>(0)).unwrap());
            }
        }
    }
}

#[test]
fn shutdown_during_managed_dial() {
    for stage in [Stage::Resolve, Stage::Connect] {
        let tmp = tempfile::tempdir().unwrap();
        let (pending, url, inject) = PendingDial::new(stage);
        let v = ManagedVault::open(tmp.path().display().to_string(), url, TOKEN.into()).unwrap();
        thread::scope(|s| {
            let job = s.spawn(|| {
                inject();
                v.preview()
            });
            let source = pending.entered.recv_timeout(LIMIT).unwrap();
            let start = Instant::now();
            v.shutdown();
            elapsed(&format!("managed {stage:?} shutdown"), start);
            assert!(matches!(job.join().unwrap(), Err(SsyncError::Cancelled)));
            pending.drained(source);
            elapsed("managed dial drained", start);
        });
        assert!(matches!(v.preview(), Err(SsyncError::Cancelled)));
    }
}

#[test]
fn skipped_subtree_then_rescan_and_complete_deletion() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let (v, remote, _) = configured(tmp.path());
    let root = tmp.path().join("source");
    let dir = root.join("sub");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("tracked"), b"old").unwrap();
    let engine = FolderSyncEngine::open(&v, &root, ROOT_ID, Default::default()).unwrap();
    let sync = || engine.sync_once(&CancelToken::new()).unwrap();
    assert_eq!(sync().added, 1);
    let head = remote.log_head().unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
    // Root bypasses DAC; substitute a symlink (also an unknown subtree).
    let saved = tmp.path().join("saved");
    let privileged = fs::read_dir(&dir).is_ok();
    if privileged {
        fs::rename(&dir, &saved).unwrap();
        std::os::unix::fs::symlink(&saved, &dir).unwrap();
    }
    // A skip followed by ENOENT in the very same pass is not a deletion.
    let hidden = tmp.path().join("unmounted");
    let (src, dst) = (dir.clone(), hidden.clone());
    at("reconcile", move || {
        if !privileged {
            fs::set_permissions(&src, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::rename(src, dst).unwrap();
    });
    let skipped = sync();
    fs::rename(hidden, &dir).unwrap();
    assert_eq!((skipped.deleted, skipped.directories_removed), (0, 0));
    assert_eq!(remote.log_head().unwrap(), head);
    if privileged {
        fs::remove_file(&dir).unwrap();
        fs::rename(&saved, &dir).unwrap();
    }
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(sync().unchanged, 1);
    assert_eq!(remote.log_head().unwrap(), head);
    fs::remove_file(dir.join("tracked")).unwrap();
    let (src, dst) = (dir.clone(), tmp.path().join("old-directory"));
    at("reconcile", move || {
        fs::rename(&src, dst).unwrap();
        fs::create_dir(src).unwrap();
    });
    assert_eq!(
        sync().deleted,
        0,
        "changed directory identity cannot prove absence"
    );
    assert_eq!(remote.log_head().unwrap(), head);
    fs::remove_dir_all(dir).unwrap();
    let deleted = sync();
    assert_eq!((deleted.deleted, deleted.directories_removed), (1, 1));
}

#[test]
fn cancelled_reconcile_defers_deletion_until_a_complete_scan() {
    let tmp = tempfile::tempdir().unwrap();
    let (v, remote, _) = configured(tmp.path());
    let root = tmp.path().join("source");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("keep"), b"unchanged").unwrap();
    let gone = root.join("gone");
    fs::write(&gone, b"will be removed").unwrap();
    let engine = FolderSyncEngine::open(&v, &root, ROOT_ID, Default::default()).unwrap();
    assert_eq!(engine.sync_once(&CancelToken::new()).unwrap().added, 2);
    fs::remove_file(&gone).unwrap();
    let head = remote.log_head().unwrap();
    let cancel = Arc::new(CancelToken::new());
    let trigger = cancel.clone();
    at("reconcile", move || trigger.cancel());
    assert!(matches!(
        engine.sync_once(&cancel),
        Err(SsyncError::Cancelled)
    ));
    assert_eq!(remote.log_head().unwrap(), head);
    let completed = engine.sync_once(&CancelToken::new()).unwrap();
    assert_eq!((completed.unchanged, completed.deleted), (1, 1));
    let steady = engine.sync_once(&CancelToken::new()).unwrap();
    assert_eq!((steady.unchanged, steady.deleted), (1, 0));
}

#[test]
fn retired_refresh_never_contacts_replacement_session() {
    let tmp = tempfile::tempdir().unwrap();
    let (v, remote, key) = configured(tmp.path());
    let v = Arc::new(v);
    let root = tmp.path().join("folder");
    fs::create_dir(&root).unwrap();
    let engine = FolderSyncEngine::open(&v, &root, ROOT_ID, Default::default()).unwrap();
    let (out, expected) = mpsc::channel();
    let next = v.clone();
    let peer = remote.clone();
    at("refresh", move || {
        next.lock().unwrap();
        next.unlock_with_recovery_key(key).unwrap();
        out.send(peer.call_count(ssync_net::CallKind::GetVault))
            .unwrap();
    });
    assert!(engine.sync_once(&CancelToken::new()).is_err());
    assert_eq!(
        expected.recv().unwrap(),
        remote.call_count(ssync_net::CallKind::GetVault)
    );
}
#[test]
fn managed_cancel_interrupts_reserve_without_journaling() {
    struct Value;
    impl ByteSource for Value {
        fn len(&self) -> Result<u64> {
            Ok(1)
        }
        fn read(&self, _: u64, _: u32) -> Result<Vec<u8>> {
            Ok(vec![1])
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let (url, entered, peer) = stall();
    let v = ManagedVault::open(tmp.path().display().to_string(), url, TOKEN.into()).unwrap();
    let cancel = CancelToken::new();
    thread::scope(|s| {
        let job = s.spawn(|| v.stage(&Value, &cancel));
        entered.recv_timeout(LIMIT).unwrap();
        let start = Instant::now();
        cancel.cancel();
        assert!(matches!(job.join().unwrap(), Err(SsyncError::Cancelled)));
        peer.join().unwrap();
        elapsed("managed reserve cancelled and drained", start);
    });
    assert!(v.list_pending().unwrap().is_empty());
}
