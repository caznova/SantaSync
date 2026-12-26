mod browse;
pub(crate) mod durable;
mod explorer;
mod export;
mod history;
mod jobs;
mod managed;
mod media;
mod password;
mod preflight;
mod registry;
mod stats;
mod upload;
use crate::{
    commit,
    error::{Code, invalid, safe},
    events::{Events, event, progress, sync_value},
    mount::{Mount, MountMode},
    nfs::Shared,
    staging::Overlay,
    state::State,
    sync_loop::Workers,
};
use anyhow::Result;
use data_encoding::BASE64;
pub(crate) use jobs::TransferJob;
use serde_json::{Value, json};
use ssync_core::{NetworkClass, SsyncError, TransferPolicy, VaultState};
use ssync_format::random_id;
use ssync_net::HttpRemote;
use ssync_writer::{ImportOptions, ImportRetries, ImportSource, Progress, Writer};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use zeroize::Zeroizing;
/// Parses the directory-only `compression` boolean for `import_folder` (defaults to
/// `ImportOptions::default().compression`, i.e. adaptive Zstd for newly sealed v2 chunks;
/// `false` disables Zstd for new chunks without rewriting unchanged files or already-present
/// staged chunks on retry).
fn import_compression(p: &Value) -> Result<bool> {
    boolean(p, "compression", ImportOptions::default().compression)
}
fn import_options(
    to: String,
    jobs: usize,
    thumbnails: bool,
    compression: bool,
    device_name: String,
) -> ImportOptions {
    ImportOptions {
        to,
        jobs,
        thumbnails,
        compression,
        device_name,
        repair: false,
        batch_small: false,
    }
}
fn take(p: &mut Value, k: &str) -> Result<String> {
    match p.get_mut(k) {
        Some(Value::String(s)) => Ok(std::mem::take(s)),
        _ => Err(invalid()),
    }
}
pub(crate) fn boolean(p: &Value, k: &str, default: bool) -> Result<bool> {
    p.get(k)
        .map_or(Ok(default), |v| v.as_bool().ok_or_else(invalid))
}
fn check_cancel(cancel: &ssync_core::CancelToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(SsyncError::Cancelled.into());
    }
    Ok(())
}
fn storage(s: &State) -> Result<Value> {
    let t = s.vault.storage_stats()?;
    Ok(
        json!({"pinned_bytes":t.pinned_bytes,"cache_bytes":t.cache_bytes,"thumb_bytes":t.thumb_bytes,"index_bytes":t.index_bytes}),
    )
}
pub(super) fn cached_storage(s: &State) -> Result<Value> {
    let t = s.vault.cached_storage_stats()?;
    Ok(
        json!({"pinned_bytes":t.pinned_bytes,"cache_bytes":t.cache_bytes,"thumb_bytes":t.thumb_bytes,"index_bytes":t.index_bytes}),
    )
}
fn gc_sweep_outcome_json(outcome: ssync_core::GcSweepOutcome) -> Value {
    match outcome {
        ssync_core::GcSweepOutcome::Unsupported => json!({"outcome":"unsupported"}),
        ssync_core::GcSweepOutcome::NotCurrent => json!({"outcome":"not_current"}),
        ssync_core::GcSweepOutcome::NotSweepable {
            plan,
            manifest_digest,
            reason,
            not_before,
            candidate_count,
            candidate_bytes,
        } => json!({
            "outcome":"not_sweepable",
            "plan":plan,
            "manifest_digest":manifest_digest,
            "reason":reason,
            "not_before":not_before,
            "candidate_count":candidate_count,
            "candidate_bytes":candidate_bytes,
        }),
        ssync_core::GcSweepOutcome::Swept(r) => json!({
            "outcome":"swept",
            "plan":r.plan,
            "manifest_digest":r.manifest_digest,
            "request_id":r.request_id,
            "etag":r.etag,
            "head":r.head,
            "declared_ids":r.declared_ids,
            "reclaimed_ids":r.reclaimed_ids,
            "reclaimed_bytes":r.reclaimed_bytes,
        }),
    }
}
/// The `gc_declare` / `gc_declare_retry` reply. Identical for a fresh declaration and an
/// exact retry of a frozen one.
fn gc_inspection(inspection: ssync_core::GcInspection) -> Result<Value> {
    Ok(match inspection {
        ssync_core::GcInspection::Done(report) => json!({
            "declared_ids":report.declared_ids,"pages":report.pages,"digest":report.digest,
            "candidate_count":report.candidate_count,"sweepable":report.status.sweepable,
            "plan":report.plan,"state":report.state,"head":report.head,
            "candidate_bytes":report.candidate_bytes,"candidates_truncated":report.candidates_truncated,
            "candidates":report.candidates.iter().map(|c|json!({"id":c.id,"bytes":c.bytes})).collect::<Vec<_>>(),
            "reason":report.status.reason,"marked_ids":report.status.marked_ids,"epoch":report.status.epoch,
            "expires_at":report.status.expires_at,"not_before":report.status.not_before,"manifest_digest":report.status.manifest_digest,
        }),
        ssync_core::GcInspection::NotCurrent => json!({"outcome":"not_current"}),
        ssync_core::GcInspection::Unsupported => json!({"outcome":"unsupported"}),
    })
}
/// Version of the GC action contract answered by `gc_capabilities`: cancellable fresh-only
/// `gc_declare_fresh` and atomic exact `gc_declare_discard_exact`. Bump on any change an app
/// must not assume; apps accept only the exact version they implement.
pub(crate) const GC_ACTIONS_VERSION: u64 = 1;
const GC_MISMATCH_RECOVERY_VERSION: u64 = 1;
fn gc_snapshot_json(s: &ssync_core::GcPendingSnapshot) -> Value {
    json!({"scope":s.scope,"generation":s.generation,"manifest":s.manifest,"request_id":s.request_id,"head":s.head})
}
/// The full displayed snapshot, every field required. Core compares it whole before any
/// network call or write; a partial or retyped snapshot is refused here first.
fn gc_snapshot(p: &Value) -> Result<ssync_core::GcPendingSnapshot> {
    let text = |k| explorer::required(p, k).map(str::to_owned);
    Ok(ssync_core::GcPendingSnapshot {
        scope: text("scope")?,
        generation: text("generation")?,
        manifest: text("manifest")?,
        request_id: text("request_id")?,
        head: p.get("head").and_then(Value::as_u64).ok_or_else(invalid)?,
    })
}
fn gc_mismatch_json(r: ssync_core::GcMismatchedRecord) -> Value {
    json!({
        "scope":r.scope,"generation":r.generation,"manifest":r.manifest,
        "request_id":r.request_id,"head":r.head,"recorded_vault_etag":r.recorded_vault_etag,
        "current_vault_etag":r.current_vault_etag,"fingerprint":r.fingerprint,"confirmation":r.confirmation,
    })
}
fn gc_mismatch(p: &Value) -> Result<ssync_core::GcMismatchedRecord> {
    let s = gc_snapshot(p)?;
    let text = |k| explorer::required(p, k).map(str::to_owned);
    Ok(ssync_core::GcMismatchedRecord {
        scope: s.scope,
        generation: s.generation,
        manifest: s.manifest,
        request_id: s.request_id,
        head: s.head,
        recorded_vault_etag: text("recorded_vault_etag")?,
        current_vault_etag: text("current_vault_etag")?,
        fingerprint: text("fingerprint")?,
        confirmation: text("confirmation")?,
    })
}
#[derive(Clone)]
pub struct Daemon {
    state: State,
    events: Events,
    uploads: jobs::CancelRegistry,
    exports: jobs::CancelRegistry,
    limits: jobs::TransferLimits,
    partial_export: export::PartialFile,
    session: Arc<Mutex<Session>>,
    maintenance_cancel: Arc<Mutex<Arc<ssync_core::CancelToken>>>,
    /// The durable driver's lane: retired by lock/shutdown/EOF, never waited on.
    durable: Arc<Mutex<durable::DurableLane>>,
    /// Last policy/network class given this helper; Core's copies are session-local.
    policy: Arc<Mutex<Option<TransferPolicy>>>,
    network: Arc<Mutex<NetworkClass>>,
    upload_cooldown: Arc<crate::upload_cooldown::UploadCooldown>,
}
#[cfg(test)]
mod cooldown_lifecycle_tests {
    use super::*;

