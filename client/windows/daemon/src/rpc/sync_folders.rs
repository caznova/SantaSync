use super::*;
use ssync_core::folder_sync::{SyncFolder, resolve_remote};
use std::{
    collections::HashMap,
    sync::MutexGuard,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub(super) type Failures = HashMap<String, (i64, String)>;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

impl Daemon {
    pub(super) fn folder_lane(&self) -> Result<MutexGuard<'_, ()>> {
        self.folder_work
            .try_lock()
            .map_err(|_| Code("folder_sync_busy").into())
    }

    pub(super) fn start_folder_tick(self: &Arc<Self>, stop: Arc<TransportInterrupt>, epoch: u64) {
        let daemon = Arc::downgrade(self);
        std::thread::spawn(move || {
            while !stop.wait_timeout(Duration::from_secs(1)) {
                let Some(d) = daemon.upgrade() else { break };
                let Ok(_work) = d.folder_lane() else { continue };
                if d.folder_session(epoch, &stop).is_err() {
                    break;
                }
                let v = &d.state.vault;
                if !matches!(v.transfer_policy_block(), Ok(None)) {
                    continue;
                }
                let Ok(folders) = v.list_sync_folders() else {
                    continue;
                };
                let now = now_ms();
                for folder in folders.into_iter().filter(|f| f.enabled && f.two_way) {
                    let last = d
                        .folder_failures
                        .lock()
                        .unwrap()
                        .get(&folder.id)
                        .map(|f| f.0)
                        .or(folder.last_sync_at_ms);
                    if last.is_none_or(|at| {
                        now.saturating_sub(at).max(0) as u64 / 1000 >= folder.interval_secs
                    }) {
                        let _ = d.run_folder(folder, epoch, &stop);
                    }
                    if stop.is_interrupted() {
                        break;
                    }
                }
            }
        });
    }

    fn folder_session(&self, epoch: u64, stop: &TransportInterrupt) -> Result<()> {
        if stop.is_interrupted() || self.events.credential_epoch() != epoch {
            return Err(SsyncError::Cancelled.into());
        }
        self.unlocked()
    }

    pub(super) fn sync_folders(&self, method: &str, p: &Value) -> Result<Value> {
        self.unlocked()?;
        let v = &self.state.vault;
        if method == "list_sync_folders" {
            let folders = v.list_sync_folders()?;
            let failures = self.folder_failures.lock().unwrap();
            return Ok(json!({"folders": folders.into_iter().map(|f| {
                let failure = failures.get(&f.id);
                json!({"id":f.id,"local_path":f.local_path,"remote_path":f.remote_path,
                    "two_way":f.two_way,"interval_secs":f.interval_secs,"enabled":f.enabled,
                    "last_sync_at_ms":f.last_sync_at_ms,"last_status":failure.is_none().then_some(f.last_status).flatten(),
                    "last_error":failure.map(|(_, e)| e.as_str()).or(f.last_error.as_deref())})
            }).collect::<Vec<_>>() }));
        }
        let _work = self.folder_lane()?;
        self.unlocked()?;
        let id = required(p, "id")?.to_owned();
        match method {
            "upsert_sync_folder" => {
                let local_path = files::local_path(required(p, "local_path")?)?;
                let remote_path = required(p, "remote_path")?;
                let interval_secs = browse::number(p, "interval_secs", Some(10))?;
                if !(1..=i64::MAX as u64).contains(&interval_secs)
                    || !remote_path.starts_with('/')
                    || (remote_path != "/"
                        && remote_path[1..]
                            .split('/')
                            .any(|s| !ssync_format::is_valid_name(s)))
                    || !boolean(p, "two_way", true)?
                {
                    return Err(invalid());
                }
                let local_path = self.folder_root(&local_path)?;
                let remote_id = resolve_remote(v, remote_path)?;
                if remote_id == ssync_core::trash_root_id()
                    || remote_path
                        .split('/')
                        .any(|part| part == ssync_core::TRASH_DIR_NAME)
                {
                    return Err(invalid());
                }
                for existing in v.list_sync_folders()?.into_iter().filter(|f| f.id != id) {
                    if overlaps(&local_path, Path::new(&existing.local_path))
                        || remote_overlap(remote_path, &existing.remote_path)
                    {
                        return Err(Code("folder_sync_overlap").into());
                    }
                }
                v.upsert_sync_folder(SyncFolder {
                    id: id.clone(),
                    local_path: local_path.to_str().ok_or_else(invalid)?.to_owned(),
                    remote_path: remote_path.to_owned(),
                    two_way: true,
                    interval_secs,
                    enabled: boolean(p, "enabled", true)?,
                    last_sync_at_ms: None,
                    last_status: None,
                    last_error: None,
                })?;
            }
            "remove_sync_folder" => v.remove_sync_folder(id.clone())?,
            "set_sync_folder_enabled" => {
                v.set_sync_folder_enabled(id.clone(), p["enabled"].as_bool().ok_or_else(invalid)?)?
            }
            "run_sync_folder" => {
                let folder = v
                    .list_sync_folders()?
                    .into_iter()
                    .find(|f| f.id == id)
                    .ok_or(SsyncError::NotFound)?;
                return self.run_folder(folder, self.events.credential_epoch(), &self.transport());
            }
            _ => unreachable!(),
        }
        self.folder_failures.lock().unwrap().remove(&id);
        Ok(json!({"ok":true}))
    }

    fn folder_root(&self, path: &Path) -> Result<std::path::PathBuf> {
        files::checked_dir(path, &self.state.dir)?;
        let root = path.canonicalize()?;
        if self.mount_status()["mount_path"]
            .as_str()
            .is_some_and(|mount| {
                let absolute = format!("{mount}{}", std::path::MAIN_SEPARATOR);
                overlaps(path, Path::new(mount))
                    || overlaps(path, Path::new(&absolute))
                    || Path::new(&absolute)
                        .canonicalize()
                        .is_ok_and(|m| overlaps(&root, &m))
            })
        {
            return Err(invalid());
        }
        let mut private = vec![self.state.dir.clone()];
        if let Some(default) = ssync_win_platform::default_state_dir() {
            private.push(default);
        }
        #[cfg(windows)]
        if let Some(appdata) = std::env::var_os("LOCALAPPDATA") {
            private.push(std::path::PathBuf::from(appdata).join("SsyncApp"));
        }
        if private
            .into_iter()
            .any(|p| overlaps(path, &p) || overlaps(&root, &p.canonicalize().unwrap_or(p)))
        {
            return Err(invalid());
        }
        Ok(root)
    }

    fn run_folder(
        &self,
        folder: SyncFolder,
        epoch: u64,
        stop: &TransportInterrupt,
    ) -> Result<Value> {
        self.folder_session(epoch, stop)?;
        let v = &self.state.vault;
        if !folder.enabled || !folder.two_way {
            return Err(invalid());
        }
        if v.transfer_policy_block()?.is_some() {
            return Err(SsyncError::PolicyBlocked.into());
        }
        let result = (|| -> Result<_> {
            let path = Path::new(&folder.local_path);
            if self.folder_root(path)? != path {
                return Err(Code::FOLDER_SYNC_ROOT_REPLACED.into());
            }
            #[cfg(windows)]
            {
                v.sync_interruptible(self.transport())?;
                self.folder_session(epoch, stop)?;
                if self.events.status()["device_name"]
                    .as_str()
                    .is_some_and(|name| {
                        name.chars()
                            .any(|c| c.is_control() || "/\\:*?\"<>|".contains(c))
                    })
                {
                    return Err(Code("folder_sync_unsafe_path").into());
                }
                let remote = resolve_remote(v, &folder.remote_path)?;
                if remote == ssync_core::trash_root_id() {
                    return Err(invalid());
                }
                validate_tree(v, path, hex::encode(remote), &|| {
                    self.folder_session(epoch, stop)
                })?;
            }
            self.folder_session(epoch, stop)?;
            // ponytail: Core retires transfers on lock; local scans need a Core cancel parameter.
            Ok(v.run_configured_sync_folder(folder.id.clone())?)
        })();
        {
            let mut failures = self.folder_failures.lock().unwrap();
            self.folder_session(epoch, stop)?;
            match &result {
                Ok(_) => {
                    failures.remove(&folder.id);
                }
                Err(e) => {
                    let message = match e.downcast_ref::<Code>().map(|code| code.0) {
                        Some("folder_sync_unsafe_path") => {
                            "Windows-incompatible name, collision or linked path".into()
                        }
                        Some("folder_sync_root_replaced") => "The local folder path changed".into(),
                        _ => safe(e)["message"]
                            .as_str()
                            .unwrap_or("Sync failed")
                            .to_owned(),
                    };
                    failures.insert(folder.id, (now_ms(), message));
                }
            }
        }
        if result.as_ref().is_err_and(crate::error::forbidden) {
            self.events.set_read_only(epoch);
        }
        if self.events.update_for_epoch(
            epoch,
            json!({"last_sync_at_ms":v.last_sync_at_ms().ok().flatten()}),
        ) {
            if let Ok(head) = self.state.head()
                && head
                    > self.events.status()["head_seq"]
                        .as_u64()
                        .unwrap_or_default()
            {
                self.events.synced_for_epoch(
                    epoch,
                    &ssync_core::SyncResult {
                        head_seq: head,
                        ..Default::default()
                    },
                );
            }
            event("sync_folders_changed", json!({}));
        }
        let r = result?;
        Ok(
            json!({"uploaded_added":r.uploaded_added,"uploaded_edited":r.uploaded_edited,
            "downloaded_added":r.downloaded_added,"downloaded_edited":r.downloaded_edited,
            "local_deleted":r.local_deleted,"remote_trashed":r.remote_trashed,
            "conflicts_preserved":r.conflicts_preserved,"unchanged":r.unchanged}),
        )
    }
}

