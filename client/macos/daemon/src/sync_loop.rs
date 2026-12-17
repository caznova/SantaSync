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
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

// wait_for_changes is a blocking long poll. Revoke its permission to publish or start
// another sync on lock without waiting for the remote long-poll timeout.
pub struct Workers {
    active: Arc<AtomicBool>,
    poller_stop: mpsc::Sender<()>,
    stop: mpsc::Sender<()>,
    uploader: thread::JoinHandle<()>,
    folder_worker: Option<FolderSyncWorker>,
}

/// Detached worker join handles, joined outside daemon/session locks.
pub struct WorkersJoin {
    uploader: thread::JoinHandle<()>,
    folder_worker: Option<FolderSyncWorkerJoin>,
}

impl WorkersJoin {
    pub fn join(self) {
        let _ = self.uploader.join();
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
        Self {
            active,
            poller_stop,
            stop,
            uploader,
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
        let folder_worker = self.folder_worker.map(FolderSyncWorker::begin_stop);
        WorkersJoin {
            uploader: self.uploader,
            folder_worker,
        }
    }
}
