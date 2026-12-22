use std::{
    fs::File,
    io::Read as _,
    path::{Path, PathBuf},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use anyhow::{Context, bail};
use subtle::ConstantTimeEq;

fn valid_bearer(token: &str) -> bool {
    token.len() >= 32
        && token
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

/// Stores only fixed-width digests. Intentionally does not implement Debug.
#[derive(Clone)]
pub struct Tokens(Arc<[[u8; 32]]>);

impl Tokens {
    pub fn new<I, S>(values: I) -> anyhow::Result<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut digests = Vec::new();
        for value in values {
            let token = value.as_ref();
            if !valid_bearer(token) {
                bail!("invalid token: expected at least 32 characters from [A-Za-z0-9_-]");
            }
            digests.push(*blake3::hash(token.as_bytes()).as_bytes());
        }
        if digests.is_empty() {
            bail!("at least one token is required");
        }
        Ok(Self(digests.into()))
    }

    pub fn load(file: Option<&Path>, comma_separated: Option<&str>) -> anyhow::Result<Self> {
        // The legacy file goes through the same handle checks as the named
        // registry: no symlinked, hard-linked, shared or oversized file ever
        // supplies a bearer secret, and the read buffer is wiped after the
        // digests are taken.
        let contents = file
            .map(|p| open_and_check(p, "tokens file"))
            .transpose()
            .context("cannot read tokens file")?
            .unwrap_or_else(|| Zeroizing::new(Vec::new()));
        let contents = std::str::from_utf8(&contents).context("tokens file must be UTF-8")?;
        Self::new(
            contents
                .lines()
                .map(|l| l.trim_matches([' ', '\t']))
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .chain(
                    comma_separated
                        .filter(|v| !v.is_empty())
                        .into_iter()
                        .flat_map(|s| s.split(',')),
                ),
        )
    }

    pub(crate) fn accepts(&self, token: &[u8]) -> bool {
        self.slot(token).is_some()
    }

    /// The slot of the matching configured secret. Never short circuits:
    /// neither token length nor position in the configured list affects the
    /// comparison time. Duplicate configured secrets coalesce onto one slot.
    pub(crate) fn slot(&self, token: &[u8]) -> Option<usize> {
        let hash = blake3::hash(token);
        let mut found = None;
        for (i, configured) in self.0.iter().enumerate() {
            if bool::from(configured.ct_eq(hash.as_bytes())) {
                found = Some(i);
            }
        }
        found
    }
}

/// Named credential roles. `ro` is authorization to read; `rw` additionally
/// covers the existing write routes. Neither role grants any publisher or
/// operator role in the storage extensions.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Role {
    Ro,
    Rw,
}
impl Role {
    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "ro" => Some(Self::Ro),
            "rw" => Some(Self::Rw),
            _ => None,
        }
    }
    pub(crate) fn can_write(self) -> bool {
        matches!(self, Self::Rw)
    }
    #[allow(dead_code)] // redacted audit (follow-up commit)
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Ro => "ro",
            Self::Rw => "rw",
        }
    }
}

/// One named credential. Only the digest of the secret is kept; the name is a
/// stable non-personal operator alias, never taken from a request header.
// `revoke`/`retired` and the lease-liveness API are wired by the immediate
// revocation commit; keep the shapes stable until then.
#[allow(dead_code)]
pub(crate) struct Credential {
    pub(crate) name: String,
    pub(crate) digest: [u8; 32],
    pub(crate) role: Role,
    /// Stable limiter/audit key that survives rotation while the same
    /// (name, secret, role) grant is re-published by a later revision.
    pub(crate) slot: u64,
    /// Wakes long polls and other waiters when the lease is retired.
    pub(crate) revoke: Arc<tokio::sync::Notify>,
    retired: AtomicBool,
    /// Currently entered storage decisions held on this grant. Reload drain
    /// waits for these to drop to zero.
    entered: AtomicU64,
}

impl Credential {
    pub(crate) fn valid(&self) -> bool {
        !self.retired.load(Ordering::Acquire)
    }
    /// Retire the lease: every context holding it sees `valid() == false`
    /// immediately after the registry swap that dropped this grant.
    pub(crate) fn retire(&self) {
        self.retired.store(true, Ordering::Release);
        // Wake long polls and other lease waiters.
        self.revoke.notify_waiters();
    }
}

pub(crate) struct Registry {
    pub(crate) revision: u64,
    pub(crate) creds: Arc<[Arc<Credential>]>,
}

