//! Durable registered roots for a managed sync vault: pin roots and
//! restore roots.
//!
//! The storage roadmap requires durable registered roots for "pins and
//! restore dependencies" before any reclamation decision may consider
//! referenced content: a client that needs an old file version pins the
//! exact root id it needs (the server cannot certify ciphertext
//! semantics, so protection is exact, not inferred), and an in-progress
//! or interrupted restore registers its named targets durably, so a lost
//! reply is reconciled by request id instead of re-declared.
//!
//! Both registries are managed-only by construction (they live under the
//! managed root), are bounded, checked text files with a trailing BLAKE3
//! digest (fail closed on any torn, altered or foreign file), survive
//! restarts, and never authorize or perform any removal themselves: the
//! retained namespace is permanent in this build, and the sealed sweep
//! only ever touches explicitly abandoned staging blocks. They are the
//! durable declaration layer a future reclamation planner must honor.
//!
//! # Pin roots (`pins/<label>.root`)
//!
//! ```text
//! ssync-managed-pin 1
//! label <label>                client-chosen stable label (grammar below)
//! target <64 hex>              the exact content id the pin protects
//! unix_micros <u64>            registration wall clock
//! digest <64 hex>              BLAKE3 of all preceding bytes
//! ```
//!
//! A label is 1..=64 ASCII characters, starting alphanumeric, from
//! `[0-9A-Za-z._:-]` — no slash, no leading dot, no path escape. Setting
//! an existing label to the same target replays the recorded root;
//! setting it to a different target is a conflict (a change of intent is
//! an explicit delete plus a fresh set). The target must be present in
//! the retained namespace when the pin is created: a pin names existing
//! history, never a promise.
//!
//! # Restore roots (`restores/<request>.restore`)
//!
//! ```text
//! ssync-managed-restore 1
//! request <64 hex>             the producer's idempotence key
//! state registered|completed
//! targets <n>                  1..=48 content ids
//! target <64 hex>              n lines, strictly ascending id order
//! unix_micros <u64>            registration wall clock
//! completed_unix_micros <u64>  0 unless completed
//! digest <64 hex>              BLAKE3 of all preceding bytes
//! ```
//!
//! Registering replays by request id (same targets: the recorded root;
//! different targets: a conflict). Every named target must be retained
//! at registration. Completion is an explicit, durable, idempotent
//! transition; an unfinished restore stays registered and preserves its
//! declaration — nothing expires it.
#![forbid(unsafe_code)]

use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::checked::{encode_checked, kv, parse_hex32, parse_u64, split_checked_lines};
use crate::directory::{collect_dir_entries, ensure_child, sync_dir};
use crate::reservations::{ContentId, Id, Reservations};

/// Largest number of pin roots on one managed store.
pub const MAX_PINS: usize = 4096;
/// Largest number of restore roots on one managed store.
pub const MAX_RESTORES: usize = 1024;
/// Largest number of targets of one restore root.
pub const MAX_TARGETS: usize = 48;
/// Largest label length in bytes.
pub const MAX_LABEL: usize = 64;
const PINS_DIR: &str = "pins";
const RESTORES_DIR: &str = "restores";
const PIN_SUFFIX: &str = ".root";
const RESTORE_SUFFIX: &str = ".restore";
const PIN_MAGIC: &str = "ssync-managed-pin 1";
const RESTORE_MAGIC: &str = "ssync-managed-restore 1";
/// Inert crash orphans of interrupted writes.
const TMP_PREFIX: &str = ".tmp.";
/// Upper bound per root file: 48 target lines fit far below this.
const ROOT_FILE_MAX_BYTES: usize = 16 * 1024;

fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

/// Typed outcomes for both registries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// No pin root under this label.
    UnknownPin,
    /// No restore root under this request id.
    UnknownRestore,
    /// A named content id is not present in the retained namespace.
    UnknownObject,
    /// The label exists with a different target. Nothing was changed.
    PinConflict,
    /// The request id exists with different targets. Nothing was changed.
    RequestConflict,
    /// The bounded registry is full.
    PinFull(usize),
    /// The bounded registry is full.
    RestoreFull(usize),
    /// A count or length is out of range.
    TooLarge {
        what: &'static str,
        max: u64,
        actual: u64,
    },
    /// A malformed label, an empty or duplicated target set.
    Invalid(&'static str),
    /// On-disk state does not verify; the operation failed closed.
    Corrupt(String),
    /// I/O failure; the operation failed closed.
    Io(io::ErrorKind),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::UnknownPin => write!(f, "no pin root under this label"),
            Error::UnknownRestore => write!(f, "no restore root under this request id"),
            Error::UnknownObject => write!(f, "a named target is not in the retained namespace"),
            Error::PinConflict => write!(f, "the label is pinned to a different target"),
            Error::RequestConflict => {
                write!(f, "the request id is registered with different targets")
            }
            Error::PinFull(cap) => write!(f, "pin registry is full at {cap} roots"),
            Error::RestoreFull(cap) => write!(f, "restore registry is full at {cap} roots"),
            Error::TooLarge { what, max, actual } => {
                write!(f, "{what} {actual} exceeds the maximum {max}")
            }
            Error::Invalid(what) => write!(f, "invalid {what}"),
            Error::Corrupt(why) => write!(f, "corrupt managed root state: {why}"),
            Error::Io(kind) => write!(f, "i/o failure: {kind:?}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e.kind())
    }
}

