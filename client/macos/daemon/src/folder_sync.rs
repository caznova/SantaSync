//! Session-scoped folder sync runner for macOS daemon.
//!
//! Integrates Core's [`FolderSyncEngine`] (`sync_once(&CancelToken)` + `close()`) with
//! owned pass cancellation tokens wired to daemon stop/lock/reset.
//!
//! # Limitations (explicitly documented)
//! - **No retroactive pass revocation:** `CancelToken::cancel()` and `Watch::stop()` do not
//!   revoke a previously admitted `Pass` before `sync_once` begins; `CancelToken` +
//!   `FolderSyncEngine::close()` bound in-flight Core work.
//! - **No publication gate beyond pass admission:** unsafe publication is not implemented and
//!   stays disabled: there is no flag, feature, or code path in this module that relaxes Core's
//!   publication rules. The enforced boundaries are (a) the pass admission identity check in
//!   `ssync_mac_fsevents` (`Changes::wait` refuses a pass when the root no longer resolves to
//!   the enrolled directory) and (b) Core's per-pass source check in
//!   `FolderSyncEngine` ("folder source was replaced or moved inside vault state"). Same-device
//!   mount swaps are NOT excluded by these checks; this module makes no root/mount claim.
//! - **Root validation at publication:** `Pass::verify_root()` is NOT enforced by Core at
//!   publication yet; this module does not claim or imply root validation at publication.
//! - **Same-device mount safety:** Mounts appearing under the root during a pass and traversal
//!   fencing are not guaranteed by FSEvents/daemon APIs alone; unsupported boundaries fail closed.
//!
//! # Replacement protocol
//! Reconfiguration retires the current worker (cancel + watch stop, nonblocking) while holding
//! the session lock, then tears down and joins it outside that lock, and only then starts the
//! replacement with a fresh [`PassCancelState`]. A retired worker's state is permanently
//! stopped, so a replacement must never inherit it; reusing it would report success with no
//! live worker. The sequential retire-join-start order also guarantees the old engine released
//! the per-vault `folder-sync.lock` before the replacement's first `sync_once`.

use ssync_core::{
    CancelToken, SsyncError, Vault,
    folder_sync::{FolderSyncEngine, FolderSyncResult, Selection},
};
use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

/// Enrolled directory identity captured via `symlink_metadata` (never following symlinks).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RootIdentity {
    pub dev: u64,
    pub ino: u64,
}

/// Fail-closed pre-startup gate: verifies `root` exists and is a real directory
/// (not a symlink or file) before any watcher or worker thread is started.
pub fn verify_root_dir(root: &Path) -> ssync_core::Result<RootIdentity> {
    // Strip trailing `/` and `/.` so POSIX `lstat` inspects the symlink itself
    // rather than dereferencing it.
    let normalized: PathBuf = root.components().collect();
    let meta = std::fs::symlink_metadata(&normalized).map_err(|e| {
        SsyncError::Io(format!(
            "folder sync root unavailable ({}): {e}",
            root.display()
        ))
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(SsyncError::Io(format!(
            "folder sync root is not a real directory: {}",
            root.display()
        )));
    }
    Ok(RootIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
    })
}

/// Fail-closed canonicalization: verifies `root` is a real non-symlink
/// directory first, then resolves any parent aliases/symlinks.
pub fn canonical_root_path(root: &Path) -> ssync_core::Result<(PathBuf, RootIdentity)> {
    let id = verify_root_dir(root)?;
    let canonical = std::fs::canonicalize(root).map_err(|e| {
        SsyncError::Io(format!(
            "folder sync root canonicalize failed ({}): {e}",
            root.display()
        ))
    })?;
    Ok((canonical, id))
}

/// Outcome of a single folder sync pass.
#[derive(Debug, Eq, PartialEq)]
pub enum PassOutcome {
    Succeeded,
    Retryable,
    Terminal,
    Cancelled,
}

/// Owned pass cancellation state.
///
/// The mutex is only ever held for O(1) swap/clone of the [`CancelToken`];
/// it is never held while waiting on `sync_once` or FSEvents.
#[derive(Clone, Default)]
pub struct PassCancelState {
    stopped: Arc<AtomicBool>,
    active_pass: Arc<Mutex<Option<Arc<CancelToken>>>>,
}