    #[test]
    fn vfs_admission_only_for_ready_writable_work_and_retains_stage() {
        use std::time::{Duration, Instant};
        let tmp = tempfile::tempdir().unwrap();
        let mut daemon = Daemon::open(&tmp.path().join("state")).unwrap();
        let stage = Arc::new(Mutex::new(Overlay::new(daemon.events.clone()).unwrap()));
        daemon.session.lock().unwrap().stage = Some(stage.clone());
        let busy: Result<()> = Err(SsyncError::UploadBusy {
            retry_after: Some(Duration::from_secs(60)),
        }
        .into());
        daemon.upload_cooldown.observe(&busy);
        let flush = |force| Overlay::flush(&stage, &daemon.state, &daemon.upload_cooldown, force);
        assert_eq!(flush(true).unwrap(), 0); // empty
        stage
            .lock()
            .unwrap()
            .insert(1, ".DS_Store".into(), false)
            .unwrap();
        assert_eq!(flush(true).unwrap(), 0); // scratch only
        let id = stage
            .lock()
            .unwrap()
            .insert(1, "dirty".into(), false)
            .unwrap();
        // A future dirty timestamp makes this independent of test scheduling.
        stage.lock().unwrap().items.get_mut(&id).unwrap().dirty =
            Instant::now() + Duration::from_secs(60);
        assert_eq!(flush(false).unwrap(), 0); // not ready
        assert_eq!(safe(&flush(true).unwrap_err())["code"], "upload_busy");
        stage.lock().unwrap().items.get_mut(&id).unwrap().dirty =
            Instant::now() - Duration::from_secs(1);
        assert_eq!(safe(&flush(false).unwrap_err())["code"], "upload_busy");
        assert!(stage.lock().unwrap().items[&id].pending.is_none());
        assert_eq!(
            safe(&daemon.cleanup(false).unwrap_err())["code"],
            "upload_busy"
        );
        assert!(daemon.session.lock().unwrap().stage.is_some());
        assert_eq!(
            safe(&daemon.call("unmount", &mut json!({})).unwrap_err())["code"],
            "upload_busy"
        );
        assert!(stage.lock().unwrap().items.contains_key(&id));
        // Read-only refusal takes precedence over cooldown. Unmount succeeds while
        // preserving staged data; background flushing remains a no-op.
        assert!(
            daemon
                .events
                .set_read_only(daemon.events.credential_epoch())
        );
        assert_eq!(
            Overlay::flush(&stage, &daemon.state, &daemon.upload_cooldown, false).unwrap(),
            0
        );
        assert!(daemon.call("unmount", &mut json!({})).is_ok());
        assert!(stage.lock().unwrap().items.contains_key(&id));
        stage.lock().unwrap().items.clear();
        assert!(daemon.call("unmount", &mut json!({})).is_ok());
    }

    #[test]
    fn lane_retirement_and_late_denial_keep_only_shared_timing() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = Daemon::open(&tmp.path().join("state")).unwrap();
        let retired = daemon.clone();
        let lane = retired.durable_lane();
        daemon.cancel_all().unwrap();
        assert!(lane.is_retired());
        let result: Result<()> = Err(SsyncError::UploadBusy {
            retry_after: Some(std::time::Duration::from_secs(60)),
        }
        .into());
        retired.upload_cooldown.observe(&result);
        assert!(daemon.upload_cooldown.check().is_err());
        daemon.cancel_all().unwrap();
        assert!(daemon.upload_cooldown.check().is_err());
        // No cooldown file, credentials, URL, key or source association was written.
        assert!(!daemon.state.dir.join(durable::SOURCE_DB).exists());
    }
}

struct FolderSyncConfig {
    generation: u64,
    root: std::path::PathBuf,
    remote_id: String,
    root_identity: crate::folder_sync::RootIdentity,
}