pub(crate) struct ParsedRegistry {
    pub(crate) registry: Registry,
    /// (name, digest, role) of every row, for reload identity comparison.
    rows: Vec<(String, [u8; 32], Role)>,
}

const MAX_ROWS: usize = 256;
pub(crate) const MAX_FILE: u64 = 128 * 1024;
const HEADER: &str = "ssync-named-tokens 1";

pub(crate) fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_digit() || c.is_ascii_lowercase() => (),
        _ => return false,
    }
    name.len() <= 32
        && chars.all(|c| c.is_ascii_digit() || c.is_ascii_lowercase() || matches!(c, '_' | '-'))
}

/// Parse the named-token file format v1. The whole input is valid or nothing
/// is adopted. Diagnostics name the row number and the reason kind, never the
/// row text, a secret or a digest.
pub(crate) fn parse_named_registry(content: &str) -> anyhow::Result<ParsedRegistry> {
    let mut lines = content.lines();
    if lines.next() != Some(HEADER) {
        bail!("named tokens file must start with \"{HEADER}\"");
    }
    let revision_line = lines
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing revision line"))?;
    let revision = revision_line
        .strip_prefix("revision ")
        .and_then(|r| r.parse::<u64>().ok())
        .filter(|r| *r > 0)
        .ok_or_else(|| anyhow::anyhow!("second line must be \"revision <positive integer>\""))?;
    let mut rows = Vec::new();
    let mut creds = Vec::new();
    for (n, line) in lines.enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if rows.len() >= MAX_ROWS {
            bail!("more than {MAX_ROWS} named credentials");
        }
        let mut fields = line.split_whitespace();
        let (Some(name), Some(role), Some(bearer), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            bail!("row {}: expected \"name role bearer\"", n + 3);
        };
        let Some(role) = Role::parse(role) else {
            bail!("row {}: role must be ro or rw", n + 3);
        };
        if !valid_name(name) {
            bail!("row {}: invalid credential name", n + 3);
        }
        if !valid_bearer(bearer) {
            bail!("row {}: invalid bearer secret", n + 3);
        }
        let digest = *blake3::hash(bearer.as_bytes()).as_bytes();
        if rows.iter().any(|(n, _, _)| n == name) {
            bail!("row {}: duplicate credential name", n + 3);
        }
        if rows.iter().any(|(_, d, _)| *d == digest) {
            bail!("row {}: duplicate bearer secret", n + 3);
        }
        rows.push((name.to_owned(), digest, role));
        creds.push(Arc::new(Credential {
            name: name.to_owned(),
            digest,
            role,
            slot: 0,
            revoke: Arc::new(tokio::sync::Notify::new()),
            retired: AtomicBool::new(false),
            entered: AtomicU64::new(0),
        }));
    }
    Ok(ParsedRegistry {
        registry: Registry {
            revision,
            creds: creds.into(),
        },
        rows,
    })
}

/// A bearer-secret read buffer that wipes itself when it drops. Token files
/// are hashed into BLAKE3 digests on load; the plaintext bytes must not
/// outlive that read in freed heap memory. (A local wrapper: the workspace
/// carries no `zeroize` dependency, and the crate forbids unsafe code, so
/// the wipe is a fill behind [`std::hint::black_box`] optimization barriers
/// instead of volatile writes.)
pub(crate) struct Zeroizing<T: Wipe>(T);

impl<T: Wipe> Zeroizing<T> {
    fn new(inner: T) -> Self {
        Self(inner)
    }

    /// Overwrite the buffer now. Called on drop; exposed so the unit test
    /// can pin the wipe itself.
    fn wipe(&mut self) {
        self.0.wipe();
    }
}

impl<T: Wipe> std::ops::Deref for Zeroizing<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Wipe> Drop for Zeroizing<T> {
    fn drop(&mut self) {
        self.wipe();
    }
}

/// The wipe primitive behind [`Zeroizing`].
pub(crate) trait Wipe {
    fn wipe(&mut self);
}

impl Wipe for Vec<u8> {
    fn wipe(&mut self) {
        for b in self.iter_mut() {
            *b = std::hint::black_box(0);
        }
        std::hint::black_box(&*self);
    }
}

/// Open the token file through its parent directory with O_NOFOLLOW and
/// validate the opened handle: a regular file, not linked, not oversized, with
/// private readability. Never reads through a path the handle did not open.
/// `what` names the file class in every refusal (legacy tokens file or named
/// registry), so both surfaces describe the same checks in their own words.
fn open_and_check(path: &Path, what: &str) -> anyhow::Result<Zeroizing<Vec<u8>>> {
    open_private(path, what, MAX_FILE, true)
}

