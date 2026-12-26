//! NDJSON methods shared with the macOS helper. Reply shapes come from the
//! same `browse` module; the WinFsp mount/staging methods are Windows-only.
#[path = "../../../macos/daemon/src/rpc/browse.rs"]
mod browse;
#[path = "../../../macos/daemon/src/rpc/durable.rs"]
pub(crate) mod durable;
mod files;
#[path = "../../../macos/daemon/src/rpc/history.rs"]
mod history;
mod maintenance;
#[path = "../../../macos/daemon/src/rpc/managed.rs"]
mod managed;
#[path = "../../../macos/daemon/src/rpc/password.rs"]
mod password;
mod sync_folders;
use crate::{
    error::{Code, invalid, safe},
    events::{Events, event, sync_value},
    state::State,
};
use anyhow::Result;
use data_encoding::BASE64;
use serde_json::{Value, json};
use ssync_core::{CancelToken, NetworkClass, SsyncError, TransferPolicy, Vault, VaultState};
use ssync_net::{HttpRemote, TransportInterrupt};
use ssync_writer::{ImportRetries, Writer};
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use zeroize::Zeroizing;

pub(crate) use files::Job;
use files::Jobs;
mod preflight {
    pub(super) use super::files::local_path;
}

mod explorer {
    use super::*;
    pub(super) fn optional<'a>(p: &'a Value, k: &str) -> Result<Option<&'a str>> {
        match p.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => Ok(Some(v.as_str().ok_or_else(invalid)?)),
        }
    }
    pub(super) fn nonempty<'a>(p: &'a Value, k: &str) -> Result<Option<&'a str>> {
        Ok(optional(p, k)?.filter(|s| !s.is_empty()))
    }
    pub(super) fn required<'a>(p: &'a Value, k: &str) -> Result<&'a str> {
        nonempty(p, k)?.ok_or_else(invalid)
    }
    pub(super) fn strings<'a>(p: &'a Value, k: &str) -> Result<Vec<&'a str>> {
        p[k].as_array()
            .filter(|xs| !xs.is_empty())
            .ok_or_else(invalid)?
            .iter()
            .map(|x| x.as_str().filter(|s| !s.is_empty()).ok_or_else(invalid))
            .collect()
    }
    pub(super) fn id(s: &str) -> Result<ssync_format::Id> {
        let mut id = [0; 16];
        hex::decode_to_slice(s, &mut id).map_err(|_| invalid())?;
        Ok(id)
    }
}
use explorer::{optional, required, strings};

#[allow(dead_code)]
#[path = "../../../macos/daemon/src/rpc/jobs.rs"]
mod jobs;

#[cfg(windows)]
enum ActiveWindowsMount {
    WinFsp(crate::winfsp::Mount),
    CloudFiles(crate::cfapi::CloudFilesMount),
}

#[cfg(windows)]
impl ActiveWindowsMount {
    fn mount_point(&self) -> &str {
        match self {
            Self::WinFsp(m) => m.mount_point(),
            Self::CloudFiles(m) => m.mount_point(),
        }
    }

    fn mode_name(&self) -> &'static str {
        match self {
            Self::WinFsp(m) => {
                if m.mount_point().len() == 2 {
                    "drive"
                } else {
                    "folder"
                }
            }
            Self::CloudFiles(_) => "cfapi",
        }
    }

    fn unmount(self) {
        match self {
            Self::WinFsp(m) => m.unmount(),
            Self::CloudFiles(m) => m.unmount(),
        }
    }
}

#[derive(Default)]
struct Session {
    #[cfg(windows)]
    mount: Option<ActiveWindowsMount>,
    #[cfg(windows)]
    vfs: Option<Arc<Mutex<crate::vfs::Vfs>>>,
    #[cfg(windows)]
    stop: Option<Arc<TransportInterrupt>>,
    #[cfg(windows)]
    thread: Option<std::thread::JoinHandle<()>>,
}

fn check_cancel(cancel: &CancelToken) -> Result<()> {
    anyhow::ensure!(!cancel.is_cancelled(), SsyncError::Cancelled);
    Ok(())
}

#[cfg(windows)]
pub(crate) fn flush_endpoint(
    state: &State,
    stop: &Arc<TransportInterrupt>,
) -> Result<Box<dyn ssync_net::Remote>> {
    let remote = state
        .endpoint()?
        .remote
        .into_leaf()
        .with_interrupt(stop.clone());
    Ok(Box::new(
        ssync_net::RetryRemote::new(remote).with_interrupt(stop.clone()),
    ))
}