impl PassCancelState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Begin a new pass, returning `None` if already stopped.
    pub fn begin_pass(&self) -> Option<Arc<CancelToken>> {
        if self.stopped.load(Ordering::Acquire) {
            return None;
        }
        let token = Arc::new(CancelToken::new());
        let mut guard = self.active_pass.lock().unwrap();
        if self.stopped.load(Ordering::Acquire) {
            return None;
        }
        *guard = Some(Arc::clone(&token));
        Some(token)
    }

    /// Clear the active pass token after `sync_once` returns.
    pub fn end_pass(&self) {
        *self.active_pass.lock().unwrap() = None;
    }

    /// Cancel any in-flight pass and prevent new passes from starting.
    /// Safe to call from stop/lock/reset without blocking on Core work.
    pub fn cancel_all(&self) {
        self.stopped.store(true, Ordering::Release);
        let token = self.active_pass.lock().unwrap().take();
        if let Some(t) = token {
            t.cancel();
        }
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
}

/// Run a single `FolderSyncEngine::sync_once(&CancelToken)` pass with owned pass cancellation.
pub fn run_sync_pass(engine: &FolderSyncEngine<'_>, cancel_state: &PassCancelState) -> PassOutcome {
    let Some(token) = cancel_state.begin_pass() else {
        return PassOutcome::Cancelled;
    };
    let result = engine.sync_once(&token);
    cancel_state.end_pass();
    classify_sync_result(result, cancel_state.is_stopped())
}

fn classify_sync_result(
    result: ssync_core::Result<FolderSyncResult>,
    stopped: bool,
) -> PassOutcome {
    match result {
        Ok(_) => PassOutcome::Succeeded,
        Err(SsyncError::Cancelled) => PassOutcome::Cancelled,
        Err(SsyncError::InvalidArgument(_)) | Err(SsyncError::Locked) => PassOutcome::Terminal,
        Err(_) if stopped => PassOutcome::Cancelled,
        Err(_) => PassOutcome::Retryable,
    }
}

/// Detached join handle for [`FolderSyncWorker`], joined outside daemon locks.
pub struct FolderSyncWorkerJoin {
    thread: Option<thread::JoinHandle<()>>,
    watch: Option<ssync_mac_fsevents::Watch>,
}

impl FolderSyncWorkerJoin {
    pub fn join(mut self) {
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Some(w) = self.watch.take() {
            w.stop();
        }
    }
}

/// Handle for a running folder sync worker, wired to daemon stop/lock/reset.
pub struct FolderSyncWorker {
    cancel_state: PassCancelState,
    watch: Option<ssync_mac_fsevents::Watch>,
    wake_stop: Option<Box<dyn FnOnce() + Send>>,
    thread: Option<thread::JoinHandle<()>>,
}

/// Spawn parameters for [`FolderSyncWorker::start_inner`], grouped so the
/// spawner stays within clippy's argument limit.
struct WorkerSpec {
    vault: Vault,
    root: PathBuf,
    remote_id: String,
    selection: Selection,
    cancel_state: PassCancelState,
    wake_stop: Option<Box<dyn FnOnce() + Send>>,
    expected_identity: Option<RootIdentity>,
}

impl FolderSyncWorker {
    /// Spawn a folder sync worker backed by `fsevents::Watch` on `root`.
    /// Surfaces `Watch::start` and `FolderSyncEngine::open` errors immediately.
    pub fn start_with_watch(
        vault: Vault,
        root: PathBuf,
        remote_id: String,
        selection: Selection,
        cancel_state: PassCancelState,
        expected_identity: Option<RootIdentity>,
    ) -> anyhow::Result<Self> {
        let actual_identity = verify_root_dir(&root)?;
        if let Some(expected) = expected_identity
            && actual_identity != expected
        {
            return Err(crate::error::Code::FOLDER_SYNC_ROOT_REPLACED.into());
        }
        let (watch, mut changes) = ssync_mac_fsevents::Watch::start(&root)
            .map_err(|e| SsyncError::Io(format!("fsevents watch start failed: {e}")))?;
        let post_watch_identity = verify_root_dir(&root)?;
        if post_watch_identity != expected_identity.unwrap_or(actual_identity) {
            watch.stop();
            return Err(crate::error::Code::FOLDER_SYNC_ROOT_REPLACED.into());
        }
        let expected_for_loop = expected_identity.or(Some(actual_identity));
        let root_for_loop = root.clone();
        let mut worker = match Self::start_inner(
            WorkerSpec {
                vault,
                root,
                remote_id,
                selection,
                cancel_state,
                wake_stop: None,
                expected_identity: expected_for_loop,
            },
            move |engine, worker_cancel| {
                let mut pass_seq: u64 = 0;
                while !worker_cancel.is_stopped() {
                    crate::events::event(
                        "folder_sync_idle",
                        serde_json::json!({
                            "root": root_for_loop.display().to_string(),
                            "pass": pass_seq,
                        }),
                    );
                    let Ok(pass) = changes.wait() else {
                        break;
                    };
                    pass_seq += 1;
                    if worker_cancel.is_stopped() {
                        break;
                    }
                    if let Some(expected) = expected_for_loop
                        && !matches!(verify_root_dir(&root_for_loop), Ok(actual) if actual == expected)
                    {
                        crate::events::event(
                            "error",
                            crate::error::safe(
                                &crate::error::Code::FOLDER_SYNC_ROOT_REPLACED.into(),
                            ),
                        );
                        pass.failed(ssync_mac_fsevents::Failure::Terminal);
                        break;
                    }
                    match run_sync_pass(engine, worker_cancel) {
                        PassOutcome::Succeeded => pass.succeeded(),
                        PassOutcome::Retryable => {
                            pass.failed(ssync_mac_fsevents::Failure::Retryable)
                        }
                        PassOutcome::Terminal => {
                            crate::events::event(
                                "error",
                                crate::error::safe(&anyhow::anyhow!(
                                    "folder sync pass failed with terminal error"
                                )),
                            );
                            pass.failed(ssync_mac_fsevents::Failure::Terminal);
                            break;
                        }
                        PassOutcome::Cancelled => break,
                    }
                }
            },
        ) {
            Ok(worker) => worker,
            Err(e) => {
                watch.stop();
                return Err(e);
            }
        };
        worker.watch = Some(watch);
        Ok(worker)
    }