#[derive(Default)]
struct Session {
    space_reserve: u64,
    closing: bool,
    stage: Option<Shared>,
    workers: Option<Workers>,
    mount: Option<Mount>,
    folder_sync: Option<FolderSyncConfig>,
    folder_sync_generation: u64,
    known_folder_sync_roots: std::collections::HashMap<PathBuf, crate::folder_sync::RootIdentity>,
}
impl Daemon {
    pub fn open(path: &Path) -> Result<Self> {
        let state = State::open(path)?;
        let events = Events::new(state.vault.state());
        Ok(Self {
            state,
            events,
            uploads: Default::default(),
            exports: Default::default(),
            limits: Default::default(),
            partial_export: Default::default(),
            session: Default::default(),
            maintenance_cancel: Default::default(),
            durable: Default::default(),
            policy: Default::default(),
            network: Default::default(),
            upload_cooldown: Default::default(),
        })
    }
    fn unlocked(&self) -> Result<Shared> {
        self.session.lock().unwrap().stage.clone().ok_or_else(|| {
            if self.state.vault.state() == VaultState::NotConfigured {
                SsyncError::NotConfigured
            } else {
                SsyncError::Locked
            }
            .into()
        })
    }
    fn start(&mut self) -> Result<()> {
        let mut session = self.session.lock().unwrap();
        if session.closing {
            return Err(SsyncError::Cancelled.into());
        }
        self.state.vault.set_space_reserve(session.space_reserve)?;
        if session.stage.is_some() {
            self.events.reset(json!({}), true);
            return Ok(());
        }
        let c = self.state.credentials()?;
        ssync_writer::validate_existing_state(&self.state.dir, c.id, &c.master.local_key())?;
        let stage = Arc::new(Mutex::new(Overlay::new(self.events.clone())?));
        self.events.reset(json!({"vault_state":"unlocked","server_url":c.url,"device_name":c.device,"head_seq":c.head}), false);
        session.stage = Some(stage);
        drop(session);
        // Lock cleared Core's session-local transfer policy, network class and rate
        // limits. Reapply the last values before any worker or run can start.
        durable::reapply(self)?;
        Ok(())
    }
    fn start_workers(&self) {
        let folder_sync_cfg = {
            let mut session = self.session.lock().unwrap();
            if session.workers.is_some() {
                return;
            }
            let Some(stage) = &session.stage else {
                return;
            };
            let workers = Workers::start(
                self.events.clone(),
                self.state.clone(),
                stage.clone(),
                self.upload_cooldown.clone(),
            );
            session.workers = Some(workers);
            session.folder_sync_generation += 1;
            let generation = session.folder_sync_generation;
            session.folder_sync.as_mut().map(|c| {
                c.generation = generation;
                (
                    c.generation,
                    c.root.clone(),
                    c.remote_id.clone(),
                    c.root_identity,
                )
            })
        };

        let Some((generation, root, remote_id, expected_id)) = folder_sync_cfg else {
            return;
        };

        // Verify root identity and start FolderSyncWorker (including blocking
        // startup receive/failure join) outside the session lock.
        match crate::folder_sync::verify_root_dir(&root) {
            Ok(id) if id == expected_id => {
                match crate::folder_sync::FolderSyncWorker::start_with_watch(
                    self.state.vault.clone(),
                    root.clone(),
                    remote_id,
                    ssync_core::folder_sync::Selection::default(),
                    crate::folder_sync::PassCancelState::new(),
                    Some(expected_id),
                ) {
                    Ok(worker) => {
                        let stale_join = {
                            let mut session = self.session.lock().unwrap();
                            let still_matches = session.folder_sync.as_ref().is_some_and(|c| {
                                c.generation == generation
                                    && c.root == root
                                    && c.root_identity == expected_id
                            });
                            if still_matches && let Some(workers) = session.workers.as_mut() {
                                workers.install_folder_sync(worker)
                            } else {
                                Some(worker.begin_stop())
                            }
                        };
                        if let Some(join) = stale_join {
                            join.join();
                        }
                    }
                    Err(e) => {
                        event("error", safe(&e));
                    }
                }
            }
            Ok(_) => {
                // Preserve session.folder_sync so subsequent same-path
                // reconfigure/start also refuses the substituted root.
                event(
                    "error",
                    safe(&crate::error::Code::FOLDER_SYNC_ROOT_REPLACED.into()),
                );
            }
            Err(e) => {
                event("error", safe(&e.into()));
            }
        }
    }

    /// A root conflicts when the enrolled config or a previously known
    /// enrollment pins the same canonical path to a different directory
    /// identity: the enrolled directory was replaced.
    fn folder_sync_root_conflicts(
        session: &Session,
        canonical_root: &std::path::Path,
        root_identity: crate::folder_sync::RootIdentity,
    ) -> bool {
        let replaced_config = session.folder_sync.as_ref().is_some_and(|existing| {
            existing.root == canonical_root && existing.root_identity != root_identity
        });
        let replaced_known = session
            .known_folder_sync_roots
            .get(canonical_root)
            .is_some_and(|&known_identity| known_identity != root_identity);
        replaced_config || replaced_known
    }