fn mount_spec(p: &Value) -> Result<(&'static str, Option<String>)> {
    let path = optional(p, "mount_path")?;
    let mode = match optional(p, "mount_mode")? {
        Some("drive") => "drive",
        Some("folder") => "folder",
        Some("cfapi") => "cfapi",
        None if path.is_some_and(|p| p.len() > 2) => "folder",
        None => "drive",
        _ => return Err(invalid()),
    };
    let Some(path) = path else {
        return Ok((mode, None));
    };
    let b = path.as_bytes();
    if b.len() < 2 || !b[0].is_ascii_alphabetic() || b[1] != b':' {
        return Err(invalid());
    }
    let path = if mode == "drive" {
        if b.len() != 2 && !(b.len() == 3 && matches!(b[2], b'/' | b'\\')) {
            return Err(invalid());
        }
        path[..2].to_ascii_uppercase()
    } else {
        if b.len() < 4 || !matches!(b[2], b'/' | b'\\') {
            return Err(invalid());
        }
        let mut path = path[..2].to_owned();
        let parts = std::str::from_utf8(&b[3..]).map_err(|_| invalid())?;
        for part in parts.trim_end_matches(['/', '\\']).split(['/', '\\']) {
            if crate::vfs::blocked(part) {
                return Err(invalid());
            }
            path.push('\\');
            path.push_str(part);
        }
        path
    };
    Ok((mode, Some(path)))
}

pub(crate) fn take(p: &mut Value, k: &str) -> Result<String> {
    match p.get_mut(k) {
        Some(Value::String(s)) => Ok(std::mem::take(s)),
        _ => Err(invalid()),
    }
}
pub(crate) fn boolean(p: &Value, k: &str, default: bool) -> Result<bool> {
    p.get(k)
        .map_or(Ok(default), |v| v.as_bool().ok_or_else(invalid))
}
fn state(v: &Vault) -> &'static str {
    match v.state() {
        VaultState::NotConfigured => "not_configured",
        VaultState::Locked => "locked",
        VaultState::Unlocked => "unlocked",
    }
}
fn storage(s: &State) -> Result<Value> {
    let t = s.vault.storage_stats()?;
    Ok(
        json!({"pinned_bytes":t.pinned_bytes,"cache_bytes":t.cache_bytes,"thumb_bytes":t.thumb_bytes,"index_bytes":t.index_bytes}),
    )
}
fn cached_storage(s: &State) -> Result<Value> {
    let t = s.vault.cached_storage_stats()?;
    Ok(
        json!({"pinned_bytes":t.pinned_bytes,"cache_bytes":t.cache_bytes,"thumb_bytes":t.thumb_bytes,"index_bytes":t.index_bytes}),
    )
}

pub struct Daemon {
    state: State,
    events: Events,
    session: Mutex<Session>,
    poll: Mutex<Option<Arc<TransportInterrupt>>>,
    folder_work: Mutex<()>,
    folder_failures: Mutex<sync_folders::Failures>,
    transport: crate::state::Transport,
    maintenance_cancel: Mutex<Arc<CancelToken>>,
    uploads: Jobs,
    exports: Jobs,
    pub(crate) durable: Mutex<durable::DurableLane>,
    limits: jobs::TransferLimits,
    reserve: AtomicU64,
    policy: Mutex<Option<TransferPolicy>>,
    network: Mutex<NetworkClass>,
    upload_cooldown: crate::upload_cooldown::UploadCooldown,
}

impl Daemon {
    pub fn open(dir: &Path) -> Result<Self> {
        let transport = crate::state::Transport::default();
        let state = State::open_at(
            ssync_win_platform::private_dir(dir)?,
            Some(transport.clone()),
        )?;
        let events = Events::new(state.vault.state());
        Ok(Self {
            state,
            events,
            transport,
            session: Default::default(),
            poll: Default::default(),
            folder_work: Default::default(),
            folder_failures: Default::default(),
            maintenance_cancel: Default::default(),
            uploads: Default::default(),
            exports: Default::default(),
            durable: Default::default(),
            limits: Default::default(),
            reserve: Default::default(),
            policy: Default::default(),
            network: Default::default(),
            upload_cooldown: Default::default(),
        })
    }

    fn transport(&self) -> Arc<TransportInterrupt> {
        self.transport.lock().unwrap().clone()
    }

    fn unlocked(&self) -> Result<()> {
        match self.state.vault.state() {
            VaultState::Unlocked if !self.events.is_locking() => Ok(()),
            VaultState::NotConfigured => Err(SsyncError::NotConfigured.into()),
            _ => Err(SsyncError::Locked.into()),
        }
    }

    fn check_upload_admission(&self) -> Result<()> {
        self.upload_cooldown.check_state(&self.state)
    }

