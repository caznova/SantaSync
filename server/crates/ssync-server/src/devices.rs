//! Paired devices: `<data_dir>/devices/registry.json` holds credential digests
//! and last-sync times. Pairing codes live only in memory, as digests.
use crate::{
    auth::{self, Credential, Identity, Policy, Role},
    directory::{Directory, sync_dir},
    error::{Error, Result},
};
use anyhow::{Context, ensure};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    io::{self, Write as _},
    os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq as _;

const MAX_FILE: u64 = 4 << 20;
const MAX_PAIRINGS: usize = 32;
// ponytail: authentication scans every device and each flush rewrites the whole
// file; index by digest and use a journal if this cap ever has to grow.
const MAX_DEVICES: usize = 1024;
const FLUSH_DELAY: Duration = Duration::from_secs(5);

#[derive(Clone, Serialize, Deserialize)]
struct Row {
    device_id: String,
    name: String,
    role: String,
    digest: String,
    created_at_ms: u64,
    #[serde(flatten)]
    seen: Seen,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Seen {
    last_sync_at_ms: Option<u64>,
    device_label: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    version: u32,
    devices: Vec<Row>,
    #[serde(rename = "static")]
    fixed: BTreeMap<String, Seen>,
}

struct Device {
    row: Row,
    cred: Arc<Credential>,
}

struct Pairing {
    digest: [u8; 32],
    role: Role,
    expires: Instant,
}

struct State {
    devices: Vec<Device>,
    fixed: BTreeMap<String, Seen>,
    pairings: Vec<Pairing>,
    next_slot: u64,
    dirty: bool,
    flush_scheduled: bool,
}

impl State {
    fn snapshot(&self) -> Registry {
        Registry {
            version: 1,
            devices: self.devices.iter().map(|d| d.row.clone()).collect(),
            fixed: self.fixed.clone(),
        }
    }

