use crate::{
    error::safe,
    events::{Events, event},
    folder_sync::{FolderSyncWorker, FolderSyncWorkerJoin},
    nfs::Shared,
    state::State,
};
use serde_json::json;
use ssync_core::SsyncError;
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// A configured sync folder is due when `interval_secs` elapsed since its last
/// sync (or, failing that, the last attempt recorded by the worker).
fn folder_due(
    last_sync_at_ms: Option<i64>,
    last_attempt_ms: Option<i64>,
    interval_secs: u64,
    now: i64,
) -> bool {
    let last = last_sync_at_ms
        .unwrap_or(0)
        .max(last_attempt_ms.unwrap_or(0));
    now.saturating_sub(last) >= (interval_secs as i64).saturating_mul(1000)
}

/// Periodic runner for the configured sync-folder registry (`sync_folders`).
/// While the session is active it runs each enabled, due folder on this worker
/// thread (never the RPC thread, so UI RPCs stay responsive) and stops cleanly
/// on lock: `Events::is_locking` gates every new run and Core refuses vault
/// access once locked, so an in-flight run fails out and the thread joins.
fn configured_folder_worker(events: Events, state: State, rx: mpsc::Receiver<()>) {
    let mut attempts: HashMap<String, i64> = HashMap::new();
    let mut next_check = std::time::Instant::now();
    while rx.recv_timeout(Duration::from_millis(500)) == Err(mpsc::RecvTimeoutError::Timeout) {
        if events.read_only() || events.is_locking() {
            continue;
        }
        if std::time::Instant::now() < next_check {
            continue;
        }
        next_check = std::time::Instant::now() + Duration::from_secs(5);
        let Ok(folders) = state.vault.list_sync_folders() else {
            continue;
        };
        let now = now_ms();
        for f in folders.into_iter().filter(|f| f.enabled) {
            if rx.recv_timeout(Duration::ZERO) != Err(mpsc::RecvTimeoutError::Timeout)
                || events.is_locking()
            {
                return;
            }
            if !folder_due(
                f.last_sync_at_ms,
                attempts.get(&f.id).copied(),
                f.interval_secs,
                now,
            ) {
                continue;
            }
            attempts.insert(f.id.clone(), now);
            match state.vault.run_configured_sync_folder(f.id.clone()) {
                Ok(_) => {
                    if !events.is_locking() {
                        let epoch = events.credential_epoch();
                        events.update_for_epoch(
                            epoch,
                            json!({"last_sync_at_ms": state.vault.last_sync_at_ms().ok().flatten()}),
                        );
                    }
                }
                Err(e)
                    if !events.is_locking()
                        && !matches!(e, SsyncError::Locked | SsyncError::Cancelled) =>
                {
                    event("error", safe(&e.into()));
                }
                Err(_) => {}
            }
        }
    }
}

// wait_for_changes is a blocking long poll. Revoke its permission to publish or start
// another sync on lock without waiting for the remote long-poll timeout.
pub struct Workers {
    active: Arc<AtomicBool>,
    poller_stop: mpsc::Sender<()>,
    stop: mpsc::Sender<()>,
    configured_stop: mpsc::Sender<()>,
    uploader: thread::JoinHandle<()>,
    configured_sync: thread::JoinHandle<()>,
    folder_worker: Option<FolderSyncWorker>,
}

/// Detached worker join handles, joined outside daemon/session locks.
pub struct WorkersJoin {
    uploader: thread::JoinHandle<()>,
    configured_sync: thread::JoinHandle<()>,
    folder_worker: Option<FolderSyncWorkerJoin>,
}

impl WorkersJoin {
    pub fn join(self) {
        let _ = self.uploader.join();
        let _ = self.configured_sync.join();
        if let Some(fw) = self.folder_worker {
            fw.join();
        }
    }
}

fn stall_backoff(stalls: u32) -> Duration {
    match stalls {
        0 => Duration::from_millis(200),
        1 => Duration::from_millis(600),
        2 => Duration::from_millis(1200),
        3 => Duration::from_secs(2),
        _ => Duration::from_secs(5),
    }
}