    pub fn begin_lock(&self) {
        self.events.set_locking(true);
        if let Some(active) = self.poll.lock().unwrap().take() {
            active.interrupt();
        }
        self.transport().interrupt();
        self.maintenance_cancel.lock().unwrap().cancel();
        self.uploads.cancel(None);
        self.exports.cancel(None);
        self.interrupt_flush();
        if let Some(id) = self.durable.lock().unwrap().retire() {
            crate::reply(id, Err(SsyncError::Cancelled.into()));
        }
    }

    pub fn lock(&self) -> Result<()> {
        self.detach();
        let locked = self.state.vault.lock();
        if let Some(active) = self.poll.lock().unwrap().take() {
            active.interrupt();
        }
        self.folder_failures.lock().unwrap().clear();
        *self.transport.lock().unwrap() = Default::default();
        *self.maintenance_cancel.lock().unwrap() = Default::default();
        *self.durable.lock().unwrap() = Default::default();
        self.events.reset(
            json!({"vault_state":state(&self.state.vault),"server_url":null,
            "device_name":null,"head_seq":0,"pending_uploads":0,"syncing":false,
            "pin_count":null,"trash_count":null,"storage":null,"last_sync_at_ms":null,
            "mounted":false,"mount_path":null,"mount_mode":null}),
            false,
        );
        Ok(locked?)
    }

    fn interrupt_flush(&self) {
        #[cfg(windows)]
        if let Some(stop) = self.session.lock().unwrap().stop.as_ref() {
            stop.interrupt();
        }
    }

    fn detach(&self) {
        #[cfg(windows)]
        {
            let Session {
                mount,
                vfs,
                stop,
                thread,
            } = std::mem::take(&mut *self.session.lock().unwrap());
            if let Some(stop) = stop {
                stop.interrupt();
            }
            if let Some(mount) = mount {
                mount.unmount();
                let data = self.mount_status();
                self.events.update(data.clone());
                event("mount_changed", data);
            }
            if let Some(t) = thread {
                let _ = t.join();
            }
            if let Some(vfs) = vfs {
                vfs.lock().unwrap_or_else(|e| e.into_inner()).wipe();
            }
        }
    }

    fn mount_status(&self) -> Value {
        #[cfg(windows)]
        if let Some(m) = &self.session.lock().unwrap().mount {
            let path = m.mount_point();
            return json!({"mounted":true,"mount_path":path,"mount_mode":m.mode_name()});
        }
        #[cfg(not(windows))]
        let _ = &self.session;
        json!({"mounted":false,"mount_path":null,"mount_mode":null})
    }

    fn start(&self) -> Result<()> {
        let v = &self.state.vault;
        let c = self.state.credentials()?;
        let ready = (|| -> Result<()> {
            ssync_writer::validate_existing_state(&self.state.dir, c.id, &c.master.local_key())?;
            v.set_space_reserve(self.reserve.load(Ordering::Relaxed))?;
            durable::reapply(self)?;
            Ok(())
        })();
        if ready.is_err() {
            v.lock()?;
        }
        ready?;
        if !self.events.initialize_unlocked(json!({"vault_state":"unlocked","server_url":c.url,
            "device_name":c.device,"head_seq":c.head,"last_sync_at_ms":v.last_sync_at_ms()?,"pin_count":v.pin_count()?,"trash_count":v.trash_count()?,"storage":cached_storage(&self.state)?,
            "space_reserve_bytes":self.reserve.load(Ordering::Relaxed),"free_bytes":ssync_win32::free_bytes(&self.state.dir).ok()})) {
            return Err(SsyncError::Cancelled.into());
        }
        Ok(())
    }

    fn status(&self) -> Result<Value> {
        let mut out = self.events.status();
        out["vault_state"] = json!(state(&self.state.vault));
        out["last_sync_at_ms"] = Value::Null;
        if out["vault_state"] == "unlocked" {
            out["last_sync_at_ms"] = json!(self.state.vault.last_sync_at_ms()?);
            out["storage"] = cached_storage(&self.state)?;
            out["pin_count"] = json!(self.state.vault.pin_count()?);
            out["trash_count"] = json!(self.state.vault.trash_count()?);
        } else {
            out["storage"] = Value::Null;
            out["pin_count"] = Value::Null;
            out["trash_count"] = Value::Null;
        }
        #[cfg(windows)]
        if let Some(vfs) = &self.session.lock().unwrap().vfs {
            out["pending_uploads"] = json!(vfs.lock().unwrap().pending());
        }
        out["space_reserve_bytes"] = json!(self.reserve.load(Ordering::Relaxed));
        out["free_bytes"] = json!(ssync_win32::free_bytes(&self.state.dir).ok());
        let (up, down) = self.limits.get();
        out["max_upload_bps"] = json!(up);
        out["max_download_bps"] = json!(down);
        out["network_class"] = json!(match *self.network.lock().unwrap() {
            NetworkClass::Unknown => "unknown",
            NetworkClass::Offline => "offline",
            NetworkClass::Wifi => "wifi",
            NetworkClass::Lan => "lan",
            NetworkClass::Cellular => "cellular",
        });
        out["transfer_policy"] = self.policy.lock().unwrap().as_ref().map_or(Value::Null, |p|
            json!({"paused":p.paused,"wifi_lan_only":p.wifi_lan_only,"windows":p.windows.iter()
                .map(|w|json!({"start_minute":w.start_minute,"end_minute":w.end_minute})).collect::<Vec<_>>() }));
        Ok(out)
    }