pub(crate) fn open_private(
    path: &Path,
    what: &str,
    max: u64,
    group_read: bool,
) -> anyhow::Result<Zeroizing<Vec<u8>>> {
    use rustix::{
        fs::{Mode, OFlags, open, openat},
        process::geteuid,
    };
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_owned(),
        _ => PathBuf::from("."),
    };
    let name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("{what} needs a file name"))?;
    let dir = open(&parent, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty())
        .map_err(|e| anyhow::anyhow!("cannot open config directory: {e}"))?;
    let dir_meta = rustix::fs::fstat(&dir)
        .map_err(|e| anyhow::anyhow!("cannot stat config directory: {e}"))?;
    let euid = geteuid().as_raw();
    if dir_meta.st_uid != euid && dir_meta.st_uid != 0 {
        bail!("config directory must be owned by the service account or root");
    }
    if (dir_meta.st_mode & 0o002) != 0 && (dir_meta.st_mode & 0o1000) == 0 {
        bail!("config directory must not be world-writable");
    }
    let file = openat(&dir, name, OFlags::RDONLY | OFlags::NOFOLLOW, Mode::empty())
        .map_err(|e| anyhow::anyhow!("cannot open {what}: {e}"))?;
    let meta = rustix::fs::fstat(&file).map_err(|e| anyhow::anyhow!("cannot stat {what}: {e}"))?;
    use rustix::fs::FileType;
    if FileType::from_raw_mode(meta.st_mode) != FileType::RegularFile {
        bail!("{what} must be a regular file");
    }
    if meta.st_nlink != 1 {
        bail!("{what} must not be hard-linked");
    }
    if meta.st_uid != geteuid().as_raw() && meta.st_uid != 0 {
        bail!("{what} must be owned by the service account or root");
    }
    let mode = meta.st_mode & 0o777;
    if !(matches!(mode, 0o400 | 0o600) || group_read && mode == 0o640) {
        if !group_read {
            bail!("{what} must be private (0600 or 0400)");
        }
        bail!("{what} must be private (0600, or 0640 in a trusted group)");
    }
    if meta.st_size < 0 || meta.st_size as u64 > max {
        bail!("{what} is larger than {max} bytes");
    }
    let file = File::from(file);
    let mut bytes = Vec::new();
    file.take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| anyhow::anyhow!("cannot read {what}: {e}"))?;
    if bytes.len() as u64 > max {
        bail!("{what} is larger than {max} bytes");
    }
    Ok(Zeroizing::new(bytes))
}

/// An immutable set of named credentials with an atomic hot-reload seam.
/// Lookup always takes one consistent snapshot; a swap never leaves a mixture.
// `file`, `next_slot`, `name`, `revision` and `reload` are wired by the
// immediate revocation commit.
#[allow(dead_code)]
pub struct NamedPolicy {
    file: PathBuf,
    current: RwLock<Arc<Registry>>,
    next_slot: SlotAllocator,
    /// Serializes reloads: a second reload while one is in flight is `Busy`.
    reload_lock: std::sync::Mutex<()>,
    /// Grants retired by past reloads that still have entered decisions.
    /// Entries are pruned when their count drains to zero.
    retired: std::sync::Mutex<Vec<Arc<Credential>>>,
}