    pub fn configure_folder_sync(
        &self,
        root: std::path::PathBuf,
        remote_id: String,
        selection: ssync_core::folder_sync::Selection,
    ) -> Result<()> {
        let (canonical_root, root_identity) = crate::folder_sync::canonical_root_path(&root)?;
        let workers_active = {
            let session = self.session.lock().unwrap();
            if Self::folder_sync_root_conflicts(&session, &canonical_root, root_identity) {
                return Err(crate::error::Code::FOLDER_SYNC_ROOT_REPLACED.into());
            }
            session.workers.is_some()
        };
        if !workers_active {
            // No workers (locked vault): enroll without starting a worker;
            // unlocking restarts it from session.folder_sync.
            let mut session = self.session.lock().unwrap();
            if Self::folder_sync_root_conflicts(&session, &canonical_root, root_identity) {
                return Err(crate::error::Code::FOLDER_SYNC_ROOT_REPLACED.into());
            }
            session.folder_sync_generation += 1;
            let generation = session.folder_sync_generation;
            session
                .known_folder_sync_roots
                .insert(canonical_root.clone(), root_identity);
            session.folder_sync = Some(FolderSyncConfig {
                generation,
                root: canonical_root.clone(),
                remote_id: remote_id.clone(),
                root_identity,
            });
            return Ok(());
        }
        // Start the replacement before retiring the previous worker or
        // enrolling anything: a failed start must preserve the previous active
        // worker and leave session.folder_sync / known_folder_sync_roots
        // untouched. Engine open takes no lock; until the retired worker is
        // joined, a replacement pass contending for the per-vault folder-sync
        // flock fails retryably and is re-armed by the watch.
        let worker = crate::folder_sync::FolderSyncWorker::start_with_watch(
            self.state.vault.clone(),
            canonical_root.clone(),
            remote_id.clone(),
            selection,
            crate::folder_sync::PassCancelState::new(),
            Some(root_identity),
        )
        .inspect_err(|e| event("error", safe(e)))?;
        // Enrollment under the session lock; teardown and join outside it: an
        // in-flight pass must release the per-vault folder-sync flock before
        // the replacement's passes settle, and the session mutex must never
        // wait on a worker.
        let (retired, stale_join, conflict) = {
            let mut session = self.session.lock().unwrap();
            // Re-admit under the lock: a concurrent configure may have enrolled
            // this canonical path with a different identity meanwhile.
            if Self::folder_sync_root_conflicts(&session, &canonical_root, root_identity) {
                (None, Some(worker.begin_stop()), true)
            } else {
                let retired = session
                    .workers
                    .as_mut()
                    .and_then(Workers::retire_folder_sync);
                session.folder_sync_generation += 1;
                let generation = session.folder_sync_generation;
                session
                    .known_folder_sync_roots
                    .insert(canonical_root.clone(), root_identity);
                session.folder_sync = Some(FolderSyncConfig {
                    generation,
                    root: canonical_root.clone(),
                    remote_id,
                    root_identity,
                });
                // A worker has no owner without a Workers set (a concurrent
                // lock/reset tore it down): stop it and keep the enrollment.
                let stale_join = match session.workers.as_mut() {
                    Some(workers) => workers.install_folder_sync(worker),
                    None => Some(worker.begin_stop()),
                };
                (retired, stale_join, false)
            }
        };
        if let Some(join) = retired {
            join.join();
        }
        if let Some(join) = stale_join {
            join.join();
        }
        if conflict {
            return Err(crate::error::Code::FOLDER_SYNC_ROOT_REPLACED.into());
        }
        Ok(())
    }
    fn start_or_lock(&mut self) -> Result<()> {
        if let Err(e) = self.start() {
            self.state.vault.lock()?;
            self.locked_status();
            return Err(e);
        }
        Ok(())
    }
    fn sync(&self) -> Result<Value> {
        self.unlocked()?;
        let epoch = self.events.credential_epoch();
        self.events.update_for_epoch(epoch, json!({"syncing":true}));
        let r = self.state.sync_now();
        self.events.update_for_epoch(epoch, json!({"syncing":false}));
        let r = r?;
        self.events.synced_for_epoch(epoch, &r);
        Ok(sync_value(&r))
    }
    fn mount(&mut self, p: &Value) -> Result<Value> {
        let stage = self.unlocked()?;
        let mut session = self.session.lock().unwrap();
        if session.closing {
            return Err(SsyncError::Cancelled.into());
        }
        if session.mount.is_some() {
            return Err(Code("already_mounted").into());
        }
        let mode = MountMode::parse(p.get("mount_mode"))?;
        let path = match p.get("mount_path") {
            Some(Value::String(s)) if !s.is_empty() => PathBuf::from(s),
            None | Some(Value::Null) => std::env::home_dir().ok_or_else(invalid)?.join("sSync"),
            _ => return Err(invalid()),
        };
        let mount = Mount::start(&self.state, stage, &path, mode)?;
        let data = json!({"mounted":true,"mount_path":mount.path,"mount_mode":mount.mode.as_str()});
        session.mount = Some(mount);
        self.events.update(data.clone());
        event("mount_changed", data.clone());
        Ok(data)
    }
    fn unmount(&self, session: &mut Session) -> Result<()> {
        if let Some(m) = &session.mount {
            m.unmount()?;
            session.mount = None;
            if let Some(stage) = &session.stage {
                stage.lock().unwrap().discard_scratch()
            }
            let data = json!({"mounted":false,"mount_path":null,"mount_mode":null});
            self.events.update(data.clone());
            event("mount_changed", data);
        }
        Ok(())
    }
    fn locked_status(&self) {
        self.events.reset(json!({"vault_state":if self.state.vault.state()==VaultState::NotConfigured{"not_configured"}else{"locked"},"server_url":null,"device_name":null,"head_seq":0,"pending_uploads":0,"syncing":false,"pin_count":null,"trash_count":null,"storage":null}), false);
    }
    pub fn register_transfer(&self, p: &Value, export: bool) -> Result<TransferJob> {
        if !p.is_object() {
            return Err(invalid());
        }
        if export {
            if p.get("job_id").is_some() {
                explorer::required(p, "job_id")?;
            }
            self.exports.register(p)
        } else {
            self.uploads.register(p)
        }
    }
    pub fn observe(&self, result: &Result<Value>) {
        if result.as_ref().is_err_and(crate::error::forbidden) {
            self.events.set_read_only(self.events.credential_epoch());
        }
    }
    pub fn durable_lane(&self) -> durable::DurableLane {
        self.durable.lock().unwrap().clone()
    }
    pub fn set_locking(&self, locking: bool) {
        self.events.set_locking(locking);
    }
    pub(crate) fn note_catalog_changed(&self) {
        self.events.bump_catalog_change();
    }
    pub fn cancel_all(&self) -> Result<()> {
        self.maintenance_cancel.lock().unwrap().cancel();
        self.uploads.cancel(None);
        self.exports.cancel(None);
        // Claim and settle together on every lifecycle path, including reset and
        // the second retirement after dispatch's FIFO barrier. Never wait for PUT.
        let run = std::mem::take(&mut *self.durable.lock().unwrap()).retire();
        if let Some(id) = run {
            crate::reply(id, Err(SsyncError::Cancelled.into()))?;
        }
        Ok(())
    }
    pub fn cleanup(&self, closing: bool) -> Result<()> {
        self.events.set_locking(true);
        struct ResetLocking<'a>(&'a Events);
        impl Drop for ResetLocking<'_> {
            fn drop(&mut self) {
                self.0.set_locking(false);
            }
        }
        let _reset_locking = ResetLocking(&self.events);
        // A closed output pipe must not prevent vault/mount cleanup.
        let cancelled = self.cancel_all();
        self.state.vault.set_checkpoint_trust(false);
        self.partial_export.discard();
        let mut session = self.session.lock().unwrap();
        session.closing |= closing;
        // umount drains the kernel's write cache. On an explicit lock, retain
        // unacknowledged uploads and report failure rather than lose user data.
        if let Some(m) = &session.mount {
            m.purge_cache();
        }
        let um = self.unmount(&mut session);
        // In-flight requests retain their cancelled token; subsequent requests
        // check session state after this cleanup releases the session mutex.
        *self.maintenance_cancel.lock().unwrap() = Default::default();
        if !closing && um.is_err() {
            return um;
        }
        let flushed = session
            .stage
            .as_ref()
            .map(|s| Overlay::flush(s, &self.state, &self.upload_cooldown, true))
            .transpose();
        // A read-only token can never send pending Finder writes, and the app restarts the
        // helper on a refused lock (losing them silently anyway). Lock cleanly instead; the
        // refusal was already reported once as an error event and through status.read_only.
        let flushed = match flushed {
            Err(e) if crate::error::forbidden(&e) => Ok(None),
            r => r,
        };
        if !closing && let Err(e) = flushed {
            return Err(e);
        }
        let workers_join = session.workers.take().map(Workers::begin_stop);
        session.folder_sync_generation += 1;
        session.stage = None;
        session.mount = None;
        let lock = self.state.vault.lock();
        self.locked_status();
        drop(session);
        if let Some(w) = workers_join {
            w.join();
        }
        um?;
        lock?;
        flushed?;
        cancelled
    }
    fn setup(&mut self, p: &mut Value, create: bool) -> Result<Value> {
        if self.state.vault.state() != VaultState::NotConfigured {
            return Err(invalid());
        }
        // Not configured means Core holds no transfer job. An association store found here is a
        // leftover of a reset that died between Core's store removal and ours; it describes
        // nothing and would be unopenable under the next vault's key.
        durable::forget_sources(&self.state.dir)?;
        let trust_checkpoint = !create && boolean(p, "trust_checkpoint", false)?;
        let url = take(p, "url")?;
        let mut token = Zeroizing::new(take(p, "token")?);
        let device = take(p, "device_name")?;
        let mut password = Zeroizing::new(take(p, "password")?);
        let new = if create {
            let remote = ImportRetries::new(HttpRemote::new(&url, &token)?);
            let (writer, key) = match Writer::create(&remote, &password) {
                Ok(created) => created,
                // Unlike a lost acknowledgement, §2's refusal is definitive.
                Err(ssync_writer::Error::UnconfirmedCreate {
                    cause: ssync_net::RemoteError::Forbidden,
                    ..
                }) => return Err(Code::FORBIDDEN.into()),
                Err(ssync_writer::Error::UnconfirmedCreate {
                    vault,
                    served,
                    key,
                    cause,
                }) => {
                    let mut out = json!({"vault_id":hex::encode(vault),"unconfirmed":true,
                        "served_vault_id":served.map(hex::encode),"warning":safe(&cause.into())["message"]});
                    out["recovery_key"] = Value::String(std::mem::take(&mut *key.to_text()));
                    return Ok(out);
                }
                Err(e) => return Err(e.into()),
            };
            Some((hex::encode(writer.vault_id()), key.to_text()))
        } else {
            None
        };
        let setup = (|| -> Result<()> {
            self.state
                .vault
                .configure(url, std::mem::take(&mut *token), device)?;
            if let Some((_, key)) = &new {
                self.state.vault.unlock_with_recovery_key(key.to_string())?
            } else {
                self.state
                    .vault
                    .unlock_with_password(std::mem::take(&mut *password))?
            }
            self.start_or_lock()?;
            Ok(())
        })();
        if let Some((id, mut key)) = new {
            // The remote creation succeeded. Never lose its one-time recovery key to a local I/O failure.
            if let Err(e) = setup {
                event("error", safe(&e));
            } else {
                self.start_workers();
            }
            let mut out = json!({"vault_id":id,"unconfirmed":false});
            out["recovery_key"] = Value::String(std::mem::take(&mut *key));
            return Ok(out);
        }
        setup?;
        self.state.vault.set_checkpoint_trust(trust_checkpoint);
        let sync = self.sync();
        self.start_workers();
        Ok(json!({"head_seq":sync?["head_seq"]}))
    }
    pub(crate) fn check_upload_admission(&self) -> Result<()> {
        self.upload_cooldown.check_state(&self.state)
    }
    fn import(&self, p: &mut Value) -> Result<Value> {
        self.unlocked()?;
        self.check_upload_admission()?;
        let path = PathBuf::from(take(p, "local_path")?);
        let to = take(p, "remote_dir")?;
        let jobs = p.get("jobs").map_or(Ok(16), |v| {
            v.as_u64()
                .filter(|n| (1..=256).contains(n))
                .ok_or_else(invalid)
        })? as usize;
        let thumbnails = boolean(p, "thumbnails", true)?;
        let compression = import_compression(p)?;
        let c = self.state.credentials()?;
        let job = hex::encode(random_id()?);
        let last = Mutex::new(Progress::default());
        progress(&job, "preparing", &last.lock().unwrap());
        let result = (|| -> Result<_> {
            let m = path.symlink_metadata()?;
            let (files, unchanged, dirs, failed, skipped) = if m.is_dir() {
                let opts = import_options(to, jobs, thumbnails, compression, c.device.clone());
                let r = ImportSource::open(&path)?.import_with_session(
                    &c.remote,
                    &c.master,
                    c.id,
                    &self.state.dir,
                    &opts,
                    |p| {
                        progress(
                            &job,
                            if p.totals_known {
                                "uploading"
                            } else {
                                "preparing"
                            },
                            p,
                        );
                        last.lock().unwrap().clone_from(p);
                    },
                )?;
                (
                    r.imported_files,
                    r.unchanged_files,
                    r.created_directories,
                    r.failed.len(),
                    r.skipped.len(),
                )
            } else if m.is_file() {
                // Regular files always use the raw v1 single-file writer regardless of `compression`.
                let dirs = commit::single(&self.state, &c, &path, &to, &job, &self.events)?;
                *last.lock().unwrap() = Progress {
                    files_total: 1,
                    files_done: 1,
                    bytes_total: m.len(),
                    bytes_done: m.len(),
                    ..Default::default()
                };
                (1, 0, dirs, 0, 0)
            } else {
                return Err(invalid());
            };
            progress(&job, "committing", &last.lock().unwrap());
            self.sync()?;
            Ok(
                json!({"job_id":job,"imported_files":files,"unchanged_files":unchanged,"created_directories":dirs,"failed_count":failed,"skipped_count":skipped}),
            )
        })();
        self.upload_cooldown.observe(&result);
        progress(
            &job,
            if result.is_ok() { "done" } else { "failed" },
            &last.into_inner().unwrap(),
        );
        result
    }
    pub fn call(&mut self, method: &str, p: &mut Value) -> Result<Value> {
        if !p.is_object() {
            return Err(invalid());
        }
        let v = &self.state.vault;
        match method {
            "check_upload_conflicts" => self.conflicts(p),
            "cancel_upload" => {
                Ok(json!({"cancelled":self.uploads.cancel(explorer::optional(p,"job_id")?)}))
            }
            "cancel_export" => {
                Ok(json!({"cancelled":self.exports.cancel(explorer::optional(p,"job_id")?)}))
            }
            "set_transfer_limits" => {
                let up = browse::number(p, "max_upload_bps", Some(0))?;
                let down = browse::number(p, "max_download_bps", Some(0))?;
                self.limits.set(up, down);
                // One acknowledged limit paces both lanes: the legacy importer reads these
                // atomics, the durable queue reads Core's budget. While unlocked, push now;
                // `start` reapplies the stored values after every unlock.
                if self.session.lock().unwrap().stage.is_some() {
                    v.set_transfer_limits(up, down)?;
                }
                Ok(json!({"max_upload_bps":up,"max_download_bps":down}))
            }
            "server_stats"
            | "managed_sweep_pending"
            | "managed_sweep_preview"
            | "managed_sweep_confirm"
            | "managed_sweep_cancel" => {
                let cancel = self.maintenance_cancel.lock().unwrap().clone();
                self.unlocked()?;
                check_cancel(&cancel)?;
                let result = if method == "server_stats" {
                    self.server_stats(&cancel)
                } else {
                    self.managed_sweep(method, p, &cancel)
                };
                check_cancel(&cancel)?;
                result
            }
            "read_file_range" => {
                self.unlocked()?;
                browse::range(v, p)
            }
            "create_folder" => self.create_folder(p),
            "rename_node" => self.rename_node(p),
            "delete_nodes" => self.delete_nodes(p),
            "move_nodes" => self.move_nodes(p),
            "version_history_limit" => self.version_history_limit(),
            "set_version_history_limit" => self.set_version_history_limit(p),
            "trash_nodes" => self.trash_nodes(p),
            "list_trash" => {
                self.unlocked()?;
                history::list_trash(v, p)
            }
            "restore_trash_nodes" => self.restore_trash_nodes(p),
            "purge_trash_nodes" => self.purge_trash_nodes(p),
            "empty_trash" => self.empty_trash(),
            "list_node_versions" => {
                self.unlocked()?;
                history::list_node_versions(v, p)
            }
            "list_deleted_nodes" => {
                self.unlocked()?;
                history::list_deleted_nodes(v, p)
            }
            "restore_node_version" => self.restore_node_version(p),
            "read_node_version_preview" => {
                self.unlocked()?;
                history::read_node_version_preview(v, p)
            }
            "export_node_version" => {
                self.unlocked()?;
                let id = take(p, "id")?;
                let version_seq = browse::number(p, "version_seq", None)?;
                let dest_path = take(p, "dest_path")?;
                v.export_node_version(id, version_seq, dest_path)?;
                Ok(json!({"ok":true}))
            }
            "list_children" => browse::children(v, p),
            "get_node" => Ok(browse::node(v.get_node(take(p, "id")?)?)),
            "ancestors" => browse::ancestors(v, p),
            "search" => browse::search(v, p),
            "thumbnail" => Ok(
                json!({"data_b64":v.thumbnail(take(p,"id")?)?.map(|bytes| BASE64.encode(&bytes))}),
            ),
            "read_file_preview" => browse::preview(v, p),
            "export_file" => {
                v.export_file(take(p, "id")?, take(p, "dest_path")?)?;
                Ok(json!({"ok":true}))
            }
            "set_pinned" => {
                let id = take(p, "id")?;
                v.set_pinned(
                    id.clone(),
                    p.get("pinned")
                        .and_then(Value::as_bool)
                        .ok_or_else(invalid)?,
                )?;
                let patch =
                    json!({"pin_count":v.pin_count()?,"storage":cached_storage(&self.state)?});
                self.events.update(patch);
                Ok(browse::node(v.get_node(id)?))
            }
            "list_pins" => browse::pins(v, p),
            "pin_download_step" => {
                let r = v.pin_download_step(browse::number(p, "max_bytes", Some(16 << 20))?)?;
                Ok(
                    json!({"downloaded_bytes":r.downloaded_bytes,"stored_bytes":r.stored_bytes,"remaining_bytes":r.remaining_bytes,"remaining_files":r.remaining_files,"failed_files":r.failed_files,"done":r.done}),
                )
            }
            "set_space_reserve" => {
                let bytes = browse::number(p, "bytes", None)?;
                let mut s = self.session.lock().unwrap();
                if s.stage.is_some() {
                    v.set_space_reserve(bytes)?;
                }
                s.space_reserve = bytes;
                Ok(json!({"reserve_bytes":bytes}))
            }
            "evict_cache" => {
                Ok(json!({"freed_bytes":v.evict_cache(browse::number(p,"bytes_to_free",None)?)?}))
            }
            "change_password" => self.change_password(p),
            "rotate_recovery_key" => self.rotate_recovery_key(p),
            "update_connection" => {
                self.unlocked()?;
                let url = take(p, "url")?;
                let mut token = Zeroizing::new(take(p, "token")?);
                let device = take(p, "device_name")?;
                let url = HttpRemote::new(&url, &token)?.normalized_url();
                if !v
                    .probe_server(url.clone(), token.to_string())?
                    .vault_initialized
                {
                    return Err(invalid());
                }
                v.configure(url, std::mem::take(&mut *token), device)?;
                let c = self.state.credentials()?;
                let result = json!({"server_url":c.url,"device_name":c.device});
                // Lock may have retired this session during the probe or credential reload.
                if !self.events.reset(result.clone(), true) {
                    return Err(SsyncError::Locked.into());
                }
                Ok(result)
            }
            "status" => {
                let mut s = self.events.status();
                let (unlocked, reserve) = {
                    let session = self.session.lock().unwrap();
                    (session.stage.is_some(), session.space_reserve)
                };
                s["free_bytes"] = json!(
                    rustix::fs::statvfs(&self.state.dir)
                        .ok()
                        .and_then(|s| s.f_bavail.checked_mul(s.f_frsize))
                );
                s["space_reserve_bytes"] = json!(reserve);
                let (up, down) = self.limits.get();
                s["max_upload_bps"] = json!(up);
                s["max_download_bps"] = json!(down);
                s["network_class"] = json!(match *self.network.lock().unwrap() {
                    NetworkClass::Unknown => "unknown",
                    NetworkClass::Offline => "offline",
                    NetworkClass::Wifi => "wifi",
                    NetworkClass::Lan => "lan",
                    NetworkClass::Cellular => "cellular",
                });
                s["transfer_policy"] = match &*self.policy.lock().unwrap() {
                    Some(p) => json!({"paused":p.paused,"wifi_lan_only":p.wifi_lan_only,
                        "windows":p.windows.iter().map(|w|json!({"start_minute":w.start_minute,"end_minute":w.end_minute})).collect::<Vec<_>>()}),
                    None => Value::Null,
                };
                s["pin_count"] = json!(if unlocked { v.pin_count().ok() } else { None });
                s["trash_count"] = json!(if unlocked { v.trash_count().ok() } else { None });
                s["last_sync_at_ms"] =
                    json!(if unlocked { v.last_sync_at_ms().ok().flatten() } else { None });
                s["storage"] = if unlocked {
                    cached_storage(&self.state)?
                } else {
                    Value::Null
                };
                Ok(s)
            }
            "create_device_pairing" => self.create_device_pairing(p),
            "join_with_pairing_uri" => self.join_with_pairing_uri(p),
            "list_devices" => self.list_devices(),
            "revoke_device" => self.revoke_device(p),
            "list_sync_folders" => self.list_sync_folders(),
            "upsert_sync_folder" => self.upsert_sync_folder(p),
            "remove_sync_folder" => self.remove_sync_folder(p),
            "set_sync_folder_enabled" => self.set_sync_folder_enabled(p),
            "run_sync_folder" => self.run_sync_folder(p),
            "probe_server" => {
                let i = self
                    .state
                    .vault
                    .probe_server(take(p, "url")?, take(p, "token")?)?;
                Ok(
                    json!({"server_version":i.server_version,"protocol":i.protocol,"vault_initialized":i.vault_initialized}),
                )
            }
            "configure_and_join" | "init_vault" => self.setup(p, method == "init_vault"),
            "unlock_session_key" | "unlock_recovery_key" | "unlock_password" => {
                let auto = boolean(p, "auto_mount", false)?;
                // Reject a bad mount_mode before unlocking, even without auto_mount.
                MountMode::parse(p.get("mount_mode"))?;
                match method {
                    "unlock_session_key" => {
                        let s = Zeroizing::new(take(p, "session_key_b64")?);
                        self.state.vault.unlock_with_session_key(
                            BASE64.decode(s.as_bytes()).map_err(|_| invalid())?,
                        )?
                    }
                    "unlock_password" => self
                        .state
                        .vault
                        .unlock_with_password(take(p, "password")?)?,
                    _ => self
                        .state
                        .vault
                        .unlock_with_recovery_key(take(p, "recovery_key")?)?,
                }
                self.start_or_lock()?;
                self.start_workers();
                if auto && self.session.lock().unwrap().mount.is_none() {
                    self.mount(p)?;
                }
                let s = self.events.status();
                Ok(
                    json!({"mounted":s["mounted"],"mount_path":s["mount_path"],"mount_mode":s["mount_mode"],"head_seq":s["head_seq"]}),
                )
            }
            "export_session_key" => {
                let key = Zeroizing::new(self.state.vault.export_session_key()?);
                let mut o = json!({});
                o["session_key_b64"] = Value::String(BASE64.encode(&key));
                Ok(o)
            }
            "mount" => self.mount(p),
            "folder_sync_start" => {
                let root = p
                    .get("root")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("missing root"))?;
                let remote_id = p
                    .get("remote_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("default")
                    .to_string();
                self.configure_folder_sync(
                    std::path::PathBuf::from(root),
                    remote_id,
                    ssync_core::folder_sync::Selection::default(),
                )?;
                Ok(json!({ "ok": true }))
            }
            "unmount" => {
                let mut session = self.session.lock().unwrap();
                self.unmount(&mut session)?;
                if let Some(s) = &session.stage {
                    let result = Overlay::flush(s, &self.state, &self.upload_cooldown, true);
                    if let Err(e) = result
                        && !crate::error::forbidden(&e)
                    {
                        // The mount is gone whatever the token role; do not report a read-only
                        // refusal as a failed unmount.
                        return Err(e);
                    }
                }
                Ok(json!({"mounted":false}))
            }
            "sync_now" => self.sync(),
            "import_folder" => self.import(p),
            "flush_uploads" => {
                let stage = self.unlocked()?;
                let result =
                    Overlay::flush(stage.as_ref(), &self.state, &self.upload_cooldown, true);
                let files = result?;
                Ok(json!({"flushed_files":files,"head_seq":self.sync()?["head_seq"]}))
            }
            "storage_stats" => storage(&self.state),
            "clear_cache" => Ok(json!({"freed_bytes":self.state.vault.clear_cache()?})),
            "storage_features" => {
                let f = self.state.vault.storage_features()?;
                Ok(match f {
                    None => json!({"supported":false}),
                    Some(f) => {
                        json!({"supported":true,"checkpoint":f.checkpoint,"max_checkpoint_bytes":f.max_checkpoint_bytes,"gc":f.gc.map(|m|m.to_string()),"gc_sweep":matches!(f.gc, Some(ssync_core::GcMode::Sweep))})
                    }
                })
            }
            "checkpoint_trust" => Ok(json!({"trusted":self.state.vault.checkpoint_trust()})),
            "set_checkpoint_trust" => {
                self.state
                    .vault
                    .set_checkpoint_trust(boolean(p, "allow", false)?);
                Ok(json!({"trusted":self.state.vault.checkpoint_trust()}))
            }
            "checkpoint_publish" | "publish_checkpoint" => {
                let outcome = self.state.vault.publish_checkpoint()?;
                Ok(match outcome {
                    ssync_core::PublishOutcome::Published { seq, .. } => {
                        json!({"outcome":"published","seq":seq})
                    }
                    ssync_core::PublishOutcome::Superseded { seq } => {
                        json!({"outcome":"superseded","seq":seq})
                    }
                    other => json!({"outcome":match other {
                        ssync_core::PublishOutcome::Unsupported => "unsupported",
                        ssync_core::PublishOutcome::Empty => "empty",
                        ssync_core::PublishOutcome::NotCurrent => "not_current",
                        ssync_core::PublishOutcome::Unverified => "unverified",
                        ssync_core::PublishOutcome::Diverged => "diverged",
                        ssync_core::PublishOutcome::TooLarge => "too_large",
                        ssync_core::PublishOutcome::Unresolved => "unresolved",
                        _ => unreachable!(),
                    }}),
                })
            }
            "gc_live_preview" => {
                let preview = self.state.vault.gc_live_preview()?;
                Ok(json!({"live_ids":preview.live_ids,"cursor":preview.cursor}))
            }
            // Versioned GC action contract. An app enables Declare and the stale-head discard
            // only when this answers exactly `GC_ACTIONS_VERSION`; a helper without it (or with
            // another version) gets neither. The versioned method names below are unknown to
            // every earlier helper, which refuses them as `invalid_argument` with no effect.
            "gc_capabilities" => Ok(json!({
                "version": GC_ACTIONS_VERSION,
                "fresh_declare": true,
                "exact_discard": true,
                "cancellable_declare": true,
                "mismatch_recovery_version": GC_MISMATCH_RECOVERY_VERSION,
                "physical_sweep": true,
                "local_compaction": true,
            })),
            "compact_local_store" => {
                self.unlocked()?;
                let r = v.compact_local_store()?;
                Ok(json!({
                    "bytes_before": r.bytes_before,
                    "bytes_after": r.bytes_after,
                    "reclaimed_bytes": r.reclaimed_bytes,
                    "pruned_frames": r.pruned_frames,
                }))
            }
            "gc_declare_for_sweep" => {
                self.unlocked()?;
                gc_inspection(v.gc_declare_for_sweep()?)
            }
            "gc_sweep_plan" => {
                self.unlocked()?;
                let plan_id = explorer::required(p, "plan")?;
                let manifest_digest = explorer::required(p, "manifest_digest")?;
                let request_id = p.get("request_id").and_then(Value::as_str);
                Ok(gc_sweep_outcome_json(v.gc_sweep_plan(
                    plan_id,
                    manifest_digest,
                    request_id,
                )?))
            }
            "gc_declare_and_sweep" => {
                self.unlocked()?;
                Ok(gc_sweep_outcome_json(v.gc_declare_and_sweep()?))
            }
            // A fresh declaration only, through Core's cancellable declare under the session's
            // maintenance token. It stays a FIFO barrier, but lock cancels the token before it
            // waits on the barrier, which aborts the declaration (and closes its connection
            // while a reply is held), so lock is bounded. A pending declaration is refused here
            // after a local read, before any capability probe or GC call, and resumed only by
            // `gc_declare_retry`. This read is a guard, not the atomicity: Core's own call
            // re-validates under its GC lock, never replaces a frozen declaration and fails a
            // stale one closed, so a journal that freezes after the read (e.g. a header change
            // by background sync) is at worst resumed exactly, still cancellably.
            // `gc_declare` is the legacy name of the same call.
            "gc_declare" | "gc_declare_fresh" => {
                let cancel = self.maintenance_cancel.lock().unwrap().clone();
                self.unlocked()?;
                // The local pending refusal comes first, even under a cancelled token: it
                // sends nothing, and the caller learns why. Core checks `cancel` before any
                // lock wait, probe, freeze or send.
                if v.gc_declare_pending()?.is_some() {
                    return Err(SsyncError::Conflict(
                        "a GC declaration is pending; retry or forget it first".into(),
                    )
                    .into());
                }
                let result = v.gc_declare_cancellable(&cancel);
                // Suppress replies from a maintenance session retired during the declaration.
                check_cancel(&cancel)?;
                gc_inspection(result?)
            }
            // Core's scoped, durable declaration identity (docs/GC_PENDING_SNAPSHOT.md). The
            // app never reconstructs it: it displays this snapshot and hands it back verbatim.
            "gc_declare_pending" => {
                self.unlocked()?;
                Ok(json!({"pending":v.gc_declare_pending()?.as_ref().map(gc_snapshot_json)}))
            }
            // Separate local-only recovery contract; never fall back to retry, forget or discard.
            "gc_declare_inspect_mismatch_v1" => {
                self.unlocked()?;
                Ok(json!({"record":v.gc_declare_mismatched()?.map(gc_mismatch_json)}))
            }
            "gc_declare_recover_mismatch_v1" => {
                self.unlocked()?;
                let record = gc_mismatch(p)?;
                let confirmation = record.confirmation.clone();
                v.gc_declare_recover_mismatched(record, &confirmation)?;
                Ok(json!({"recovered":true}))
            }
            "gc_declare_retry" => {
                let cancel = self.maintenance_cancel.lock().unwrap().clone();
                self.unlocked()?;
                check_cancel(&cancel)?;
                let expected = gc_snapshot(p)?;
                let result = v.gc_declare_retry_if_current_cancellable(expected, &cancel);
                // Suppress replies from a maintenance session retired during retry.
                check_cancel(&cancel)?;
                gc_inspection(result?)
            }
            "gc_declare_forget" => {
                self.unlocked()?;
                let expected = gc_snapshot(p)?;
                v.gc_declare_forget_if_current(expected)?;
                Ok(json!({"forgotten":true}))
            }
            // Never Core's unconditional discard. A named discard is Core's atomic
            // compare-and-discard: the identity is re-read and deleted in one journal
            // transaction under the GC lock, with no current-head fence, so a stale-head
            // declaration is removable and a replacement never is. The versioned name
            // requires the snapshot; the legacy name without params stays the old no-op when
            // nothing is frozen and is refused (nothing cleared) when something is.
            "gc_declare_discard" | "gc_declare_discard_exact" => {
                self.unlocked()?;
                const FIELDS: [&str; 5] = ["scope", "generation", "manifest", "request_id", "head"];
                let named = method == "gc_declare_discard_exact"
                    || FIELDS.iter().any(|k| p.get(*k).is_some());
                if named {
                    v.gc_declare_discard_if_current(gc_snapshot(p)?)?;
                } else if v.gc_declare_pending()?.is_some() {
                    return Err(SsyncError::Conflict(
                        "GC discard does not name the pending declaration".into(),
                    )
                    .into());
                }
                Ok(json!({"discarded":true}))
            }
            "lock" => {
                self.cleanup(false)?;
                Ok(json!({"locked":true}))
            }
            "reset" => {
                self.cleanup(false)?;
                let reset_result = self.state.vault.reset();
                // The folder sync enrollment belongs to the erased vault: clear it
                // as soon as the vault header is gone (NotConfigured), even if
                // vault.reset() itself fails during subsequent blob/store cleanup.
                // If vault.reset() fails before erasing the header, preserve enrollment.
                if reset_result.is_ok() || self.state.vault.state() == VaultState::NotConfigured {
                    let mut session = self.session.lock().unwrap();
                    session.folder_sync = None;
                    session.known_folder_sync_roots.clear();
                }
                reset_result?;
                for n in [
                    "writer.db",
                    "writer.db-wal",
                    "writer.db-shm",
                    "writer.db-journal",
                    "pending.db",
                    "pending.db-wal",
                    "pending.db-shm",
                    "pending.db-journal",
                ] {
                    match fs::remove_file(self.state.dir.join(n)) {
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                        r => r?,
                    }
                }
                // The association store belongs to the Core store just removed: it must not
                // survive the erase, or the next vault cannot open it (and must never serve it).
                durable::forget_sources(&self.state.dir)?;
                *self.policy.lock().unwrap() = None;
                *self.network.lock().unwrap() = NetworkClass::Unknown;
                self.locked_status();
                Ok(json!({"reset":true}))
            }
            "transfer_list"
            | "set_active_folder"
            | "active_folder"
            | "set_transfer_policy"
            | "set_network_class"
            | "transfer_policy_block" => durable::call(self, method, p),
            "shutdown" => {
                self.cleanup(true)?;
                Ok(json!({"ok":true}))
            }
            _ => Err(invalid()),
        }
    }
}

