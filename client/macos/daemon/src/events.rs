use serde_json::{Value, json};
use ssync_core::{SyncResult, VaultState};
use std::{
    io::{self, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(i64::MAX as u64)) as u64
}

pub fn send(v: &Value) -> io::Result<()> {
    // Keep the complete NDJSON line atomic across workers. Recovery and session
    // key replies must also erase their serialized representation on write failure.
    let mut line = zeroize::Zeroizing::new(Vec::with_capacity(1024));
    serde_json::to_writer(&mut *line, v)?;
    line.push(b'\n');
    let mut w = io::stdout().lock();
    w.write_all(&line)?;
    w.flush()
}
pub fn event(name: &str, mut data: Value) {
    // Locations are available in solicited RPC replies, never in broadcasts.
    for key in ["server_url", "mount_path"] {
        if let Some(location) = data.get_mut(key) {
            *location = Value::Null;
        }
    }
    let _ = send(&json!({"event":name,"data":data}));
}
pub fn sync_value(r: &SyncResult) -> Value {
    json!({"head_seq":r.head_seq,"applied_records":r.applied_records,"rejected_records":r.rejected_records,"changed":r.changed})
}
#[derive(Clone)]
pub struct Events(Arc<Inner>);
struct Inner {
    status: Mutex<Snapshot>,
    read_only: AtomicBool,
    locking: AtomicBool,
    catalog_change_ms: AtomicU64,
}
struct Snapshot {
    data: Value,
    credential_epoch: u64,
}
impl Events {
    pub fn new(state: VaultState) -> Self {
        Self(Arc::new(Inner {
            status: Mutex::new(Snapshot {
                credential_epoch: 0,
                data: json!({"vault_state":match state {VaultState::NotConfigured=>"not_configured",VaultState::Locked=>"locked",VaultState::Unlocked=>"unlocked"},"read_only":false,"mounted":false,"mount_path":null,"mount_mode":null,"server_url":null,"device_name":null,"head_seq":0,"pending_uploads":0,"syncing":false}),
            }),
            read_only: Default::default(),
            locking: Default::default(),
            catalog_change_ms: AtomicU64::new(now_ms()),
        }))
    }
    pub fn bump_catalog_change(&self) -> u64 {
        let wall = now_ms();
        let mut cur = self.0.catalog_change_ms.load(Ordering::Acquire);
        loop {
            let next = wall.max(cur.saturating_add(1)).min(i64::MAX as u64);
            match self.0.catalog_change_ms.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return next,
                Err(actual) => cur = actual,
            }
        }
    }
    #[allow(dead_code)]
    pub fn catalog_change_ms(&self) -> i64 {
        self.0.catalog_change_ms.load(Ordering::Acquire) as i64
    }
    pub fn set_locking(&self, locking: bool) {
        self.0.locking.store(locking, Ordering::Release);
        if locking {
            let mut s = self.0.status.lock().unwrap();
            if s.data["vault_state"] == "unlocked" && s.data["syncing"] == json!(true) {
                s.data["syncing"] = json!(false);
            }
        }
    }
    pub fn is_locking(&self) -> bool {
        self.0.locking.load(Ordering::Acquire)
    }
    pub fn read_only(&self) -> bool {
        self.0.read_only.load(Ordering::Acquire)
    }
    pub fn credential_epoch(&self) -> u64 {
        self.0.status.lock().unwrap().credential_epoch
    }
    pub fn set_read_only(&self, epoch: u64) -> bool {
        let mut s = self.0.status.lock().unwrap();
        // A refusal from an old connection must not pause the new writer.
        if s.credential_epoch != epoch
            || s.data["vault_state"] == "locked"
            || self.0.read_only.swap(true, Ordering::AcqRel)
        {
            return false;
        }
        s.data["read_only"] = json!(true);
        event("state_changed", s.data.clone());
        true
    }
    #[allow(dead_code)]
    pub fn initialize_unlocked(&self, patch: Value) -> bool {
        let mut s = self.0.status.lock().unwrap();
        if self.is_locking() {
            return false;
        }
        s.credential_epoch += 1;
        self.0.read_only.store(false, Ordering::Release);
        s.data["read_only"] = json!(false);
        s.data
            .as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        self.bump_catalog_change();
        event("state_changed", s.data.clone());
        true
    }
    pub fn reset(&self, patch: Value, unlocked_only: bool) -> bool {
        self.patch(patch, unlocked_only, true)
    }
    pub fn status(&self) -> Value {
        self.0.status.lock().unwrap().data.clone()
    }
    pub fn update(&self, patch: Value) {
        self.patch(patch, true, false);
    }
    pub fn update_unlocked(&self, patch: Value) -> bool {
        self.patch(patch, true, false)
    }
    pub fn update_for_epoch(&self, epoch: u64, patch: Value) -> bool {
        if self.is_locking() {
            return false;
        }
        let mut s = self.0.status.lock().unwrap();
        if s.credential_epoch != epoch || s.data["vault_state"] != "unlocked" || self.is_locking() {
            return false;
        }
        let touches_catalog = patch
            .as_object()
            .is_some_and(|m| {
                m.contains_key("head_seq")
                    || m.contains_key("trash_count")
                    || m.contains_key("pending_uploads")
            });
        s.data
            .as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        if touches_catalog {
            self.bump_catalog_change();
        }
        event("state_changed", s.data.clone());
        true
    }
    fn patch(&self, patch: Value, unlocked_only: bool, reset: bool) -> bool {
        let mut s = self.0.status.lock().unwrap();
        if unlocked_only && (s.data["vault_state"] != "unlocked" || self.is_locking()) {
            return false;
        }
        if reset {
            s.credential_epoch += 1;
            self.0.read_only.store(false, Ordering::Release);
            self.0.locking.store(false, Ordering::Release);
            s.data["read_only"] = json!(false);
        }
        let touches_catalog = reset
            || patch.as_object().is_some_and(|m| {
                m.contains_key("head_seq")
                    || m.contains_key("trash_count")
                    || m.contains_key("pending_uploads")
            });
        s.data
            .as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        if touches_catalog {
            self.bump_catalog_change();
        }
        event("state_changed", s.data.clone());
        true
    }
    pub fn synced(&self, r: &SyncResult) {
        let epoch = self.credential_epoch();
        self.synced_for_epoch(epoch, r);
    }
    pub fn synced_for_epoch(&self, epoch: u64, r: &SyncResult) -> bool {
        if self.is_locking() {
            return false;
        }
        let snapshot = {
            let mut s = self.0.status.lock().unwrap();
            if s.credential_epoch != epoch
                || s.data["vault_state"] != "unlocked"
                || self.is_locking()
            {
                return false;
            }
            let prev_head = s.data["head_seq"].as_u64().unwrap_or(0);
            s.data["head_seq"] = json!(prev_head.max(r.head_seq));
            if r.changed || r.applied_records > 0 || r.head_seq > prev_head {
                self.bump_catalog_change();
            }
            s.data.clone()
        };
        event("sync_update", sync_value(r));
        event("state_changed", snapshot);
        true
    }
}
pub fn progress(job: &str, phase: &str, p: &ssync_writer::Progress) {
    file_progress(job, phase, p, None);
}
pub fn file_progress(job: &str, phase: &str, p: &ssync_writer::Progress, name: Option<&str>) {
    event(
        "upload_progress",
        json!({"job_id":job,"phase":phase,"files_done":p.files_done,"files_total":p.files_total,"bytes_done":p.bytes_done,"bytes_total":p.bytes_total,"bytes_per_second":p.bytes_per_second,"message":name,"file_name":name}),
    );
}