struct SlotAllocator(AtomicU64);
impl SlotAllocator {
    fn next(&self) -> u64 {
        self.0.fetch_add(1, Ordering::Relaxed)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReloadOutcome {
    /// A higher revision replaced the registry. `draining` reports retired
    /// grants whose already-entered decisions have not finished yet; it is a
    /// snapshot, not completion.
    Applied { revision: u64, draining: bool },
    /// The same revision with identical parsed contents: nothing changed.
    Idempotent { revision: u64 },
}

/// Sanitized reload refusals. Variants never carry file contents, secrets,
/// digests or row text; the last valid policy stays live in every case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReloadRefusal {
    Unreadable,
    Malformed,
    StaleRevision,
    ConflictingContents,
    /// Another reload is already in flight. Once swapped, a reload is never
    /// undone on timeout or disconnect.
    Busy,
}

/// Limiter slots of paired devices start here, clear of every static slot.
pub(crate) const DEVICE_SLOTS: u64 = 1 << 32;

pub(crate) fn credential_from(row: &(String, [u8; 32], Role), slot: u64) -> Arc<Credential> {
    Arc::new(Credential {
        name: row.0.clone(),
        digest: row.1,
        role: row.2,
        slot,
        revoke: Arc::new(tokio::sync::Notify::new()),
        retired: AtomicBool::new(false),
        entered: AtomicU64::new(0),
    })
}

impl NamedPolicy {
    /// Load and validate the configured file. A bad file is a startup error;
    /// there is no fallback to legacy mode.
    pub fn load(path: impl Into<PathBuf>) -> anyhow::Result<Arc<Self>> {
        let file = path.into();
        let bytes = open_and_check(&file, "named tokens file")?;
        let content = str::from_utf8(&bytes).context("named tokens file must be UTF-8")?;
        let parsed = parse_named_registry(content).context("invalid named tokens file")?;
        let next_slot = SlotAllocator(AtomicU64::new(0));
        let creds: Vec<Arc<Credential>> = parsed
            .rows
            .iter()
            .map(|row| credential_from(row, next_slot.next()))
            .collect();
        Ok(Arc::new(Self {
            file,
            current: RwLock::new(Arc::new(Registry {
                revision: parsed.registry.revision,
                creds: creds.into(),
            })),
            next_slot,
            reload_lock: std::sync::Mutex::new(()),
            retired: std::sync::Mutex::new(Vec::new()),
        }))
    }

    #[allow(dead_code)] // revocation follow-up commit
    pub(crate) fn path(&self) -> &Path {
        &self.file
    }

    pub fn revision(&self) -> u64 {
        self.current.read().unwrap().revision
    }

    /// Match a bearer secret without early exit. Returns the exact lease
    /// (credential entry) of the live registry snapshot.
    pub(crate) fn authenticate(&self, token: &[u8]) -> Option<Arc<Credential>> {
        let registry = self.current.read().unwrap().clone();
        let hash = blake3::hash(token);
        let mut found: Option<Arc<Credential>> = None;
        for cred in registry.creds.iter() {
            if bool::from(cred.digest.ct_eq(hash.as_bytes())) {
                found = Some(cred.clone());
            }
        }
        found
    }

    /// Number of still-entered storage decisions on grants that a reload has
    /// retired. `applied_draining` is not completion; zero means drained.
    pub fn draining(&self) -> u64 {
        let mut retired = self.retired.lock().unwrap();
        retired.retain(|c| c.entered.load(Ordering::Acquire) > 0);
        retired
            .iter()
            .map(|c| c.entered.load(Ordering::Acquire))
            .sum()
    }