impl From<String> for Error {
    fn from(why: String) -> Self {
        Error::Corrupt(why)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// One durable pin root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinRoot {
    pub label: String,
    pub target: ContentId,
    pub unix_micros: u64,
}

/// Restore-root lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreState {
    /// Registered and preserved; the restore has not reported completion.
    Registered,
    /// Explicitly completed. Terminal.
    Completed,
}

impl RestoreState {
    pub fn as_str(&self) -> &'static str {
        match self {
            RestoreState::Registered => "registered",
            RestoreState::Completed => "completed",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "registered" => Some(RestoreState::Registered),
            "completed" => Some(RestoreState::Completed),
            _ => None,
        }
    }
}

/// One durable restore root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreRoot {
    pub request: Id,
    pub state: RestoreState,
    /// Strictly ascending content ids.
    pub targets: Vec<ContentId>,
    pub unix_micros: u64,
    pub completed_unix_micros: u64,
}

/// The pin label grammar: 1..=64 bytes, starting alphanumeric, from
/// `[0-9A-Za-z._:-]`. Exposed for the wire layer's early validation.
pub(crate) fn valid_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_LABEL {
        return false;
    }
    bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

fn encode_pin(pin: &PinRoot) -> Vec<u8> {
    let mut body = String::new();
    body.push_str(PIN_MAGIC);
    body.push('\n');
    for (key, value) in [
        ("label", pin.label.clone()),
        ("target", hex::encode(pin.target)),
        ("unix_micros", pin.unix_micros.to_string()),
    ] {
        body.push_str(key);
        body.push(' ');
        body.push_str(&value);
        body.push('\n');
    }
    encode_checked(body.into_bytes())
}

fn parse_pin(bytes: &[u8]) -> Result<PinRoot> {
    if bytes.len() > ROOT_FILE_MAX_BYTES {
        return Err(Error::Corrupt("oversized pin root".into()));
    }
    let body = split_checked_lines(bytes, "pin root")?;
    if body.first() != Some(&PIN_MAGIC) {
        return Err(Error::Corrupt("unknown pin root magic".into()));
    }
    if body.len() != 4 {
        return Err(Error::Corrupt("wrong pin root field count".into()));
    }
    let label = kv(body[1], "label").ok_or_else(|| Error::Corrupt("bad label field".into()))?;
    if !valid_label(label) {
        return Err(Error::Corrupt("pin root label violates the grammar".into()));
    }
    let target = kv(body[2], "target")
        .and_then(parse_hex32)
        .ok_or_else(|| Error::Corrupt("bad target field".into()))?;
    let unix_micros = kv(body[3], "unix_micros")
        .and_then(parse_u64)
        .ok_or_else(|| Error::Corrupt("bad unix_micros field".into()))?;
    let pin = PinRoot {
        label: label.to_string(),
        target,
        unix_micros,
    };
    if encode_pin(&pin) != bytes {
        return Err(Error::Corrupt("non-canonical pin root".into()));
    }
    Ok(pin)
}

fn encode_restore(root: &RestoreRoot) -> Vec<u8> {
    let mut body = String::new();
    body.push_str(RESTORE_MAGIC);
    body.push('\n');
    for (key, value) in [
        ("request", hex::encode(root.request)),
        ("state", root.state.as_str().to_string()),
        ("targets", root.targets.len().to_string()),
    ] {
        body.push_str(key);
        body.push(' ');
        body.push_str(&value);
        body.push('\n');
    }
    for target in &root.targets {
        body.push_str("target ");
        body.push_str(&hex::encode(target));
        body.push('\n');
    }
    for (key, value) in [
        ("unix_micros", root.unix_micros.to_string()),
        (
            "completed_unix_micros",
            root.completed_unix_micros.to_string(),
        ),
    ] {
        body.push_str(key);
        body.push(' ');
        body.push_str(&value);
        body.push('\n');
    }
    encode_checked(body.into_bytes())
}