    fn setup(self: &Arc<Self>, p: &mut Value, create: bool) -> Result<Value> {
        let v = &self.state.vault;
        if v.state() != VaultState::NotConfigured {
            return Err(invalid());
        }
        durable::forget_sources(&self.state.dir)?;
        let trust = !create && boolean(p, "trust_checkpoint", false)?;
        let url = take(p, "url")?;
        let mut token = Zeroizing::new(take(p, "token")?);
        let device = take(p, "device_name")?;
        let mut password = Zeroizing::new(take(p, "password")?);
        let stop = self.transport();
        let new = if create {
            let remote = HttpRemote::new(&url, &token)?.with_interrupt(stop.clone());
            let remote = ImportRetries::new(remote).with_interrupt(stop.clone());
            match Writer::create(&remote, &password) {
                Ok((writer, key)) => Some((hex::encode(writer.vault_id()), key.to_text())),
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
                    return Ok(json!({"vault_id":hex::encode(vault),"unconfirmed":true,
                        "served_vault_id":served.map(hex::encode),"warning":safe(&cause.into())["message"],
                        "recovery_key":std::mem::take(&mut *key.to_text())}));
                }
                Err(e) => return Err(e.into()),
            }
        } else {
            None
        };
        let result = (|| -> Result<()> {
            v.configure_interruptible(url, std::mem::take(&mut *token), device, stop.clone())?;
            if stop.is_interrupted() {
                return Err(SsyncError::Cancelled.into());
            }
            match &new {
                Some((_, key)) => v.unlock_with_recovery_key(key.to_string())?,
                None => v.unlock_with_password(std::mem::take(&mut *password))?,
            }
            self.start()?;
            v.set_checkpoint_trust(trust);
            Ok(())
        })();
        if let Err(e) = result {
            let _ = v.lock();
            if let Some((id, mut key)) = new {
                event("error", safe(&e));
                return Ok(
                    json!({"vault_id":id,"unconfirmed":false,"recovery_key":std::mem::take(&mut *key)}),
                );
            }
            return Err(e);
        }
        if let Some((id, mut key)) = new {
            self.start_poll();
            return Ok(
                json!({"vault_id":id,"unconfirmed":false,"recovery_key":std::mem::take(&mut *key)}),
            );
        }
        let result = self.sync();
        self.start_poll();
        Ok(json!({"head_seq":result?["head_seq"]}))
    }

    fn join_pairing(&self, p: &mut Value) -> Result<Value> {
        let v = &self.state.vault;
        let stop = self.transport();
        if self.events.is_locking() || stop.is_interrupted() {
            return Err(SsyncError::Cancelled.into());
        }
        if v.state() != VaultState::NotConfigured {
            return Err(invalid());
        }
        durable::forget_sources(&self.state.dir)?;
        let device = take(p, "device_name")?;
        let mut claimed = v.join_with_pairing_uri(take(p, "pairing_uri")?, device)?;
        zeroize::Zeroize::zeroize(&mut claimed.token);
        if stop.is_interrupted() {
            v.lock()?;
            return Err(SsyncError::Cancelled.into());
        }
        Ok(
            json!({"server_url":claimed.server_url,"device_id":claimed.device_id,
            "device_name":claimed.device_name,"role":claimed.role,"created_at_ms":claimed.created_at_ms}),
        )
    }

    fn devices(&self, method: &str, p: &Value) -> Result<Value> {
        self.unlocked()?;
        let v = &self.state.vault;
        match method {
            "create_device_pairing" => {
                let qr = v.create_device_pairing(
                    optional(p, "name_hint")?.map(str::to_owned),
                    optional(p, "role")?.unwrap_or("rw").to_owned(),
                    browse::u32_param(p, "ttl_seconds", 300)?,
                )?;
                Ok(
                    json!({"uri":qr.uri,"pairing_id":qr.pairing_id,"pairing_code":qr.pairing_code,
                    "expires_at_ms":qr.expires_at_ms,"role":qr.role,"width":qr.width,
                    "modules":qr.modules,"svg":qr.svg,"terminal":qr.terminal}),
                )
            }
            "list_devices" => Ok(json!({"devices":v.list_devices()?})),
            "revoke_device" => {
                let id = required(p, "device_id")?;
                if !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                {
                    return Err(invalid());
                }
                if !v
                    .list_devices()?
                    .iter()
                    .any(|d| d.device_id == id && d.revocable && !d.is_current)
                {
                    return Err(invalid());
                }
                v.revoke_device(id.to_owned())?;
                Ok(json!({"revoked":true}))
            }
            _ => unreachable!(),
        }
    }

    fn sync(&self) -> Result<Value> {
        self.unlocked()?;
        self.sync_for_epoch(self.events.credential_epoch())
    }

    fn start_poll(self: &Arc<Self>) {
        let mut slot = self.poll.lock().unwrap();
        if slot.is_some() || self.events.is_locking() {
            return;
        }
        let active = Arc::new(TransportInterrupt::new());
        let guard = active.clone();
        let epoch = self.events.credential_epoch();
        let (state, events) = (self.state.clone(), self.events.clone());
        // wait_for_changes is a blocking long poll; revoke its session guard on lock
        // instead of blocking lock or stdin-EOF exit on the remote long-poll timeout.
        std::thread::spawn(move || {
            while !guard.wait_timeout(std::time::Duration::from_secs(1)) {
                if events.is_locking() {
                    break;
                }
                if matches!(state.vault.wait_for_changes(15), Ok(true))
                    && !guard.is_interrupted()
                    && !events.is_locking()
                    && events.update_for_epoch(epoch, json!({"syncing":true}))
                {
                    let result = state.sync_now();
                    let mut patch = json!({"syncing":false});
                    if result.is_ok() && !guard.is_interrupted() {
                        patch["last_sync_at_ms"] = json!(state.vault.last_sync_at_ms().ok().flatten());
                    }
                    events.update_for_epoch(epoch, patch);
                    if let Ok(r) = result
                        && !guard.is_interrupted()
                    {
                        events.synced_for_epoch(epoch, &r);
                    }
                }
            }
        });
        self.start_folder_tick(active.clone(), epoch);
        *slot = Some(active);
    }

    fn sync_for_epoch(&self, epoch: u64) -> Result<Value> {
        if !self.events.update_for_epoch(epoch, json!({"syncing":true})) {
            return Err(SsyncError::Cancelled.into());
        }
        let r = self.state.sync_now();
        let mut patch = json!({"syncing":false});
        if r.is_ok() {
            patch["last_sync_at_ms"] = json!(self.state.vault.last_sync_at_ms().ok().flatten());
        }
        self.events.update_for_epoch(epoch, patch);
        let r = r?;
        if !self.events.synced_for_epoch(epoch, &r) {
            return Err(SsyncError::Cancelled.into());
        }
        Ok(sync_value(&r))
    }

    pub fn observe(&self, result: &Result<Value>) {
        if result.as_ref().is_err_and(crate::error::forbidden) {
            self.events.set_read_only(self.events.credential_epoch());
        }
    }

    pub fn call(self: &Arc<Self>, method: &str, p: &mut Value) -> Result<Value> {
        if !p.is_object() {
            return Err(invalid());
        }
        let v = &self.state.vault;
        match method {
            "status" => self.status(),
            "probe_server" => {
                use ssync_net::Remote;
                let url = take(p, "url")?;
                let token = Zeroizing::new(take(p, "token")?);
                let i = HttpRemote::new(&url, &token)?
                    .with_interrupt(self.transport())
                    .stats()?;
                Ok(
                    json!({"server_version":i.server_version,"protocol":i.protocol,"vault_initialized":i.vault_initialized}),
                )
            }
            "init_vault" | "configure_and_join" => self.setup(p, method == "init_vault"),
            "unlock_password" | "unlock_recovery_key" | "unlock_session_key" => {
                // Do not let a retiring folder run observe a newer unlocked session.
                let _folders = self.folder_lane()?;
                let auto = boolean(p, "auto_mount", false)?;
                let spec = mount_spec(p)?;
                if self.transport().is_interrupted() {
                    return Err(SsyncError::Cancelled.into());
                }
                match method {
                    "unlock_password" => v.unlock_with_password(take(p, "password")?)?,
                    "unlock_recovery_key" => {
                        v.unlock_with_recovery_key(take(p, "recovery_key")?)?
                    }
                    _ => {
                        let encoded = Zeroizing::new(take(p, "session_key_b64")?);
                        let raw = Zeroizing::new(
                            BASE64.decode(encoded.as_bytes()).map_err(|_| invalid())?,
                        );
                        let mut bytes = raw.as_slice().try_into().map_err(|_| invalid())?;
                        let key = ssync_win_platform::LockedKey::new(&mut bytes);
                        drop(raw);
                        v.unlock_session_input(key)?;
                    }
                }
                if let Err(e) = self.start() {
                    v.lock()?;
                    return Err(e);
                }
                self.start_poll();
                let mut out = self.mount_status();
                if auto && out["mounted"] == false {
                    out = self.mount_vfs(spec)?;
                }
                out["head_seq"] = self.events.status()["head_seq"].clone();
                Ok(out)
            }
            "export_session_key" => {
                let key = Zeroizing::new(v.export_session_key()?);
                Ok(json!({"session_key_b64":BASE64.encode(&key)}))
            }
            "lock" | "shutdown" | "reset" => {
                self.begin_lock();
                self.lock()?;
                match method {
                    "lock" => Ok(json!({"locked":true})),
                    "shutdown" => Ok(json!({"ok":true})),
                    _ => {
                        v.reset()?;
                        durable::forget_sources(&self.state.dir)?;
                        for base in ["writer.db", "pending.db"] {
                            for suffix in ["", "-wal", "-shm", "-journal"] {
                                match std::fs::remove_file(
                                    self.state.dir.join(format!("{base}{suffix}")),
                                ) {
                                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                                    r => r?,
                                }
                            }
                        }
                        *self.policy.lock().unwrap() = None;
                        *self.network.lock().unwrap() = NetworkClass::Unknown;
                        self.events
                            .reset(json!({"vault_state":"not_configured"}), false);
                        Ok(json!({"reset":true}))
                    }
                }
            }
            "create_device_pairing" | "list_devices" | "revoke_device" => self.devices(method, p),
            "join_with_pairing_uri" => self.join_pairing(p),
            "list_sync_folders"
            | "upsert_sync_folder"
            | "remove_sync_folder"
            | "set_sync_folder_enabled"
            | "run_sync_folder" => self.sync_folders(method, p),
            "mount" => {
                let _folders = self.folder_lane()?;
                self.mount_vfs(mount_spec(p)?)
            }
            "unmount" => self.unmount_vfs(),
            "flush_uploads" => {
                self.unlocked()?;
                let flushed = self.flush_vfs()?;
                Ok(json!({"flushed_files":flushed,"head_seq":self.sync()?["head_seq"]}))
            }
            "sync_now" => self.sync(),
            "update_connection" => {
                let _folders = self.folder_lane()?;
                self.unlocked()?;
                let url = take(p, "url")?;
                let mut token = Zeroizing::new(take(p, "token")?);
                let device = take(p, "device_name")?;
                use ssync_net::Remote;
                let stop = self.transport();
                let remote = HttpRemote::new(&url, &token)?.with_interrupt(stop.clone());
                if !remote.stats()?.vault_initialized {
                    return Err(invalid());
                }
                #[cfg(windows)]
                let lane = self
                    .session
                    .lock()
                    .unwrap()
                    .vfs
                    .as_ref()
                    .map(|v| v.lock().unwrap().flush_lane.clone());
                #[cfg(windows)]
                let _flush = lane.as_ref().map(|lane| lane.lock().unwrap());
                v.configure_interruptible(
                    remote.normalized_url(),
                    std::mem::take(&mut *token),
                    device,
                    stop.clone(),
                )?;
                if stop.is_interrupted() {
                    return Err(SsyncError::Cancelled.into());
                }
                let c = self.state.credentials()?;
                let out = json!({"server_url":c.url,"device_name":c.device});
                if !self.events.reset(out.clone(), true) {
                    return Err(SsyncError::Locked.into());
                }
                self.folder_failures.lock().unwrap().clear();
                if let Some(active) = self.poll.lock().unwrap().take() {
                    active.interrupt();
                }
                self.start_poll();
                Ok(out)
            }
            "change_password" => self.change_password(p),
            "rotate_recovery_key" => self.rotate_recovery_key(p),
            "create_folder" => {
                let parent = optional(p, "parent_id")?
                    .filter(|id| !id.is_empty())
                    .unwrap_or(ssync_core::ROOT_ID)
                    .to_owned();
                let n = v.create_folder(parent, take(p, "name")?)?;
                self.catalog_changed()?;
                Ok(browse::node(n))
            }
            "rename_node" => {
                let n = v.rename_node(take(p, "id")?, take(p, "new_name")?)?;
                self.catalog_changed()?;
                Ok(browse::node(n))
            }
            "delete_nodes" => {
                let ids = if p.get("ids").is_none() {
                    vec![required(p, "id")?]
                } else {
                    strings(p, "ids")?
                };
                let count = v.delete_nodes(ids.into_iter().map(str::to_owned).collect())?;
                Ok(json!({"deleted_count":count,"head_seq":self.catalog_changed()?}))
            }
            "move_nodes" => {
                let target = required(p, "target_parent_id")?;
                let mut ids = strings(p, "ids")?;
                ids.sort_unstable();
                ids.dedup();
                let dest = explorer::id(target)?;
                let mut moving = Vec::new();
                for id in ids {
                    if v.node_source(id)?.parent_id != dest {
                        moving.push(id.to_owned());
                    }
                }
                let count = moving.len();
                if count > 0 {
                    v.move_nodes(moving, target.into())?;
                }
                Ok(json!({"moved_count":count,"head_seq":self.catalog_changed()?}))
            }
            "check_upload_conflicts" => self.conflicts(p),
            "cancel_upload" => Ok(json!({"cancelled":self.uploads.cancel(optional(p,"job_id")?)})),
            "cancel_export" => Ok(json!({"cancelled":self.exports.cancel(optional(p,"job_id")?)})),
            "set_transfer_limits" => {
                let up = browse::number(p, "max_upload_bps", Some(0))?;
                let down = browse::number(p, "max_download_bps", Some(0))?;
                self.limits.set(up, down);
                if self.unlocked().is_ok() {
                    v.set_transfer_limits(up, down)?;
                }
                Ok(json!({"max_upload_bps":up,"max_download_bps":down}))
            }
            "transfer_list"
            | "set_active_folder"
            | "active_folder"
            | "set_transfer_policy"
            | "set_network_class"
            | "transfer_policy_block" => durable::call(self, method, p),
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
                let dest = files::local_path(&take(p, "dest_path")?)?;
                v.export_node_version(
                    id,
                    version_seq,
                    dest.to_str().ok_or_else(invalid)?.to_owned(),
                )?;
                Ok(json!({"ok":true}))
            }
            "list_children" => browse::children(v, p),
            "get_node" => Ok(browse::node(v.get_node(take(p, "id")?)?)),
            "ancestors" => browse::ancestors(v, p),
            "search" => browse::search(v, p),
            "thumbnail" => {
                Ok(json!({"data_b64":v.thumbnail(take(p,"id")?)?.map(|b| BASE64.encode(&b))}))
            }
            "read_file_preview" => browse::preview(v, p),
            "read_file_range" => browse::range(v, p),
            "export_file" => {
                let id = take(p, "id")?;
                let dest = files::local_path(&take(p, "dest_path")?)?;
                v.export_file_interruptible(
                    id,
                    dest.to_str().ok_or_else(invalid)?.to_owned(),
                    self.transport(),
                )?;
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
                self.events
                    .update(json!({"pin_count":v.pin_count()?,"storage":cached_storage(&self.state)?}));
                Ok(browse::node(v.get_node(id)?))
            }
            "list_pins" => browse::pins(v, p),
            "pin_download_step" => {
                let r = v.pin_download_step(browse::number(p, "max_bytes", Some(16 << 20))?)?;
                Ok(
                    json!({"downloaded_bytes":r.downloaded_bytes,"stored_bytes":r.stored_bytes,
                    "remaining_bytes":r.remaining_bytes,"remaining_files":r.remaining_files,"failed_files":r.failed_files,"done":r.done}),
                )
            }
            "storage_stats" => storage(&self.state),
            "clear_cache" => Ok(json!({"freed_bytes":v.clear_cache()?})),
            "evict_cache" => {
                Ok(json!({"freed_bytes":v.evict_cache(browse::number(p,"bytes_to_free",None)?)?}))
            }
            "set_space_reserve" => {
                let bytes = browse::number(p, "bytes", None)?;
                if self.unlocked().is_ok() {
                    v.set_space_reserve(bytes)?;
                }
                self.reserve.store(bytes, Ordering::Relaxed);
                Ok(json!({"reserve_bytes":bytes}))
            }
            "checkpoint_trust" => Ok(json!({"trusted":v.checkpoint_trust()})),
            "set_checkpoint_trust" => {
                v.set_checkpoint_trust(boolean(p, "allow", false)?);
                Ok(json!({"trusted":v.checkpoint_trust()}))
            }
            _ => self.maintenance(method, p),
        }
    }

    pub(crate) fn catalog_changed(&self) -> Result<u64> {
        let head = self.state.head()?;
        self.events.synced(&ssync_core::SyncResult {
            head_seq: head,
            changed: true,
            ..Default::default()
        });
        let v = &self.state.vault;
        if let (Ok(pins), Ok(trash), Ok(st)) =
            (v.pin_count(), v.trash_count(), cached_storage(&self.state))
        {
            self.events.update_unlocked(json!({
                "pin_count": pins,
                "trash_count": trash,
                "storage": st,
            }));
        }
        Ok(head)
    }

    fn flush_vfs(&self) -> Result<u64> {
        #[cfg(windows)]
        {
            let active = {
                let s = self.session.lock().unwrap();
                s.vfs.clone().zip(s.stop.clone())
            };
            if let Some((vfs, stop)) = active {
                return crate::vfs::flush_shared(
                    &vfs,
                    || flush_endpoint(&self.state, &stop),
                    true,
                    &stop,
                );
            }
        }
        Ok(0)
    }

    fn mount_vfs(&self, (mode, path): (&str, Option<String>)) -> Result<Value> {
        self.unlocked()?;
        #[cfg(not(windows))]
        {
            let _ = (mode, path);
            Err(Code("mount_failed").into())
        }
        #[cfg(windows)]
        {
            let mut s = self.session.lock().unwrap();
            if self.events.is_locking() {
                return Err(SsyncError::Cancelled.into());
            }
            if s.mount.is_some() {
                return Err(Code("already_mounted").into());
            }
            let path = match path {
                Some(path) => path,
                None if mode == "drive" => "S:".into(),
                None => {
                    let home = std::env::home_dir().ok_or_else(invalid)?;
                    home.join("sSync").to_str().ok_or_else(invalid)?.to_owned()
                }
            };
            if mode == "cfapi" {
                let folder = Path::new(&path);
                files::checked_dir(folder.parent().ok_or_else(invalid)?, &self.state.dir)
                    .map_err(|_| Code("mount_failed"))?;
                let cf_mount =
                    crate::cfapi::CloudFilesMount::start(self.state.vault.clone(), path)
                        .map_err(|_| Code("mount_failed"))?;
                *s = Session {
                    mount: Some(ActiveWindowsMount::CloudFiles(cf_mount)),
                    vfs: None,
                    stop: None,
                    thread: None,
                };
                drop(s);
                let out = self.mount_status();
                self.events.update(out.clone());
                event("mount_changed", out.clone());
                return Ok(out);
            }
            if mode == "folder" {
                let folder = Path::new(&path);
                files::checked_dir(folder.parent().ok_or_else(invalid)?, &self.state.dir)
                    .map_err(|_| Code("mount_failed"))?;
                match folder.symlink_metadata() {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                    _ => return Err(Code("mount_failed").into()),
                }
            }
            let stop = Arc::new(TransportInterrupt::new());
            let overlay = Arc::new(Mutex::new(crate::overlay::Overlay::new(
                2,
                crate::overlay::MAX_BYTES,
            )));
            let vfs = Arc::new(Mutex::new(crate::vfs::Vfs::new(
                self.state.vault.clone(),
                overlay,
            )));
            let mount = crate::winfsp::Mount::start(
                vfs.clone(),
                path,
                stop.clone(),
                self.events.clone(),
            )
            .map_err(|_| Code("mount_failed"))?;
            let thread = crate::winfsp::spawn_flush(
                vfs.clone(),
                self.state.clone(),
                self.events.clone(),
                stop.clone(),
            );
            *s = Session {
                mount: Some(ActiveWindowsMount::WinFsp(mount)),
                vfs: Some(vfs),
                stop: Some(stop),
                thread: Some(thread),
            };
            drop(s);
            let out = self.mount_status();
            self.events.update(out.clone());
            event("mount_changed", out.clone());
            Ok(out)
        }
    }

    fn unmount_vfs(&self) -> Result<Value> {
        self.unlocked()?;
        #[cfg(windows)]
        {
            let vfs = self.session.lock().unwrap().vfs.clone();
            if let Some(vfs) = vfs {
                vfs.lock().unwrap().check_flushable()?;
                let flushed = self.flush_vfs();
                if flushed.as_ref().is_err_and(crate::error::forbidden) {
                    self.events.set_read_only(self.events.credential_epoch());
                }
                let mut g = vfs.lock().unwrap();
                if flushed.is_err() || g.pending() != 0 {
                    g.closing = false;
                    flushed?;
                    return Err(SsyncError::Conflict("staged data remains".into()).into());
                }
            }
        }
        self.detach();
        Ok(self.mount_status())
    }
}