impl Workers {
    pub fn start(
        events: Events,
        state: State,
        stage: Shared,
        cooldown: Arc<crate::upload_cooldown::UploadCooldown>,
    ) -> Self {
        let active = Arc::new(AtomicBool::new(true));
        let epoch = events.credential_epoch();
        let upload_events = events.clone();
        let configured_events = events.clone();
        let configured_state = state.clone();
        let guard = active.clone();
        let reader = state.clone();
        let (poller_stop, poller_rx) = mpsc::channel();
        thread::spawn(move || {
            let mut last_head: Option<u64> = None;
            let mut stalls: u32 = 0;
            loop {
                if !guard.load(Ordering::Acquire) {
                    break;
                }
                if events.is_locking() {
                    if poller_rx.recv_timeout(Duration::from_millis(200))
                        != Err(mpsc::RecvTimeoutError::Timeout)
                    {
                        break;
                    }
                    continue;
                }
                let result = reader.vault.wait_for_changes(30);
                if !guard.load(Ordering::Acquire) {
                    break;
                }
                let pause = match result {
                    Ok(true) => {
                        if events.is_locking() || !guard.load(Ordering::Acquire) {
                            Duration::from_millis(200)
                        } else {
                            events.update_for_epoch(epoch, json!({"syncing":true}));
                            let sync_res = reader.sync_now();
                            events.update_for_epoch(epoch, json!({"syncing":false}));
                            if !guard.load(Ordering::Acquire) {
                                break;
                            }
                            match sync_res {
                                Ok(r) => {
                                    events.synced_for_epoch(epoch, &r);
                                    let progressed = r.applied_records > 0
                                        || r.changed
                                        || last_head != Some(r.head_seq);
                                    last_head = Some(r.head_seq);
                                    if progressed {
                                        stalls = 0;
                                        Duration::from_millis(150)
                                    } else {
                                        stalls = stalls.saturating_add(1);
                                        stall_backoff(stalls)
                                    }
                                }
                                // Connection rotation or concurrent sync overtook this pass;
                                // back off rather than tight-spinning on wait_for_changes.
                                Err(SsyncError::Cancelled) => {
                                    stalls = stalls.saturating_add(1);
                                    stall_backoff(stalls)
                                }
                                Err(e) => {
                                    if guard.load(Ordering::Acquire) && !events.is_locking() {
                                        event("error", safe(&e.into()));
                                    }
                                    stalls = stalls.saturating_add(1);
                                    stall_backoff(stalls.max(2))
                                }
                            }
                        }
                    }
                    Ok(false) => {
                        stalls = 0;
                        Duration::from_millis(300)
                    }
                    Err(SsyncError::Cancelled) => {
                        stalls = stalls.saturating_add(1);
                        stall_backoff(stalls)
                    }
                    Err(e) => {
                        if guard.load(Ordering::Acquire) && !events.is_locking() {
                            event("error", safe(&e.into()));
                        }
                        stalls = stalls.saturating_add(1);
                        stall_backoff(stalls.max(2))
                    }
                };
                if poller_rx.recv_timeout(pause) != Err(mpsc::RecvTimeoutError::Timeout) {
                    break;
                }
            }
        });
        let (stop, rx) = mpsc::channel();
        let uploader = thread::spawn(move || {
            while rx.recv_timeout(Duration::from_millis(200))
                == Err(mpsc::RecvTimeoutError::Timeout)
            {
                if !upload_events.read_only()
                    && !upload_events.is_locking()
                    && let Err(e) = crate::staging::Overlay::flush(&stage, &state, &cooldown, false)
                    && !crate::error::forbidden(&e)
                {
                    if !upload_events.is_locking() {
                        event("error", safe(&e));
                    }
                    if rx.recv_timeout(Duration::from_secs(2))
                        != Err(mpsc::RecvTimeoutError::Timeout)
                    {
                        break;
                    }
                }
            }
        });
        let (configured_stop, configured_rx) = mpsc::channel();
        let configured_sync = thread::spawn(move || {
            configured_folder_worker(configured_events, configured_state, configured_rx);
        });
        Self {
            active,
            poller_stop,
            stop,
            configured_stop,
            uploader,
            configured_sync,
            folder_worker: None,
        }
    }

    #[must_use]
    pub fn install_folder_sync(
        &mut self,
        worker: FolderSyncWorker,
    ) -> Option<FolderSyncWorkerJoin> {
        self.folder_worker
            .replace(worker)
            .map(FolderSyncWorker::begin_stop)
    }

    pub fn retire_folder_sync(&mut self) -> Option<FolderSyncWorkerJoin> {
        self.folder_worker.take().map(FolderSyncWorker::begin_stop)
    }

    /// Signal all workers to stop and wake any blocking waits without joining.
    /// Safe to call under the session mutex; call `WorkersJoin::join()` outside it.
    pub fn begin_stop(self) -> WorkersJoin {
        self.active.store(false, Ordering::Release);
        drop(self.poller_stop);
        drop(self.stop);
        drop(self.configured_stop);
        let folder_worker = self.folder_worker.map(FolderSyncWorker::begin_stop);
        WorkersJoin {
            uploader: self.uploader,
            configured_sync: self.configured_sync,
            folder_worker,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::folder_due;

    #[test]
    fn folder_due_respects_interval_since_sync_or_attempt() {
        let now = 1_700_000_600_000;
        assert!(folder_due(None, None, 60, now), "never synced is due");
        assert!(!folder_due(Some(now - 59_999), None, 60, now));
        assert!(folder_due(Some(now - 60_000), None, 60, now));
        assert!(
            !folder_due(Some(now - 60_000), Some(now - 1_000), 60, now),
            "a recent failed attempt defers the next run"
        );
        assert!(folder_due(Some(now - 60_000), Some(now - 60_000), 60, now));
        assert!(
            !folder_due(Some(i64::MAX), None, 60, now),
            "never due in the future"
        );
    }
}