fn parse_restore(bytes: &[u8]) -> Result<RestoreRoot> {
    if bytes.len() > ROOT_FILE_MAX_BYTES {
        return Err(Error::Corrupt("oversized restore root".into()));
    }
    let body = split_checked_lines(bytes, "restore root")?;
    if body.first() != Some(&RESTORE_MAGIC) {
        return Err(Error::Corrupt("unknown restore root magic".into()));
    }
    if body.len() < 7 {
        return Err(Error::Corrupt("truncated restore root".into()));
    }
    let request = kv(body[1], "request")
        .and_then(parse_hex32)
        .ok_or_else(|| Error::Corrupt("bad request field".into()))?;
    let state = kv(body[2], "state")
        .and_then(RestoreState::parse)
        .ok_or_else(|| Error::Corrupt("bad state field".into()))?;
    let count = kv(body[3], "targets")
        .and_then(parse_u64)
        .ok_or_else(|| Error::Corrupt("bad targets field".into()))?;
    if count == 0 || count as usize > MAX_TARGETS || body.len() != 6 + count as usize {
        return Err(Error::Corrupt("restore root target count mismatch".into()));
    }
    let mut targets = Vec::with_capacity(count as usize);
    for line in &body[4..4 + count as usize] {
        let target = kv(line, "target")
            .and_then(parse_hex32)
            .ok_or_else(|| Error::Corrupt("bad target line".into()))?;
        targets.push(target);
    }
    if !targets.windows(2).all(|w| w[0] < w[1]) {
        return Err(Error::Corrupt(
            "restore root targets are not canonical".into(),
        ));
    }
    let unix_micros = kv(body[4 + count as usize], "unix_micros")
        .and_then(parse_u64)
        .ok_or_else(|| Error::Corrupt("bad unix_micros field".into()))?;
    let completed_unix_micros = kv(body[5 + count as usize], "completed_unix_micros")
        .and_then(parse_u64)
        .ok_or_else(|| Error::Corrupt("bad completed_unix_micros field".into()))?;
    if state == RestoreState::Completed && completed_unix_micros == 0 {
        return Err(Error::Corrupt(
            "completed restore root carries no completion time".into(),
        ));
    }
    if state == RestoreState::Registered && completed_unix_micros != 0 {
        return Err(Error::Corrupt(
            "registered restore root carries a completion time".into(),
        ));
    }
    let root = RestoreRoot {
        request,
        state,
        targets,
        unix_micros,
        completed_unix_micros,
    };
    if encode_restore(&root) != bytes {
        return Err(Error::Corrupt("non-canonical restore root".into()));
    }
    Ok(root)
}

fn read_file_nofollow(path: &Path) -> io::Result<Vec<u8>> {
    let mut file = open_nofollow(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn open_nofollow(path: &Path) -> io::Result<File> {
    match rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    ) {
        Ok(fd) => Ok(File::from(fd)),
        Err(e) => Err(io::Error::from(e)),
    }
}

/// Durably create a checked root file: inert temp name, fsync, atomic
/// rename, directory sync. The rename is the commit point.
fn persist_atomic(dir: &Path, final_name: &str, bytes: &[u8]) -> Result<()> {
    let final_path = dir.join(final_name);
    let mut written = false;
    for attempt in 0u32..16 {
        let tmp = dir.join(format!("{TMP_PREFIX}{final_name}.{attempt}"));
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        };
        std::io::Write::write_all(&mut file, bytes).map_err(|e| Error::Io(e.kind()))?;
        file.sync_all().map_err(|e| Error::Io(e.kind()))?;
        drop(file);
        fs::rename(&tmp, &final_path).map_err(|e| Error::Io(e.kind()))?;
        written = true;
        break;
    }
    if !written {
        return Err(Error::Io(io::ErrorKind::AlreadyExists));
    }
    sync_dir(dir).map_err(|e| Error::Io(e.kind()))?;
    Ok(())
}

struct PinsInner {
    root: PathBuf,
    state: Mutex<HashMap<String, PinRoot>>,
}

/// The durable pin roots of one managed store. Cheap to clone.
#[derive(Clone)]
pub struct ManagedPins {
    inner: Arc<PinsInner>,
}

fn check_retained(reservations: &Reservations, target: &ContentId) -> Result<()> {
    match reservations.verify_retained(target) {
        Ok(true) => Ok(()),
        Ok(false) => Err(Error::UnknownObject),
        Err(crate::reservations::Error::Corrupt(why)) => Err(Error::Corrupt(why)),
        Err(crate::reservations::Error::Io(kind)) => Err(Error::Io(kind)),
        Err(other) => Err(Error::Corrupt(other.to_string())),
    }
}

impl ManagedPins {
    /// Open (and lazily create) the pin registry of a managed store. The
    /// store marker must already be validated. Every file must be a
    /// canonical pin root whose label matches its name; anything else
    /// fails the open closed.
    pub fn open(store_root: &Path) -> Result<Self> {
        let dir = ensure_child(store_root, PINS_DIR)?;
        let entries = fs::read_dir(&dir)?.map(|e| e.map(|entry| (entry.file_name(), entry.path())));
        Self::open_from_entries(dir, entries)
    }