fn remote_overlap(a: &str, b: &str) -> bool {
    let under = |a: &str, b: &str| {
        a == b
            || a.strip_prefix(b.trim_end_matches('/'))
                .is_some_and(|rest| rest.starts_with('/'))
    };
    under(a, b) || under(b, a)
}

fn overlaps(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    let (a, b) = (
        a.to_string_lossy().to_lowercase(),
        b.to_string_lossy().to_lowercase(),
    );
    #[cfg(windows)]
    let (a, b) = (Path::new(&a), Path::new(&b));
    a.starts_with(b) || b.starts_with(a)
}

#[cfg(windows)]
fn windows_name_blocked(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end()
        .to_ascii_lowercase();
    crate::vfs::blocked(name)
        || ssync_win32::check_name(name).is_err()
        || stem.rsplit_once('~').is_some_and(|(_, suffix)| {
            !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())
        })
        || matches!(
            stem.as_str(),
            "con" | "prn" | "aux" | "nul" | "conin$" | "conout$"
        )
        || ["com", "lpt"].into_iter().any(|prefix| {
            stem.strip_prefix(prefix).is_some_and(|n| {
                matches!(
                    n,
                    "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        })
}

#[cfg(windows)]
fn validate_tree(
    v: &Vault,
    local: &Path,
    remote: String,
    current: &impl Fn() -> Result<()>,
) -> Result<()> {
    // ponytail: check both trees before the portable runner; handle-relative reconciliation belongs in core.
    let mut pending = vec![(local.to_owned(), Some(remote))];
    while let Some((local, remote)) = pending.pop() {
        current()?;
        let mut names = HashMap::new();
        match local.read_dir() {
            Ok(entries) => {
                for entry in entries {
                    current()?;
                    let entry = entry?;
                    let name = entry.file_name().into_string().map_err(|_| invalid())?;
                    let info = ssync_win32::stat(&entry.path())?;
                    if info.is_reparse
                        || (info.is_file && info.nlink != 1)
                        || windows_name_blocked(&name)
                        || names
                            .insert(name.to_lowercase(), (name, info.is_dir, None))
                            .is_some()
                    {
                        return Err(Code("folder_sync_unsafe_path").into());
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        if let Some(remote) = remote {
            let mut offset = 0;
            loop {
                current()?;
                let page = v.list_children(
                    remote.clone(),
                    ssync_core::SortKey::Name,
                    false,
                    offset,
                    256,
                )?;
                let len = page.len();
                for node in page {
                    let name = node.name;
                    let is_dir = node.kind == ssync_core::NodeKind::Dir;
                    if windows_name_blocked(&name) {
                        return Err(Code("folder_sync_unsafe_path").into());
                    }
                    let item = names
                        .entry(name.to_lowercase())
                        .or_insert_with(|| (name.clone(), is_dir, None));
                    if item.0 != name || item.1 != is_dir || item.2.replace(node.id).is_some() {
                        return Err(Code("folder_sync_unsafe_path").into());
                    }
                }
                if len < 256 {
                    break;
                }
                offset += 256;
            }
        }
        pending.extend(
            names
                .into_values()
                .filter(|(_, dir, _)| *dir)
                .map(|(name, _, id)| (local.join(name), id)),
        );
    }
    Ok(())
}