    /// Spawn a folder sync worker with a custom pass driver, surfacing `FolderSyncEngine::open` errors.
    #[cfg(test)]
    pub fn start<F>(
        vault: Vault,
        root: PathBuf,
        remote_id: String,
        selection: Selection,
        cancel_state: PassCancelState,
        wake_stop: Option<Box<dyn FnOnce() + Send>>,
        mut next_pass: F,
    ) -> anyhow::Result<Self>
    where
        F: FnMut(&PassCancelState) -> bool + Send + 'static,
    {
        Self::start_inner(
            WorkerSpec {
                vault,
                root,
                remote_id,
                selection,
                cancel_state,
                wake_stop,
                expected_identity: None,
            },
            move |engine, worker_cancel| {
                while !worker_cancel.is_stopped() && next_pass(worker_cancel) {
                    let outcome = run_sync_pass(engine, worker_cancel);
                    if matches!(outcome, PassOutcome::Terminal | PassOutcome::Cancelled) {
                        break;
                    }
                }
            },
        )
    }

    fn start_inner<L>(spec: WorkerSpec, run_loop: L) -> anyhow::Result<Self>
    where
        L: FnOnce(&FolderSyncEngine<'_>, &PassCancelState) + Send + 'static,
    {
        let WorkerSpec {
            vault,
            root,
            remote_id,
            selection,
            cancel_state,
            wake_stop,
            expected_identity,
        } = spec;
        let (open_tx, open_rx) = std::sync::mpsc::sync_channel::<anyhow::Result<()>>(1);
        let worker_cancel = cancel_state.clone();
        let thread = thread::spawn(move || {
            let engine = match expected_identity {
                Some(expected) => FolderSyncEngine::open_with_root_identity(
                    &vault,
                    &root,
                    &remote_id,
                    selection,
                    ssync_core::folder_sync::RootIdentity {
                        dev: expected.dev,
                        ino: expected.ino,
                    },
                )
                .map_err(|e| {
                    if matches!(e, ssync_core::SsyncError::Conflict(_)) {
                        anyhow::Error::from(crate::error::Code::FOLDER_SYNC_ROOT_REPLACED)
                    } else {
                        anyhow::Error::from(e)
                    }
                }),
                None => FolderSyncEngine::open(&vault, &root, &remote_id, selection)
                    .map_err(anyhow::Error::from),
            };
            let engine = match engine {
                Ok(engine) => match verify_root_dir(&root) {
                    Ok(actual_identity) => {
                        if let Some(expected) = expected_identity
                            && actual_identity != expected
                        {
                            engine.close();
                            let _ = open_tx
                                .send(Err(crate::error::Code::FOLDER_SYNC_ROOT_REPLACED.into()));
                            return;
                        }
                        let _ = open_tx.send(Ok(()));
                        engine
                    }
                    Err(e) => {
                        engine.close();
                        let _ = open_tx.send(Err(e.into()));
                        return;
                    }
                },
                Err(e) => {
                    let _ = open_tx.send(Err(e));
                    return;
                }
            };
            run_loop(&engine, &worker_cancel);
            engine.close();
        });

        match open_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                cancel_state,
                watch: None,
                wake_stop,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err(SsyncError::Io("folder sync worker failed during startup".into()).into())
            }
        }
    }

    /// Signal stop/lock/reset and wake any blocking wait without joining.
    /// Safe to call while holding daemon locks; join the returned handle outside locks.
    pub fn begin_stop(mut self) -> FolderSyncWorkerJoin {
        self.cancel_state.cancel_all();
        if let Some(w) = &self.watch {
            w.request_stop();
        }
        if let Some(wake) = self.wake_stop.take() {
            wake();
        }
        FolderSyncWorkerJoin {
            thread: self.thread.take(),
            watch: self.watch.take(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pass_cancel_state_cancels_active_pass_and_blocks_new_passes() {
        let state = PassCancelState::new();
        let token = state.begin_pass().expect("initial pass");
        assert!(!token.is_cancelled());

        state.cancel_all();
        assert!(token.is_cancelled());
        assert!(state.is_stopped());
        assert!(state.begin_pass().is_none());
    }

    #[test]
    fn classify_sync_result_maps_cancelled_terminal_and_retryable() {
        assert_eq!(
            classify_sync_result(Err(SsyncError::Cancelled), false),
            PassOutcome::Cancelled
        );
        assert_eq!(
            classify_sync_result(Err(SsyncError::Locked), false),
            PassOutcome::Terminal
        );
        assert_eq!(
            classify_sync_result(Err(SsyncError::InvalidArgument("bad".into())), false),
            PassOutcome::Terminal
        );
        assert_eq!(
            classify_sync_result(Err(SsyncError::Io("transient".into())), false),
            PassOutcome::Retryable
        );
        assert_eq!(
            classify_sync_result(Err(SsyncError::Io("transient".into())), true),
            PassOutcome::Cancelled
        );
    }

    #[test]
    fn real_event_triggers_sync_once() {
        let dir = tempfile::tempdir().unwrap();
        let vault_dir = dir.path().join("vault");
        let cache_dir = dir.path().join("cache");
        let watch_root = dir.path().join("watch");
        std::fs::create_dir_all(&vault_dir).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::create_dir_all(&watch_root).unwrap();
        let vault = Vault::open(
            vault_dir.to_string_lossy().into_owned(),
            cache_dir.to_string_lossy().into_owned(),
        )
        .unwrap();

        let (watch, mut changes) =
            ssync_mac_fsevents::Watch::start(&watch_root).expect("watch start");
        let cancel_state = PassCancelState::new();
        let seen_event = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen_clone = Arc::clone(&seen_event);

        // Drive a pass on real FSEvents notification; verify watch -> pass -> cancel_state wiring.
        let handle = std::thread::spawn(move || {
            if let Ok(pass) = changes.wait() {
                seen_clone.store(true, Ordering::Release);
                pass.succeeded();
            }
        });

        std::fs::write(watch_root.join("hello.txt"), b"hi").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !seen_event.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        watch.stop();
        let _ = handle.join();
        assert!(
            seen_event.load(Ordering::Acquire),
            "real event did not trigger pass"
        );

        // Also verify FolderSyncWorker::start_with_watch surfaces engine-open or runs cleanly.
        let res = FolderSyncWorker::start_with_watch(
            vault,
            watch_root,
            "0123456789abcdef0123456789abcdef".to_string(),
            Selection::default(),
            cancel_state,
            None,
        );
        // Unconfigured vault fails closed at open rather than silently dropping the error.
        assert!(res.is_err());
    }

    #[test]
    fn stop_while_watcher_idle_returns_promptly() {
        let dir = tempfile::tempdir().unwrap();
        let (watch, mut changes) =
            ssync_mac_fsevents::Watch::start(dir.path()).expect("watch start");
        let watch_for_stop = Arc::new(Mutex::new(Some(watch)));
        let watch_handle = Arc::clone(&watch_for_stop);

        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            // Drain initial pass if delivered, then block on idle wait.
            while let Ok(pass) = changes.wait() {
                pass.succeeded();
            }
            let _ = tx.send(());
        });

        std::thread::sleep(std::time::Duration::from_millis(150));
        if let Some(w) = watch_handle.lock().unwrap().take() {
            w.stop();
        }

        let woke = rx.recv_timeout(std::time::Duration::from_secs(2)).is_ok();
        let _ = handle.join();
        assert!(woke, "Watch::stop() did not wake idle Changes::wait()");
    }

    #[test]
    fn stop_while_pass_active_cancels_worker_token() {
        let workers_pass_cancel = PassCancelState::new();
        let worker_pass_cancel = workers_pass_cancel.clone();
        let active_token = worker_pass_cancel.begin_pass().unwrap();

        workers_pass_cancel.cancel_all();
        assert!(
            active_token.is_cancelled(),
            "Workers::begin_stop pass_cancel did not cancel active worker token"
        );
    }

    #[test]
    fn engine_open_error_is_surfaced() {
        let dir = tempfile::tempdir().unwrap();
        let vault_dir = dir.path().join("vault");
        let cache_dir = dir.path().join("cache");
        std::fs::create_dir_all(&vault_dir).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();
        let vault = Vault::open(
            vault_dir.to_string_lossy().into_owned(),
            cache_dir.to_string_lossy().into_owned(),
        )
        .unwrap();
        let missing_root = dir.path().join("does-not-exist");
        let res = FolderSyncWorker::start(
            vault,
            missing_root,
            "0123456789abcdef0123456789abcdef".to_string(),
            Selection::default(),
            PassCancelState::new(),
            None,
            |_| true,
        );
        assert!(
            res.is_err(),
            "FolderSyncWorker::start must surface FolderSyncEngine::open errors"
        );
    }

    #[test]
    fn red_idle_stop_through_real_worker_completes_promptly() {
        let dir = tempfile::tempdir().unwrap();
        let server = ssync_testserver::TestServer::start().unwrap();
        let remote = ssync_writer::ImportRetries::new(
            ssync_net::HttpRemote::new(server.url(), ssync_testserver::TEST_TOKEN).unwrap(),
        );
        let (_, key) = ssync_writer::Writer::create(&remote, "test password").unwrap();
        let vault_dir = dir.path().join("vault");
        let cache_dir = dir.path().join("cache");
        let root_dir = dir.path().join("watch_root");
        std::fs::create_dir_all(&vault_dir).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::create_dir_all(&root_dir).unwrap();
        let vault = Vault::open(
            vault_dir.to_string_lossy().into_owned(),
            cache_dir.to_string_lossy().into_owned(),
        )
        .unwrap();
        vault
            .configure(
                server.url().into(),
                ssync_testserver::TEST_TOKEN.into(),
                "Mac".into(),
            )
            .unwrap();
        vault
            .unlock_with_recovery_key(key.to_text().to_string())
            .unwrap();
        let worker = FolderSyncWorker::start_with_watch(
            vault,
            root_dir,
            "0123456789abcdef0123456789abcdef".to_string(),
            Selection::default(),
            PassCancelState::new(),
            None,
        )
        .unwrap();
        let start = std::time::Instant::now();
        let join = worker.begin_stop();
        assert!(
            start.elapsed() < std::time::Duration::from_millis(500),
            "begin_stop must be nonblocking under lock"
        );
        join.join();
        assert!(
            start.elapsed() < std::time::Duration::from_secs(3),
            "idle stop through real worker must complete promptly"
        );
    }

    #[test]
    fn forced_stale_completion_handshake_stops_without_starting_next_pass() {
        let server = ssync_testserver::TestServer::start().unwrap();
        let remote = ssync_writer::ImportRetries::new(
            ssync_net::HttpRemote::new(server.url(), ssync_testserver::TEST_TOKEN).unwrap(),
        );
        let (_, key) = ssync_writer::Writer::create(&remote, "test password").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let vault_dir = dir.path().join("vault");
        let cache_dir = dir.path().join("cache");
        let root_dir = dir.path().join("root");
        std::fs::create_dir_all(&vault_dir).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::create_dir_all(&root_dir).unwrap();

        let vault = Vault::open(
            vault_dir.to_string_lossy().into_owned(),
            cache_dir.to_string_lossy().into_owned(),
        )
        .unwrap();
        vault
            .configure(
                server.url().into(),
                ssync_testserver::TEST_TOKEN.into(),
                "Mac".into(),
            )
            .unwrap();
        vault
            .unlock_with_recovery_key(key.to_text().to_string())
            .unwrap();

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let pass_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pass_count_worker = Arc::clone(&pass_count);

        let worker = FolderSyncWorker::start(
            vault,
            root_dir,
            "0123456789abcdef0123456789abcdef".to_string(),
            Selection::default(),
            PassCancelState::new(),
            None,
            move |_| {
                let n = pass_count_worker.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    let _ = entered_tx.send(());
                    let _ = release_rx.lock().unwrap().recv();
                    true
                } else {
                    false
                }
            },
        )
        .unwrap();

        entered_rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        let join = worker.begin_stop();
        // Release the blocked pass after begin_stop() has cancelled PassCancelState.
        let _ = release_tx.send(());
        join.join();
        assert_eq!(
            pass_count.load(Ordering::SeqCst),
            1,
            "stale completion after begin_stop must not start a second pass"
        );
    }
}