    fn device(&mut self, row: Row, digest: [u8; 32], role: Role) -> Device {
        let slot = self.next_slot;
        self.next_slot += 1;
        let cred = auth::credential_from(&(row.device_id.clone(), digest, role), slot);
        Device { row, cred }
    }
}

pub(crate) struct Devices {
    dir: PathBuf,
    state: Mutex<State>,
    /// Serializes file writes; `true` once closed. Always taken before `state`.
    io: Mutex<bool>,
    /// Keeps LOCK held until the final flush.
    _lease: Arc<Directory>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn random_id(prefix: &str) -> Result<String> {
    let mut bytes = [0; 8];
    getrandom::fill(&mut bytes).map_err(|_| Error::Internal)?;
    Ok(format!("{prefix}_{}", hex::encode(bytes)))
}

fn random_secret() -> Result<String> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-";
    let mut bytes = [0; 48];
    getrandom::fill(&mut bytes).map_err(|_| Error::Internal)?;
    Ok(bytes
        .iter()
        .map(|b| ALPHABET[usize::from(b & 63)] as char)
        .collect())
}

impl Devices {
    pub fn open(lease: Arc<Directory>) -> anyhow::Result<Arc<Self>> {
        let dir = lease.root.join("devices");
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            other => other.context("cannot create devices directory")?,
        }
        sync_dir(&lease.root)?;
        crate::ownership::ensure_exclusive_dir(&dir)?;
        ensure!(
            fs::metadata(&dir)?.permissions().mode() & 0o077 == 0,
            "devices directory must be private (0700)"
        );
        let path = dir.join("registry.json");
        let registry = match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Registry {
                version: 1,
                devices: Vec::new(),
                fixed: BTreeMap::new(),
            },
            Err(e) => return Err(e.into()),
            Ok(_) => {
                let bytes = auth::open_private(&path, "device registry", MAX_FILE, false)?;
                serde_json::from_slice(&bytes).context("invalid device registry")?
            }
        };
        ensure!(registry.version == 1, "unsupported device registry version");
        let mut state = State {
            devices: Vec::new(),
            fixed: registry.fixed,
            pairings: Vec::new(),
            next_slot: auth::DEVICE_SLOTS,
            dirty: false,
            flush_scheduled: false,
        };
        let mut ids = HashSet::new();
        for row in registry.devices {
            let mut digest = [0; 32];
            hex::decode_to_slice(&row.digest, &mut digest)
                .ok()
                .context("invalid digest in device registry")?;
            let role = Role::parse(&row.role).context("invalid role in device registry")?;
            ensure!(
                row.device_id.starts_with("dev_") && ids.insert(row.device_id.clone()),
                "invalid or duplicate device ID in device registry"
            );
            let device = state.device(row, digest, role);
            state.devices.push(device);
        }
        Ok(Arc::new(Self {
            dir,
            state: Mutex::new(state),
            io: Mutex::new(false),
            _lease: lease,
        }))
    }

    /// Never exits early, like the static credential checks.
    pub fn authenticate(&self, token: &[u8]) -> Option<Identity> {
        let hash = blake3::hash(token);
        let state = self.state.lock().unwrap();
        let mut found = None;
        for d in &state.devices {
            if bool::from(d.cred.digest.ct_eq(hash.as_bytes())) {
                found = Some(d.cred.clone());
            }
        }
        found.map(Identity::named)
    }

    pub fn pair(&self, role: Role, ttl: u64) -> Result<Value> {
        let code = random_secret()?;
        let id = random_id("pair")?;
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        state.pairings.retain(|p| p.expires > now);
        if state.pairings.len() >= MAX_PAIRINGS {
            return Err(Error::Envelope(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_pairings",
                "Too many active pairings",
            ));
        }
        if state.devices.len() + state.pairings.len() >= MAX_DEVICES {
            return Err(Error::Envelope(
                StatusCode::CONFLICT,
                "too_many_devices",
                "Device limit reached; revoke a device first",
            ));
        }
        state.pairings.push(Pairing {
            digest: *blake3::hash(code.as_bytes()).as_bytes(),
            role,
            expires: now + Duration::from_secs(ttl),
        });
        Ok(json!({
            "pairing_id": id,
            "pairing_code": code,
            "expires_at_ms": now_ms() + ttl * 1000,
            "role": role.name(),
        }))
    }

    /// Burns the code even if persisting fails: a code is never usable twice.
    pub fn claim(&self, code: &str, name: String) -> Result<Value> {
        let hash = blake3::hash(code.as_bytes());
        let token = random_secret()?;
        let device_id = random_id("dev")?;
        let digest = *blake3::hash(token.as_bytes()).as_bytes();
        let closed = self.io.lock().unwrap();
        let (device, registry) = {
            let mut state = self.state.lock().unwrap();
            let now = Instant::now();
            state.pairings.retain(|p| p.expires > now);
            let mut hit = None;
            for (i, p) in state.pairings.iter().enumerate() {
                if bool::from(p.digest.ct_eq(hash.as_bytes())) {
                    hit = Some(i);
                }
            }
            let role = state
                .pairings
                .swap_remove(hit.ok_or(Error::Unauthorized)?)
                .role;
            let row = Row {
                device_id,
                name,
                role: role.name().to_owned(),
                digest: hex::encode(digest),
                created_at_ms: now_ms(),
                seen: Seen::default(),
            };
            let device = state.device(row, digest, role);
            let mut registry = state.snapshot();
            registry.devices.push(device.row.clone());
            (device, registry)
        };
        self.write(*closed, &registry)?;
        let reply = json!({
            "device_id": device.row.device_id,
            "device_name": device.row.name,
            "role": device.row.role,
            "token": token,
            "created_at_ms": device.row.created_at_ms,
        });
        self.state.lock().unwrap().devices.push(device);
        Ok(reply)
    }

    /// The lease dies first. If persisting fails the row stays listed, so the
    /// caller sees the error and can retry instead of getting a 404.
    pub fn revoke(&self, id: &str) -> Result<Value> {
        if id.starts_with("static:") {
            return Err(Error::Forbidden);
        }
        let closed = self.io.lock().unwrap();
        let registry = {
            let state = self.state.lock().unwrap();
            let device = state
                .devices
                .iter()
                .find(|d| d.row.device_id == id)
                .ok_or(Error::NotFound)?;
            device.cred.retire();
            let mut registry = state.snapshot();
            registry.devices.retain(|r| r.device_id != id);
            registry
        };
        self.write(*closed, &registry)?;
        let mut state = self.state.lock().unwrap();
        state.devices.retain(|d| d.row.device_id != id);
        Ok(json!({"revoked": true, "device_id": id}))
    }

    pub fn list(&self, policy: &Policy, caller: &Identity) -> Value {
        let current = caller.key();
        let state = self.state.lock().unwrap();
        let mut devices: Vec<Value> = policy
            .static_grants()
            .into_iter()
            .map(|(key, role)| {
                let (kind, label) = key.split_once(':').expect("static key");
                let seen = state.fixed.get(&key);
                let name = if kind == "legacy" {
                    seen.and_then(|s| s.device_label.as_deref())
                        .unwrap_or(label)
                } else {
                    label
                };
                json!({
                    "device_id": format!("static:{label}"),
                    "name": name,
                    "role": role.name(),
                    "created_at_ms": null,
                    "last_sync_at_ms": seen.and_then(|s| s.last_sync_at_ms),
                    "is_current": key == current,
                    "revocable": false,
                })
            })
            .collect();
        devices.extend(state.devices.iter().filter(|d| d.cred.valid()).map(|d| {
            json!({
                "device_id": d.row.device_id,
                "name": d.row.name,
                "role": d.row.role,
                "created_at_ms": d.row.created_at_ms,
                "last_sync_at_ms": d.row.seen.last_sync_at_ms,
                "is_current": d.row.device_id == current,
                "revocable": true,
            })
        }));
        json!({ "devices": devices })
    }

    /// Record a sync; the first one after a flush schedules the next flush.
    pub fn touch(self: &Arc<Self>, caller: &Identity, label: Option<&str>) {
        let key = caller.key();
        let mut state = self.state.lock().unwrap();
        let state = &mut *state;
        let seen = if caller.is_device() {
            match state.devices.iter_mut().find(|d| d.row.device_id == key) {
                Some(d) => &mut d.row.seen,
                None => return,
            }
        } else {
            state.fixed.entry(key).or_default()
        };
        seen.last_sync_at_ms = Some(now_ms());
        if let Some(label) = label {
            seen.device_label = Some(label.to_owned());
        }
        state.dirty = true;
        if !std::mem::replace(&mut state.flush_scheduled, true) {
            // Weak: a pending timer must not delay shutdown.
            let weak = Arc::downgrade(self);
            tokio::spawn(async move {
                tokio::time::sleep(FLUSH_DELAY).await;
                if let Some(devices) = weak.upgrade() {
                    let _ = tokio::task::spawn_blocking(move || {
                        devices.flush(&devices.io.lock().unwrap());
                    })
                    .await;
                }
            });
        }
    }

    /// Final flush; later writes are refused.
    pub fn close(&self) {
        let mut closed = self.io.lock().unwrap();
        self.flush(&closed);
        *closed = true;
    }

    fn flush(&self, closed: &bool) {
        let registry = {
            let mut state = self.state.lock().unwrap();
            state.flush_scheduled = false;
            if *closed || !std::mem::take(&mut state.dirty) {
                return;
            }
            state.snapshot()
        };
        if self.write(*closed, &registry).is_err() {
            self.state.lock().unwrap().dirty = true;
            diagnostic!("cannot save device sync times; will retry on the next sync or shutdown");
        }
    }

    fn write(&self, closed: bool, registry: &Registry) -> Result<()> {
        if closed {
            return Err(Error::Internal);
        }
        let bytes = serde_json::to_vec(registry).map_err(|_| Error::Internal)?;
        let tmp = self.dir.join("registry.json.tmp");
        match fs::remove_file(&tmp) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            other => other?,
        }
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, self.dir.join("registry.json"))?;
        sync_dir(&self.dir)?;
        Ok(())
    }
}