    fn open_from_entries(
        dir: PathBuf,
        entries: impl IntoIterator<Item = io::Result<(std::ffi::OsString, PathBuf)>>,
    ) -> Result<Self> {
        let mut state = HashMap::new();
        let mut entries = collect_dir_entries(entries)?;
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, path) in entries {
            let name = name.to_string_lossy();
            if name.starts_with(TMP_PREFIX) {
                continue; // inert orphans of interrupted writes
            }
            let Some(label) = name.strip_suffix(PIN_SUFFIX) else {
                return Err(Error::Corrupt(format!(
                    "unknown entry {name:?} in {PINS_DIR}/"
                )));
            };
            let bytes = read_file_nofollow(&path)?;
            let pin = parse_pin(&bytes)?;
            if pin.label != label {
                return Err(Error::Corrupt(
                    "pin root is stored under the wrong label".into(),
                ));
            }
            if state.insert(pin.label.clone(), pin).is_some() {
                return Err(Error::Corrupt(
                    "two pin roots claim one label (case-colliding names)".into(),
                ));
            }
        }
        Ok(Self {
            inner: Arc::new(PinsInner {
                root: dir,
                state: Mutex::new(state),
            }),
        })
    }

    /// Register (or exactly replay) a pin root for `label` over `target`.
    /// The target must be present in the retained namespace: a pin names
    /// existing history, never a promise.
    pub fn set(
        &self,
        reservations: &Reservations,
        label: &str,
        target: &ContentId,
    ) -> Result<(bool, PinRoot)> {
        if !valid_label(label) {
            return Err(Error::Invalid("pin label"));
        }
        check_retained(reservations, target)?;
        let mut state = self.inner.state.lock().unwrap();
        if let Some(existing) = state.get(label) {
            if existing.target == *target {
                return Ok((false, existing.clone()));
            }
            return Err(Error::PinConflict);
        }
        if state.len() >= MAX_PINS {
            return Err(Error::PinFull(MAX_PINS));
        }
        let pin = PinRoot {
            label: label.to_string(),
            target: *target,
            unix_micros: now_unix_micros(),
        };
        persist_atomic(
            &self.inner.root,
            &format!("{label}{PIN_SUFFIX}"),
            &encode_pin(&pin),
        )?;
        state.insert(label.to_string(), pin.clone());
        Ok((true, pin))
    }

    /// One pin root.
    pub fn get(&self, label: &str) -> Result<PinRoot> {
        let state = self.inner.state.lock().unwrap();
        state.get(label).cloned().ok_or(Error::UnknownPin)
    }

    /// Every pin root, in ascending label order.
    pub fn list(&self) -> Result<Vec<PinRoot>> {
        let state = self.inner.state.lock().unwrap();
        let mut pins: Vec<PinRoot> = state.values().cloned().collect();
        pins.sort_by(|a, b| a.label.cmp(&b.label));
        Ok(pins)
    }

    /// Remove a pin root. Only the declaration is removed: the retained
    /// namespace is never touched, and no reclaim is implied.
    pub fn delete(&self, label: &str) -> Result<()> {
        let mut state = self.inner.state.lock().unwrap();
        if !state.contains_key(label) {
            return Err(Error::UnknownPin);
        }
        match fs::remove_file(self.inner.root.join(format!("{label}{PIN_SUFFIX}"))) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        sync_dir(&self.inner.root)?;
        state.remove(label);
        Ok(())
    }
}

struct RestoresInner {
    root: PathBuf,
    state: Mutex<HashMap<Id, RestoreRoot>>,
}

/// The durable restore roots of one managed store. Cheap to clone.
#[derive(Clone)]
pub struct ManagedRestores {
    inner: Arc<RestoresInner>,
}

impl ManagedRestores {
    /// Open (and lazily create) the restore registry of a managed store.
    /// Every file must be a canonical restore root whose request id
    /// matches its name; anything else fails the open closed.
    pub fn open(store_root: &Path) -> Result<Self> {
        let dir = ensure_child(store_root, RESTORES_DIR)?;
        let entries = fs::read_dir(&dir)?.map(|e| e.map(|entry| (entry.file_name(), entry.path())));
        Self::open_from_entries(dir, entries)
    }