    /// Re-read and validate the configured file, then atomically replace the
    /// whole registry. A refusal leaves the current policy live. Grants whose
    /// (name, secret, role) triple is unchanged keep their lease and slot;
    /// removed, renamed or re-roled grants are retired immediately. Reloads
    /// are serialized: a concurrent reload is refused as `Busy`.
    pub fn reload(&self) -> Result<ReloadOutcome, ReloadRefusal> {
        let _serialize = self
            .reload_lock
            .try_lock()
            .map_err(|_| ReloadRefusal::Busy)?;
        if self.draining() > 0 {
            return Err(ReloadRefusal::Busy);
        }
        let parsed = {
            let bytes = open_and_check(&self.file, "named tokens file")
                .map_err(|_| ReloadRefusal::Unreadable)?;
            let content = str::from_utf8(&bytes).map_err(|_| ReloadRefusal::Malformed)?;
            parse_named_registry(content).map_err(|_| ReloadRefusal::Malformed)?
        };
        let mut current = self.current.write().unwrap();
        if parsed.registry.revision < current.revision {
            return Err(ReloadRefusal::StaleRevision);
        }
        if parsed.registry.revision == current.revision {
            let same = parsed.rows.len() == current.creds.len()
                && parsed
                    .rows
                    .iter()
                    .zip(current.creds.iter())
                    .all(|((n, d, r), c)| c.name == *n && c.digest == *d && c.role == *r);
            return if same {
                Ok(ReloadOutcome::Idempotent {
                    revision: current.revision,
                })
            } else {
                Err(ReloadRefusal::ConflictingContents)
            };
        }
        let mut creds: Vec<Arc<Credential>> = Vec::with_capacity(parsed.rows.len());
        for row in &parsed.rows {
            let carried = current
                .creds
                .iter()
                .find(|c| c.valid() && c.name == row.0 && c.digest == row.1 && c.role == row.2);
            creds.push(match carried {
                Some(c) => c.clone(),
                None => credential_from(row, self.next_slot.next()),
            });
        }
        let mut draining = false;
        {
            let mut retired = self.retired.lock().unwrap();
            for old in current.creds.iter() {
                if !creds.iter().any(|c| Arc::ptr_eq(c, old)) {
                    old.retire();
                    let entered = old.entered.load(Ordering::Acquire);
                    if entered > 0 {
                        draining = true;
                        retired.push(old.clone());
                    }
                }
            }
        }
        *current = Arc::new(Registry {
            revision: parsed.registry.revision,
            creds: creds.into(),
        });
        Ok(ReloadOutcome::Applied {
            revision: parsed.registry.revision,
            draining,
        })
    }
}

/// The authenticated caller. Holds the exact lease, not just a name: a name
/// re-added by a later revision never revives an old lease.
#[derive(Clone)]
// `lease` and the accessors below are wired by the immediate revocation
// commit and the redacted audit trail.
#[allow(dead_code)]
pub(crate) struct Identity {
    role: Role,
    lease: Lease,
}

#[derive(Clone)]
pub(crate) enum Lease {
    Legacy(#[allow(dead_code)] u64), // read by Identity::slot (revocation follow-up)

    Named(Arc<Credential>),
}

impl Identity {
    pub(crate) fn legacy(slot: usize) -> Self {
        Self {
            role: Role::Rw,
            lease: Lease::Legacy(slot as u64),
        }
    }
    pub(crate) fn named(cred: Arc<Credential>) -> Self {
        Self {
            role: cred.role,
            lease: Lease::Named(cred),
        }
    }
    #[cfg(test)]
    pub(crate) fn retired_for_test() -> Self {
        let cred = Arc::new(Credential {
            name: "test-retired".to_owned(),
            digest: [0u8; 32],
            role: Role::Rw,
            slot: 0,
            revoke: Arc::new(tokio::sync::Notify::new()),
            retired: AtomicBool::new(true),
            entered: AtomicU64::new(0),
        });
        Self::named(cred)
    }
    pub(crate) fn can_write(&self) -> bool {
        self.role.can_write()
    }
    #[allow(dead_code)] // audit trail (follow-up commit)
    pub(crate) fn role(&self) -> Role {
        self.role
    }
    /// Non-personal alias for audit: a configured name; `None` for the
    /// single legacy credential (reported as the fixed `legacy` label).
    pub(crate) fn alias(&self) -> Option<String> {
        match &self.lease {
            Lease::Legacy(_) => None,
            Lease::Named(c) => Some(c.name.clone()),
        }
    }
    #[allow(dead_code)] // audit trail (follow-up commit)
    pub(crate) fn slot(&self) -> u64 {
        match &self.lease {
            Lease::Legacy(s) => *s,
            Lease::Named(c) => c.slot,
        }
    }
    pub(crate) fn is_device(&self) -> bool {
        self.slot() >= DEVICE_SLOTS
    }
    /// Last-sync key: a device ID, `named:<alias>` or `legacy:<slot>`.
    pub(crate) fn key(&self) -> String {
        match &self.lease {
            Lease::Legacy(slot) => format!("legacy:{slot}"),
            Lease::Named(c) if self.is_device() => c.name.clone(),
            Lease::Named(c) => format!("named:{}", c.name),
        }
    }
    /// Is this exact lease still granted by the live registry?
    #[allow(dead_code)]
    pub(crate) fn valid(&self) -> bool {
        match &self.lease {
            Lease::Legacy(_) => true,
            Lease::Named(c) => c.valid(),
        }
    }
    /// Wake source that fires when this lease is retired by a reload.
    pub(crate) fn revoke_signal(&self) -> Option<Arc<tokio::sync::Notify>> {
        match &self.lease {
            Lease::Legacy(_) => None,
            Lease::Named(c) => Some(c.revoke.clone()),
        }
    }
    /// Account an entered storage decision while the lease stays valid. A
    /// denied lease performs no mutation-capable work: reload drain observes
    /// completion when the returned guard drops.
    pub(crate) fn try_enter(&self) -> Option<Entered> {
        match &self.lease {
            Lease::Legacy(_) => Some(Entered(None)),
            Lease::Named(c) => {
                if !c.valid() {
                    return None;
                }
                c.entered.fetch_add(1, Ordering::AcqRel);
                // A reload may have retired the grant between the check and
                // the increment; re-check so a denied lease never enters.
                if !c.valid() {
                    c.entered.fetch_sub(1, Ordering::AcqRel);
                    return None;
                }
                Some(Entered(Some(c.clone())))
            }
        }
    }
}

/// RAII for an entered decision on a named grant. Legacy credentials cannot
/// be revoked and carry no counter.
pub(crate) struct Entered(Option<Arc<Credential>>);

impl Drop for Entered {
    fn drop(&mut self) {
        if let Some(c) = self.0.take() {
            c.entered.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// Startup authorization: legacy unrestricted tokens or a named registry.
#[derive(Clone)]
pub enum Policy {
    Legacy(Tokens),
    Named(Arc<NamedPolicy>),
}

impl Policy {
    pub(crate) fn named(&self) -> Option<Arc<NamedPolicy>> {
        match self {
            Self::Named(n) => Some(n.clone()),
            Self::Legacy(_) => None,
        }
    }

    pub(crate) fn authenticate(&self, token: &[u8]) -> Option<Identity> {
        match self {
            Self::Legacy(t) => t.slot(token).map(Identity::legacy),
            Self::Named(n) => n.authenticate(token).map(Identity::named),
        }
    }

    /// The last-sync key and role of every configured credential.
    pub(crate) fn static_grants(&self) -> Vec<(String, Role)> {
        match self {
            Self::Legacy(t) => (0..t.0.len())
                .map(|slot| (format!("legacy:{slot}"), Role::Rw))
                .collect(),
            Self::Named(n) => {
                let registry = n.current.read().unwrap().clone();
                registry
                    .creds
                    .iter()
                    .map(|c| (format!("named:{}", c.name), c.role))
                    .collect()
            }
        }
    }
}

impl From<Tokens> for Policy {
    fn from(t: Tokens) -> Self {
        Self::Legacy(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    fn write(file: &Path, content: &str, mode: u32) {
        fs::write(file, content).unwrap();
        std::fs::set_permissions(file, fs::Permissions::from_mode(mode)).unwrap();
    }

    const BEARER_A: &str = "AAAA-in-process-named-bearer-0123456789_abcdefghij";
    const BEARER_B: &str = "BBBB-in-process-named-bearer-9876543210_hgfedcba-xyz";

    fn sample_file() -> String {
        format!(
            "ssync-named-tokens 1\nrevision 7\n\n# a comment\nreader ro {BEARER_A}\nwriter rw {BEARER_B}\n"
        )
    }

    #[test]
    fn entered_guards_track_reload_drain() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tokens");
        write(&file, &sample_file(), 0o600);
        let policy = NamedPolicy::load(&file).unwrap();
        let identity = Identity::named(policy.authenticate(BEARER_B.as_bytes()).unwrap());
        let guard = identity.try_enter().expect("live lease enters");
        assert_eq!(policy.draining(), 0);
        // Revision 8 drops the writer; the entered decision keeps draining.
        write(
            &file,
            &format!("ssync-named-tokens 1\nrevision 8\nreader ro {BEARER_A}\n"),
            0o600,
        );
        assert_eq!(
            policy.reload().unwrap(),
            ReloadOutcome::Applied {
                revision: 8,
                draining: true
            }
        );
        assert_eq!(policy.draining(), 1);
        // The retired lease cannot enter a new decision...
        assert!(identity.try_enter().is_none());
        assert!(!identity.valid());
        // ...and drain completes when the entered guard drops.
        drop(guard);
        assert_eq!(policy.draining(), 0);
    }

    #[test]
    fn legacy_leases_enter_without_revocation_state() {
        let identity = Identity::legacy(3);
        assert!(identity.valid());
        assert!(identity.try_enter().is_some());
        assert_eq!(identity.slot(), 3);
        assert!(identity.revoke_signal().is_none());
    }

    /// An alias whose (name, secret, role) triple survives a reload keeps
    /// its credential slot, so its admission bucket (limits keyed by slot)
    /// carries across rotation-file rewrites and row reordering; a removed
    /// or changed grant gets a fresh slot and never inherits a budget.
    #[test]
    fn reload_carries_an_unchanged_alias_slot_for_budget_continuity() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tokens");
        write(&file, &sample_file(), 0o600);
        let policy = NamedPolicy::load(&file).unwrap();
        let slot_of = |t: &str| Identity::named(policy.authenticate(t.as_bytes()).unwrap()).slot();
        let reader_before = slot_of(BEARER_A);
        let writer_before = slot_of(BEARER_B);
        // Revision 8 reorders rows and adds a third credential.
        write(
            &file,
            &format!(
                "ssync-named-tokens 1\nrevision 8\nwriter rw {BEARER_B}\nreader ro {BEARER_A}\nthird ro CCCC-in-process-named-bearer-5555555555_ijklmnopqrst\n"
            ),
            0o600,
        );
        assert_eq!(
            policy.reload().unwrap(),
            ReloadOutcome::Applied {
                revision: 8,
                draining: false
            }
        );
        assert_eq!(slot_of(BEARER_A), reader_before, "reader slot carried");
        assert_eq!(slot_of(BEARER_B), writer_before, "writer slot carried");
        // A renamed grant (same secret, new name) is a different lease: the
        // old slot is retired and the new grant mints a fresh one.
        let third = slot_of("CCCC-in-process-named-bearer-5555555555_ijklmnopqrst");
        write(
            &file,
            &format!(
                "ssync-named-tokens 1\nrevision 9\nrenamed rw {BEARER_B}\nreader ro {BEARER_A}\nthird ro CCCC-in-process-named-bearer-5555555555_ijklmnopqrst\n"
            ),
            0o600,
        );
        policy.reload().unwrap();
        let renamed = slot_of(BEARER_B);
        assert_ne!(renamed, writer_before, "renamed grant never revives a slot");
        assert_eq!(slot_of(BEARER_A), reader_before, "untouched grant carried");
        assert_eq!(
            slot_of("CCCC-in-process-named-bearer-5555555555_ijklmnopqrst"),
            third
        );
    }

    #[test]
    fn parses_rows_comments_and_blank_lines() {
        let parsed = parse_named_registry(&sample_file()).unwrap();
        assert_eq!(parsed.registry.revision, 7);
        assert_eq!(parsed.registry.creds.len(), 2);
        assert_eq!(parsed.registry.creds[0].name, "reader");
        assert_eq!(parsed.registry.creds[0].role, Role::Ro);
        assert_eq!(parsed.registry.creds[1].role, Role::Rw);
    }

    #[test]
    fn zero_rows_deny_everything_but_are_valid() {
        let parsed = parse_named_registry("ssync-named-tokens 1\nrevision 1\n").unwrap();
        assert_eq!(parsed.registry.creds.len(), 0);
    }

    #[test]
    fn rejects_malformed_files_as_a_whole() {
        let bad = [
            "no header\nrevision 1\n",
            "ssync-named-tokens 2\nrevision 1\n",
            "ssync-named-tokens 1\n",
            "ssync-named-tokens 1\nrevision 0\n",
            "ssync-named-tokens 1\nrevision -1\n",
            "ssync-named-tokens 1\nrevision 1 x\n",
            "ssync-named-tokens 1\nrevision 1\nonlytwo fields\n",
            "ssync-named-tokens 1\nrevision 1\nfour fields here now\n",
            "ssync-named-tokens 1\nrevision 1\nadmin ro token-AAAA0123456789012345678901\nadmin rw token-BBBB0123456789012345678901\n",
            "ssync-named-tokens 1\nrevision 1\na ro token-AAAA0123456789012345678901\nb rw token-AAAA0123456789012345678901\n",
            "ssync-named-tokens 1\nrevision 1\nUPPER ro token-AAAA0123456789012345678901\n",
            "ssync-named-tokens 1\nrevision 1\nx admin token-AAAA0123456789012345678901\n",
            "ssync-named-tokens 1\nrevision 1\nx ro short\n",
            "ssync-named-tokens 1\nrevision 1\nx ro token#notacomment012345678901234567\n",
        ];
        for (n, content) in bad.iter().enumerate() {
            assert!(parse_named_registry(content).is_err(), "case {n} accepted");
        }
        // A whole-line comment after the revision is fine even if its text
        // would not parse as a row.
        assert!(
            parse_named_registry("ssync-named-tokens 1\nrevision 1\n# onlytwo fields\n").is_ok()
        );
        // More than 256 rows is refused.
        let mut many = String::from("ssync-named-tokens 1\nrevision 1\n");
        for i in 0..257 {
            many.push_str(&format!("user{i:03} ro token-{i:0>32}\n"));
        }
        assert!(parse_named_registry(&many).is_err());
    }

    #[test]
    fn file_validation_refuses_bad_modes_and_links() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tokens");
        write(&path, &sample_file(), 0o644);
        assert!(NamedPolicy::load(&path).is_err());
        write(&path, &sample_file(), 0o600);
        let policy = NamedPolicy::load(&path).unwrap();
        assert_eq!(policy.revision(), 7);
        assert!(policy.authenticate(BEARER_A.as_bytes()).is_some());
        assert!(
            policy
                .authenticate(b"wrong-token-wrong-token-wrong-token!")
                .is_none()
        );
        // Symlinked config is refused.
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(NamedPolicy::load(&link).is_err());
        // Hard-linked config is refused.
        let hard = dir.path().join("hard");
        fs::hard_link(&path, &hard).unwrap();
        assert!(NamedPolicy::load(&hard).is_err());
    }

    #[test]
    fn token_read_buffers_wipe_on_drop() {
        let mut wiped = Zeroizing::new(b"bearer-secret".to_vec());
        wiped.wipe();
        assert_eq!(wiped.len(), 13);
        assert!(wiped.iter().all(|b| *b == 0));
    }

    #[test]
    fn legacy_token_files_are_held_to_the_same_file_checks() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tokens");
        // A private token file loads and its secret authenticates.
        write(&file, &format!("{BEARER_A}\n"), 0o600);
        let tokens = Tokens::load(Some(&file), None).unwrap();
        assert!(tokens.accepts(BEARER_A.as_bytes()));
        // A symlinked file is refused (O_NOFOLLOW).
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(Tokens::load(Some(&link), None).is_err());
        std::fs::remove_file(&link).unwrap();
        // A hard-linked file is refused (nlink must be one).
        let hard = dir.path().join("hard");
        fs::hard_link(&file, &hard).unwrap();
        assert!(Tokens::load(Some(&hard), None).is_err());
        std::fs::remove_file(&hard).unwrap();
        // 0644 (shared readability) is refused.
        write(&file, &format!("{BEARER_A}\n"), 0o644);
        assert!(Tokens::load(Some(&file), None).is_err());
        // 0400 is fine too (last: the file goes read-only).
        write(&file, &format!("{BEARER_A}\n"), 0o400);
        assert!(Tokens::load(Some(&file), None).is_ok());
    }

    #[test]
    fn token_files_in_world_writable_directories_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared");
        fs::create_dir(&shared).unwrap();
        let file = shared.join("tokens");
        write(&file, &format!("{BEARER_A}\n"), 0o600);
        std::fs::set_permissions(&shared, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(Tokens::load(Some(&file), None).is_err());
        // The same directory is acceptable once it is private again.
        std::fs::set_permissions(&shared, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(Tokens::load(Some(&file), None).is_ok());
    }

    #[test]
    fn reload_swaps_revision_carries_unchanged_grants_and_retires_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tokens");
        write(&path, &sample_file(), 0o600);
        let policy = NamedPolicy::load(&path).unwrap();
        let reader = policy.authenticate(BEARER_A.as_bytes()).unwrap();
        // Idempotent probe with identical contents.
        assert!(matches!(
            policy.reload().unwrap(),
            ReloadOutcome::Idempotent { revision: 7 }
        ));
        // Rotate: reader keeps its grant at a new revision with a new secret
        // for writer removed; a stale revision is refused.
        write(
            &path,
            &format!("ssync-named-tokens 1\nrevision 3\nreader ro {BEARER_A}\n"),
            0o600,
        );
        assert_eq!(policy.reload(), Err(ReloadRefusal::StaleRevision));
        assert_eq!(policy.revision(), 7);
        // Same revision with different contents conflicts.
        write(
            &path,
            &format!("ssync-named-tokens 1\nrevision 7\nreader rw {BEARER_A}\n"),
            0o600,
        );
        assert_eq!(policy.reload(), Err(ReloadRefusal::ConflictingContents));
        // Higher revision: reader is carried, writer retired.
        write(
            &path,
            &format!("ssync-named-tokens 1\nrevision 8\nreader ro {BEARER_A}\n"),
            0o600,
        );
        assert!(matches!(
            policy.reload().unwrap(),
            ReloadOutcome::Applied { revision: 8, .. }
        ));
        assert!(reader.valid());
        // Remove reader entirely: its lease is now invalid.
        write(
            &path,
            &format!("ssync-named-tokens 1\nrevision 9\nwriter rw {BEARER_B}\n"),
            0o600,
        );
        policy.reload().unwrap();
        assert!(!reader.valid());
        assert!(policy.authenticate(BEARER_A.as_bytes()).is_none());
        // Malformed file leaves the last valid policy live.
        write(&path, "ssync-named-tokens 1\nbroken\n", 0o600);
        assert_eq!(policy.reload(), Err(ReloadRefusal::Malformed));
        assert_eq!(policy.revision(), 9);
        assert!(policy.authenticate(BEARER_B.as_bytes()).is_some());
    }
}