#[cfg(test)]
mod import_options_tests {
    use super::{import_compression, import_options};
    use serde_json::json;

    #[test]
    fn import_compression_defaults_to_core_and_honors_override() {
        let core_default = ssync_writer::ImportOptions::default().compression;
        assert_eq!(import_compression(&json!({})).unwrap(), core_default);
        assert!(!import_compression(&json!({"compression": false})).unwrap());
        assert!(import_compression(&json!({"compression": true})).unwrap());
        assert!(import_compression(&json!({"compression": "yes"})).is_err());
    }

    #[test]
    fn import_options_pass_compression_and_other_import_settings() {
        let raw = import_options("/target".into(), 3, false, false, "mac".into());
        assert!(!raw.compression);
        assert_eq!(raw.to, "/target");
        assert_eq!(raw.jobs, 3);
        assert!(!raw.thumbnails);
        assert_eq!(raw.device_name, "mac");
        assert!(!raw.repair);
        assert!(!raw.batch_small);
        assert_eq!(
            raw.batch_small,
            ssync_writer::ImportOptions::default().batch_small
        );
    }

    #[test]
    fn folder_sync_generation_fences_same_root_obsolete_startup() {
        let mut session = super::Session::default();
        let root = std::path::PathBuf::from("/tmp/sync_root_gen_test");
        let identity = crate::folder_sync::RootIdentity { dev: 1, ino: 42 };
        session.folder_sync_generation += 1;
        let gen1 = session.folder_sync_generation;
        session.folder_sync = Some(super::FolderSyncConfig {
            generation: gen1,
            root: root.clone(),
            remote_id: "0".repeat(32),
            root_identity: identity,
        });

        // Supersede with the exact same root and identity.
        session.folder_sync_generation += 1;
        let gen2 = session.folder_sync_generation;
        session.folder_sync = Some(super::FolderSyncConfig {
            generation: gen2,
            root: root.clone(),
            remote_id: "0".repeat(32),
            root_identity: identity,
        });

        let stale_matches = session
            .folder_sync
            .as_ref()
            .is_some_and(|c| c.generation == gen1 && c.root == root && c.root_identity == identity);
        assert!(
            !stale_matches,
            "obsolete generation {gen1} must not match {gen2}"
        );

        let current_matches = session
            .folder_sync
            .as_ref()
            .is_some_and(|c| c.generation == gen2 && c.root == root && c.root_identity == identity);
        assert!(current_matches, "current generation {gen2} must match");
    }
}