    fn open_from_entries(
        dir: PathBuf,
        entries: impl IntoIterator<Item = io::Result<(std::ffi::OsString, PathBuf)>>,
    ) -> Result<Self> {
        let mut state = HashMap::new();
        let mut entries = collect_dir_entries(entries)?;
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, path) in entries {
            let name = name.to_string_lossy();
            if name.starts_with(TMP_PREFIX) {
                continue; // inert orphans of interrupted writes
            }
            let Some(stem) = name.strip_suffix(RESTORE_SUFFIX) else {
                return Err(Error::Corrupt(format!(
                    "unknown entry {name:?} in {RESTORES_DIR}/"
                )));
            };
            let Some(request) = parse_hex32(stem) else {
                return Err(Error::Corrupt(format!(
                    "unknown entry {name:?} in {RESTORES_DIR}/"
                )));
            };
            let bytes = read_file_nofollow(&path)?;
            let root = parse_restore(&bytes)?;
            if root.request != request {
                return Err(Error::Corrupt(
                    "restore root is stored under the wrong request id".into(),
                ));
            }
            if state.insert(root.request, root).is_some() {
                return Err(Error::Corrupt(
                    "two restore roots claim one request id".into(),
                ));
            }
        }
        Ok(Self {
            inner: Arc::new(RestoresInner {
                root: dir,
                state: Mutex::new(state),
            }),
        })
    }

    /// Register (or exactly replay) a restore root. The target set is
    /// stored in strict ascending id order; every target must be present
    /// in the retained namespace.
    pub fn register(
        &self,
        reservations: &Reservations,
        request: &Id,
        targets: &[ContentId],
    ) -> Result<(bool, RestoreRoot)> {
        if targets.is_empty() {
            return Err(Error::Invalid("restore target set"));
        }
        if targets.len() > MAX_TARGETS {
            return Err(Error::TooLarge {
                what: "restore target count",
                max: MAX_TARGETS as u64,
                actual: targets.len() as u64,
            });
        }
        let mut sorted = targets.to_vec();
        sorted.sort();
        if sorted.windows(2).any(|w| w[0] == w[1]) {
            return Err(Error::Invalid("duplicate restore target"));
        }
        for target in &sorted {
            check_retained(reservations, target)?;
        }
        let mut state = self.inner.state.lock().unwrap();
        if let Some(existing) = state.get(request) {
            if existing.targets == sorted {
                return Ok((false, existing.clone()));
            }
            return Err(Error::RequestConflict);
        }
        if state.len() >= MAX_RESTORES {
            return Err(Error::RestoreFull(MAX_RESTORES));
        }
        let root = RestoreRoot {
            request: *request,
            state: RestoreState::Registered,
            targets: sorted,
            unix_micros: now_unix_micros(),
            completed_unix_micros: 0,
        };
        persist_atomic(
            &self.inner.root,
            &format!("{}{RESTORE_SUFFIX}", hex::encode(request)),
            &encode_restore(&root),
        )?;
        state.insert(root.request, root.clone());
        Ok((true, root))
    }

    /// One restore root.
    pub fn get(&self, request: &Id) -> Result<RestoreRoot> {
        let state = self.inner.state.lock().unwrap();
        state.get(request).cloned().ok_or(Error::UnknownRestore)
    }

    /// Every restore root, in ascending request-id order.
    pub fn list(&self) -> Result<Vec<RestoreRoot>> {
        let state = self.inner.state.lock().unwrap();
        let mut roots: Vec<RestoreRoot> = state.values().cloned().collect();
        roots.sort_by_key(|root| root.request);
        Ok(roots)
    }

    /// Explicitly, durably complete a registered restore root. The
    /// transition is idempotent: a replay answers the recorded root. The
    /// retained namespace is never touched.
    pub fn complete(&self, request: &Id) -> Result<RestoreRoot> {
        let mut state = self.inner.state.lock().unwrap();
        let existing = state.get(request).ok_or(Error::UnknownRestore)?;
        if existing.state == RestoreState::Completed {
            return Ok(existing.clone());
        }
        let updated = RestoreRoot {
            state: RestoreState::Completed,
            completed_unix_micros: now_unix_micros(),
            ..existing.clone()
        };
        persist_atomic(
            &self.inner.root,
            &format!("{}{RESTORE_SUFFIX}", hex::encode(request)),
            &encode_restore(&updated),
        )?;
        state.insert(*request, updated.clone());
        Ok(updated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed;

    fn temp_store() -> (tempfile::TempDir, PathBuf, Reservations) {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("managed-store");
        managed::init(&root).unwrap();
        let rs = Reservations::open(&root).unwrap();
        (parent, root, rs)
    }

    fn payload(len: usize, fill: u8) -> (ContentId, Vec<u8>) {
        let bytes = vec![fill; len];
        let id = *blake3::hash(&bytes).as_bytes();
        (id, bytes)
    }

    /// Admit one content id into the retained namespace through the real
    /// reserve/stage/promote path.
    fn retain(rs: &Reservations, fill: u8) -> ContentId {
        let (target, bytes) = payload(8, fill);
        let s = rs.create(target, 8).unwrap();
        rs.stage(&s.id, 1, &bytes).unwrap();
        rs.promote(&s.id, 2).unwrap();
        target
    }

    #[test]
    fn pin_lifecycle_is_durable_exact_and_fail_closed() {
        let (_parent, root, rs) = temp_store();
        let pins = ManagedPins::open(&root).unwrap();
        let target = retain(&rs, 1);

        // Labels are strict.
        assert_eq!(
            pins.set(&rs, ".hidden", &target),
            Err(Error::Invalid("pin label"))
        );
        assert_eq!(
            pins.set(&rs, "a/b", &target),
            Err(Error::Invalid("pin label"))
        );
        assert_eq!(pins.set(&rs, "", &target), Err(Error::Invalid("pin label")));
        assert_eq!(
            pins.set(&rs, &"x".repeat(MAX_LABEL + 1), &target),
            Err(Error::Invalid("pin label"))
        );

        // A pin names existing history, never a promise.
        let absent = *blake3::hash(b"absent").as_bytes();
        assert_eq!(pins.set(&rs, "absent", &absent), Err(Error::UnknownObject));

        let (created, pin) = pins.set(&rs, "albums-2024", &target).unwrap();
        assert!(created);
        assert_eq!(pin.label, "albums-2024");
        assert_eq!(pin.target, target);
        // Exact replay.
        let (again, pin2) = pins.set(&rs, "albums-2024", &target).unwrap();
        assert!(!again);
        assert_eq!(pin2, pin);
        // A different target under the same label is a conflict.
        let other = retain(&rs, 2);
        assert_eq!(
            pins.set(&rs, "albums-2024", &other),
            Err(Error::PinConflict)
        );
        assert_eq!(pins.get("albums-2024").unwrap(), pin);
        assert_eq!(pins.list().unwrap(), vec![pin.clone()]);

        // The root file is durable and survives a restart.
        assert!(
            root.join(PINS_DIR)
                .join(format!("albums-2024{PIN_SUFFIX}"))
                .is_file()
        );
        drop(pins);
        let pins = ManagedPins::open(&root).unwrap();
        assert_eq!(pins.get("albums-2024").unwrap(), pin);

        // Deletion removes only the declaration.
        pins.delete("albums-2024").unwrap();
        assert_eq!(pins.get("albums-2024"), Err(Error::UnknownPin));
        assert_eq!(pins.delete("albums-2024"), Err(Error::UnknownPin));
        assert!(
            !root
                .join(PINS_DIR)
                .join(format!("albums-2024{PIN_SUFFIX}"))
                .exists()
        );
        // The retained content is untouched.
        assert!(rs.is_retained(&target));

        // A tampered root file fails the reopen closed (the flip lands
        // inside the body, so the recorded digest no longer matches).
        let (created, pin) = pins.set(&rs, "keep", &other).unwrap();
        assert!(created);
        drop(pins);
        let path = root.join(PINS_DIR).join(format!("keep{PIN_SUFFIX}"));
        let mut bytes = fs::read(&path).unwrap();
        bytes[5] ^= 0x01;
        fs::write(&path, &bytes).unwrap();
        let err = ManagedPins::open(&root)
            .err()
            .expect("tampered pin must fail open");
        assert!(format!("{err}").contains("digest mismatch"), "{err}");
        let _ = pin;
    }

    #[test]
    fn restore_lifecycle_replays_and_completes_durably() {
        let (_parent, root, rs) = temp_store();
        let restores = ManagedRestores::open(&root).unwrap();
        let t1 = retain(&rs, 3);
        let t2 = retain(&rs, 4);
        let request = [7u8; 32];

        // Empty, oversized and duplicate target sets are refused.
        assert_eq!(
            restores.register(&rs, &request, &[]),
            Err(Error::Invalid("restore target set"))
        );
        assert_eq!(
            restores.register(&rs, &request, &[t1, t1]),
            Err(Error::Invalid("duplicate restore target"))
        );
        let absent = *blake3::hash(b"absent").as_bytes();
        assert_eq!(
            restores.register(&rs, &request, &[t1, absent]),
            Err(Error::UnknownObject)
        );
        assert_eq!(
            restores.register(&rs, &request, &vec![t1; MAX_TARGETS + 1]),
            Err(Error::TooLarge {
                what: "restore target count",
                max: MAX_TARGETS as u64,
                actual: (MAX_TARGETS + 1) as u64,
            })
        );

        // Registration stores the set in canonical ascending order.
        let (created, root_reg) = restores.register(&rs, &request, &[t2, t1]).unwrap();
        assert!(created);
        assert_eq!(root_reg.targets, vec![t1, t2]);
        assert_eq!(root_reg.state, RestoreState::Registered);
        // Exact replay (any input order), and a conflict on a different set.
        let (again, replayed) = restores.register(&rs, &request, &[t1, t2]).unwrap();
        assert!(!again);
        assert_eq!(replayed, root_reg);
        let other = retain(&rs, 5);
        assert_eq!(
            restores.register(&rs, &request, &[t1, other]),
            Err(Error::RequestConflict)
        );
        assert_eq!(restores.get(&request).unwrap(), root_reg);
        assert_eq!(restores.get(&[8u8; 32]), Err(Error::UnknownRestore));

        // Completion is durable and idempotent, across a restart.
        let completed = restores.complete(&request).unwrap();
        assert_eq!(completed.state, RestoreState::Completed);
        assert!(completed.completed_unix_micros >= root_reg.unix_micros);
        assert_eq!(restores.complete(&request).unwrap(), completed);
        assert_eq!(restores.complete(&[8u8; 32]), Err(Error::UnknownRestore));
        drop(restores);
        let restores = ManagedRestores::open(&root).unwrap();
        assert_eq!(restores.get(&request).unwrap(), completed);
        assert_eq!(restores.complete(&request).unwrap(), completed);
        assert_eq!(restores.list().unwrap(), vec![completed]);
        // The retained namespace is untouched by any of it.
        assert!(rs.is_retained(&t1) && rs.is_retained(&t2));

        // A registered root that never completes stays registered: the
        // declaration is preserved, nothing expires it.
        let (created, pending) = restores.register(&rs, &[9u8; 32], &[t2]).unwrap();
        assert!(created);
        assert_eq!(pending.state, RestoreState::Registered);
        drop(restores);
        let restores = ManagedRestores::open(&root).unwrap();
        assert_eq!(
            restores.get(&[9u8; 32]).unwrap().state,
            RestoreState::Registered
        );
    }

    #[test]
    fn foreign_or_noncanonical_root_files_fail_the_open_closed() {
        let (_parent, root, rs) = temp_store();
        let pins = ManagedPins::open(&root).unwrap();
        let target = retain(&rs, 6);
        pins.set(&rs, "good", &target).unwrap();
        drop(pins);

        // A foreign file in the registry is refused at open.
        fs::write(root.join(PINS_DIR).join("notes.txt"), b"junk").unwrap();
        let err = ManagedPins::open(&root)
            .err()
            .expect("foreign file must fail open");
        assert!(format!("{err}").contains("unknown entry"), "{err}");
        fs::remove_file(root.join(PINS_DIR).join("notes.txt")).unwrap();

        // A pin stored under the wrong label is refused at open.
        fs::rename(
            root.join(PINS_DIR).join(format!("good{PIN_SUFFIX}")),
            root.join(PINS_DIR).join(format!("other{PIN_SUFFIX}")),
        )
        .unwrap();
        let err = ManagedPins::open(&root)
            .err()
            .expect("mislabeled pin must fail open");
        assert!(format!("{err}").contains("wrong label"), "{err}");
        fs::rename(
            root.join(PINS_DIR).join(format!("other{PIN_SUFFIX}")),
            root.join(PINS_DIR).join(format!("good{PIN_SUFFIX}")),
        )
        .unwrap();

        // A torn temp orphan is inert and never blocks.
        fs::write(
            root.join(PINS_DIR).join(format!(".tmp.good{PIN_SUFFIX}.0")),
            b"half",
        )
        .unwrap();
        let pins = ManagedPins::open(&root).unwrap();
        assert_eq!(pins.list().unwrap().len(), 1);
    }

    #[test]
    fn managed_roots_open_propagates_readdir_io_error() {
        let (_parent, root, _rs) = temp_store();
        let pins_dir = ensure_child(&root, PINS_DIR).unwrap();
        let err = ManagedPins::open_from_entries(
            pins_dir,
            vec![Err(io::Error::new(
                io::ErrorKind::Other,
                "injected readdir failure",
            ))],
        )
        .err()
        .expect("readdir error must fail ManagedPins open closed");
        assert_eq!(err, Error::Io(io::ErrorKind::Other));

        let restores_dir = ensure_child(&root, RESTORES_DIR).unwrap();
        let err = ManagedRestores::open_from_entries(
            restores_dir,
            vec![Err(io::Error::new(
                io::ErrorKind::Other,
                "injected readdir failure",
            ))],
        )
        .err()
        .expect("readdir error must fail ManagedRestores open closed");
        assert_eq!(err, Error::Io(io::ErrorKind::Other));
    }

    #[test]
    fn pin_delete_preserves_in_memory_state_when_unlink_fails() {
        use std::os::unix::fs::PermissionsExt;

        struct RestorePerm(PathBuf);
        impl Drop for RestorePerm {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
            }
        }

        let (_parent, root, rs) = temp_store();
        let pins = ManagedPins::open(&root).unwrap();
        let t1 = retain(&rs, 10);
        let t2 = retain(&rs, 11);
        let (created, pin) = pins.set(&rs, "keep", &t1).unwrap();
        assert!(created);

        let pins_dir = root.join(PINS_DIR);
        let _guard = RestorePerm(pins_dir.clone());
        fs::set_permissions(&pins_dir, fs::Permissions::from_mode(0o500)).unwrap();

        let err = pins
            .delete("keep")
            .expect_err("delete in read-only pins dir must fail");
        assert_eq!(err, Error::Io(io::ErrorKind::PermissionDenied));
        // In-memory state must remain intact after failed unlink.
        assert_eq!(pins.get("keep").unwrap(), pin);
        assert_eq!(pins.list().unwrap(), vec![pin.clone()]);
        assert_eq!(pins.set(&rs, "keep", &t2), Err(Error::PinConflict));

        fs::set_permissions(&pins_dir, fs::Permissions::from_mode(0o700)).unwrap();
        pins.delete("keep").unwrap();
        assert_eq!(pins.get("keep"), Err(Error::UnknownPin));
    }

    #[test]
    fn pin_and_restore_reject_invalid_or_uncommitted_retained_entries() {
        use std::os::unix::fs::symlink;

        let (_parent, root, rs) = temp_store();
        let pins = ManagedPins::open(&root).unwrap();
        let restores = ManagedRestores::open(&root).unwrap();
        let valid = retain(&rs, 20);

        // 1. Symlink at retained path must fail closed as Corrupt.
        let sym_target = *blake3::hash(b"symlink-target").as_bytes();
        let sym_path = rs.retained_path(&sym_target);
        fs::create_dir_all(sym_path.parent().unwrap()).unwrap();
        symlink(rs.retained_path(&valid), &sym_path).unwrap();
        assert!(matches!(
            pins.set(&rs, "sym", &sym_target),
            Err(Error::Corrupt(_))
        ));
        assert!(matches!(
            restores.register(&rs, &[1u8; 32], &[sym_target]),
            Err(Error::Corrupt(_))
        ));
        assert_eq!(pins.get("sym"), Err(Error::UnknownPin));
        assert_eq!(restores.get(&[1u8; 32]), Err(Error::UnknownRestore));

        // 2. Directory at retained path must fail closed as Corrupt.
        let dir_target = *blake3::hash(b"dir-target").as_bytes();
        let dir_path = rs.retained_path(&dir_target);
        fs::create_dir_all(&dir_path).unwrap();
        assert!(matches!(
            pins.set(&rs, "dir", &dir_target),
            Err(Error::Corrupt(_))
        ));
        assert!(matches!(
            restores.register(&rs, &[2u8; 32], &[dir_target]),
            Err(Error::Corrupt(_))
        ));

        // 3. Corrupt file (wrong BLAKE3 digest) must fail closed as Corrupt.
        let bad_target = *blake3::hash(b"expected-bytes").as_bytes();
        let bad_path = rs.retained_path(&bad_target);
        fs::create_dir_all(bad_path.parent().unwrap()).unwrap();
        fs::write(&bad_path, b"corrupted-bytes").unwrap();
        assert!(matches!(
            pins.set(&rs, "bad", &bad_target),
            Err(Error::Corrupt(_))
        ));
        assert!(matches!(
            restores.register(&rs, &[3u8; 32], &[bad_target]),
            Err(Error::Corrupt(_))
        ));

        // 4. Empty file at retained path must fail closed as Corrupt.
        let empty_target = *blake3::hash(b"").as_bytes();
        let empty_path = rs.retained_path(&empty_target);
        fs::create_dir_all(empty_path.parent().unwrap()).unwrap();
        fs::write(&empty_path, b"").unwrap();
        assert!(matches!(
            pins.set(&rs, "empty", &empty_target),
            Err(Error::Corrupt(_))
        ));
        assert!(matches!(
            restores.register(&rs, &[4u8; 32], &[empty_target]),
            Err(Error::Corrupt(_))
        ));

        // 5. Uncommitted staged reservation with a leftover hard link (e.g.
        //    crash after hard_link before commit) must be rejected until
        //    admission completes.
        let bytes = b"staged-not-yet-committed";
        let staged_target = *blake3::hash(bytes).as_bytes();
        let s = rs.create(staged_target, bytes.len() as u64).unwrap();
        let staged = rs.stage(&s.id, s.generation, bytes).unwrap();
        let stage_path = root
            .join("staging")
            .join(format!("{}.stage", hex::encode(s.id)));
        let retained_path = rs.retained_path(&staged_target);
        fs::create_dir_all(retained_path.parent().unwrap()).unwrap();
        fs::hard_link(&stage_path, &retained_path).unwrap();

        assert_eq!(
            pins.set(&rs, "uncommitted", &staged_target),
            Err(Error::UnknownObject)
        );
        assert_eq!(
            restores.register(&rs, &[5u8; 32], &[staged_target]),
            Err(Error::UnknownObject)
        );

        // Once admission durably completes, both pin and restore succeed.
        rs.promote(&s.id, staged.generation).unwrap();
        assert!(pins.set(&rs, "committed", &staged_target).unwrap().0);
        assert!(
            restores
                .register(&rs, &[5u8; 32], &[staged_target])
                .unwrap()
                .0
        );
    }
}
