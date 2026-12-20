//! WinFsp mount semantics: name policy, node identity, authenticated core reads,
//! encrypted overlay writes, and the 800 ms auto-flush lane. Nothing here logs names
//! or contents; error text is static. Only `winfsp.rs` knows Win32.
use crate::overlay::{self, Shared};
use anyhow::Result;
use ssync_core::{FileReader, NodeKind, SortKey, Vault};
use ssync_format::{
    FileKey, Id, ROOT_ID, blob::WRITER_CHUNK_SIZE as CHUNK, blob::writer_chunk_count, blob_id,
    chunk_len, record::FileInfo, seal_chunk,
};
use ssync_net::{Remote, TransportInterrupt};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

pub const ROOT: u64 = 1;
/// Interned core nodes live above this handle; overlay handles stay small.
const CORE_BASE: u64 = 1 << 63;
pub const NOT_CONTENT_INDEXED: u32 = 0x2000;
/// Explorer and indexer junk that must never appear or be creatable.
const BLOCKED: [&str; 5] = [
    "thumbs.db",
    "ehthumbs.db",
    "desktop.ini",
    "$recycle.bin",
    "system volume information",
];

/// Windows reserved DOS device names (invalid as base name or before the first dot).
const RESERVED_DOS: [&str; 22] = [
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// Maximum filename component length in UTF-16 code units (matches `VolumeParams.max_component`).
pub const MAX_COMPONENT_LEN: usize = 255;

/// Windows junk names, alternate data streams (`file:Zone.Identifier`), and hostile
/// Windows path components (`..`, separators, control chars, DOS devices, trailing `.`/` `, >255 UTF-16).
pub fn blocked(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." {
        return true;
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return true;
    }
    if name.bytes().any(|b| {
        b <= 0x1f
            || matches!(
                b,
                b':' | b'/' | b'\\' | b'*' | b'?' | b'"' | b'<' | b'>' | b'|'
            )
    }) {
        return true;
    }
    if name.encode_utf16().count() > MAX_COMPONENT_LEN {
        return true;
    }
    let stem = name.split('.').next().unwrap_or(name);
    if RESERVED_DOS.iter().any(|r| stem.eq_ignore_ascii_case(r)) {
        return true;
    }
    BLOCKED.iter().any(|b| name.eq_ignore_ascii_case(b))
}

fn reserved_at(parent: u64, name: &str) -> bool {
    parent == ROOT && name.eq_ignore_ascii_case(ssync_core::TRASH_DIR_NAME)
}

/// Owner and protected DACL: the current user only, full control.
pub fn sddl_user_only(sid: &str) -> String {
    format!("O:{sid}G:{sid}D:P(A;;FA;;;{sid})")
}

/// `InstallDir` from HKLM must be a local drive-qualified absolute path (`X:\...`) without traversal.
pub fn winfsp_dll(install_dir: &str) -> Option<String> {
    let bytes = install_dir.as_bytes();
    let drive_abs = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');
    if !drive_abs {
        return None;
    }
    let d = install_dir.trim_end_matches(['\\', '/']);
    let arch = match std::env::consts::ARCH {
        "x86" => "x86",
        "aarch64" => "a64",
        _ => "x64",
    };
    (!d.is_empty() && !d.split(['\\', '/']).any(|c| c == ".."))
        .then(|| format!(r"{d}\bin\winfsp-{arch}.dll"))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    AccessDenied,
    NameCollision,
    NotFound,
    NotDirectory,
    IsDirectory,
    NotEmpty,
    ReadOnly,
    Inval,
    NoSpace,
    Other,
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for Error {}

#[derive(Clone, Copy, Debug)]
pub struct Attr {
    pub id: u64,
    pub dir: bool,
    pub size: u64,
    pub writable: bool,
    pub mtime_ms: i64,
}

pub struct Vfs {
    pub vault: Vault,
    pub overlay: Shared,
    /// Upload identities for staged handles (the server node id).
    staged: HashMap<u64, Id>,
    /// Cached blob upload per staged handle `(generation, FileInfo)` so retries reuse blobs.
    uploaded: HashMap<u64, (u64, FileInfo)>,
    nodes: HashMap<u64, Id>,
    by_node: HashMap<Id, u64>,
    next_core: u64,
    publishing: HashSet<u64>,
    pub closing: bool,
    pub flush_lane: Arc<Mutex<()>>,
}

impl Vfs {
    pub fn new(vault: Vault, overlay: Shared) -> Self {
        Self {
            vault,
            overlay,
            staged: HashMap::new(),
            uploaded: HashMap::new(),
            nodes: HashMap::from([(ROOT, ROOT_ID)]),
            by_node: HashMap::from([(ROOT_ID, ROOT)]),
            next_core: CORE_BASE,
            publishing: Default::default(),
            closing: false,
            flush_lane: Default::default(),
        }
    }

    fn lock_overlay(&self) -> Result<MutexGuard<'_, overlay::Overlay>, Error> {
        self.overlay.lock().map_err(|_| Error::Other)
    }

    /// Wipe every staged plaintext handle and key. Used on lock and unmount.
    pub fn wipe(&mut self) {
        self.overlay
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.staged.clear();
        self.uploaded.clear();
        self.publishing.clear();
    }

    pub fn pending(&self) -> usize {
        self.staged.len()
    }

    pub fn check_flushable(&mut self) -> anyhow::Result<()> {
        if self
            .lock_overlay()?
            .entries()
            .any(|(_, e)| e.open_handles != 0)
        {
            return Err(ssync_core::SsyncError::Conflict("staged files are open".into()).into());
        }
        self.closing = true;
        Ok(())
    }

    #[cfg(test)]
    pub fn open_handle(&mut self, id: u64) -> Result<(), Error> {
        self.open_handle_mode(id, true).map(|_| ())
    }

    pub fn open_handle_mode(&mut self, id: u64, write_intent: bool) -> Result<bool, Error> {
        let mut o = self.lock_overlay()?;
        if let Some(e) = o.get(id) {
            if self.closing || self.publishing.contains(&id) {
                if write_intent && !e.dir {
                    return Err(Error::ReadOnly);
                }
                return Ok(false);
            }
            o.open_handle(id);
            return Ok(true);
        }
        Ok(false)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn is_publishing_dir(&self, id: u64) -> bool {
        self.publishing.contains(&id)
            && self
                .lock_overlay()
                .ok()
                .and_then(|o| o.get(id).map(|e| e.dir))
                .unwrap_or(false)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn committed_head_seq(&self, id: u64) -> Option<u64> {
        let cid = self.core_id(id).ok()?;
        self.vault
            .node_source(&hex::encode(cid))
            .ok()
            .map(|s| s.seq)
    }

    pub fn close_handle(&mut self, id: u64) {
        if let Ok(mut o) = self.overlay.lock() {
            o.close_handle(id);
        }
    }

    fn intern(&mut self, node: Id) -> u64 {
        if let Some(&id) = self.by_node.get(&node) {
            return id;
        }
        let id = self.next_core;
        self.next_core += 1;
        self.nodes.insert(id, node);
        self.by_node.insert(node, id);
        id
    }

    fn parse(s: &str) -> Result<Id, Error> {
        let mut id = [0; 16];
        hex::decode_to_slice(s, &mut id).map_err(|_| Error::Inval)?;
        Ok(id)
    }

    fn core_id(&self, id: u64) -> Result<Id, Error> {
        self.nodes.get(&id).copied().ok_or(Error::NotFound)
    }

    /// A handle is writable only while it is staged (new); core nodes are read-only.
    fn mutable(&self, o: &overlay::Overlay, id: u64) -> Result<(), Error> {
        if self.closing || self.publishing.contains(&id) {
            return Err(Error::ReadOnly);
        }
        o.get(id).map(|_| ()).ok_or(Error::ReadOnly)
    }

    pub fn find(&mut self, parent: u64, name: &str) -> Result<Option<u64>, Error> {
        if blocked(name) || reserved_at(parent, name) {
            return Ok(None);
        }
        let folded = name.to_lowercase();
        Ok(self
            .readdir(parent, None)?
            .into_iter()
            .find(|(_, name, _)| name.to_lowercase() == folded)
            .map(|(id, _, _)| id))
    }

    pub fn getattr(&mut self, id: u64) -> Result<Attr, Error> {
        if id == ROOT {
            return Ok(Attr {
                id,
                dir: true,
                size: 0,
                writable: false,
                mtime_ms: 0,
            });
        }
        {
            let o = self.lock_overlay()?;
            if let Some(e) = o.get(id) {
                return Ok(Attr {
                    id,
                    dir: e.dir,
                    size: e.len,
                    writable: true,
                    mtime_ms: 0,
                });
            }
        }
        let node = self
            .vault
            .get_node(hex::encode(self.core_id(id)?))
            .map_err(|_| Error::NotFound)?;
        Ok(Attr {
            id,
            dir: node.kind == NodeKind::Dir,
            size: node.size,
            writable: false,
            mtime_ms: node.mtime_ms,
        })
    }

    /// Directory entries in directory order (case-insensitive name), past `marker`.
    /// Blocked names are never listed.
    pub fn readdir(
        &mut self,
        dir: u64,
        marker: Option<&str>,
    ) -> Result<Vec<(u64, String, Attr)>, Error> {
        if !self.getattr(dir)?.dir {
            return Err(Error::NotDirectory);
        }
        let mut out: Vec<(u64, String, Attr)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        {
            let o = self.lock_overlay()?;
            let ids: Vec<u64> = o.entries().map(|(id, _)| id).collect();
            for id in ids {
                let Some(e) = o.get(id) else { continue };
                if e.parent != dir || blocked(&e.name) || reserved_at(dir, &e.name) {
                    continue;
                }
                if !seen.insert(e.name.to_lowercase()) {
                    continue;
                }
                out.push((
                    id,
                    e.name.clone(),
                    Attr {
                        id,
                        dir: e.dir,
                        size: e.len,
                        writable: true,
                        mtime_ms: 0,
                    },
                ));
            }
            if o.get(dir).is_some() {
                drop(o);
                return Ok(sort_past(out, marker));
            }
        }
        let hex = hex::encode(self.core_id(dir)?);
        let mut offset = 0;
        loop {
            let page = self
                .vault
                .list_children(hex.clone(), SortKey::Name, false, offset, 256)
                .map_err(|_| Error::Other)?;
            let len = page.len();
            for n in page {
                if blocked(&n.display_name)
                    || reserved_at(dir, &n.display_name)
                    || !seen.insert(n.display_name.to_lowercase())
                {
                    continue;
                }
                let id = self.intern(Self::parse(&n.id).map_err(|_| Error::Other)?);
                out.push((
                    id,
                    n.display_name,
                    Attr {
                        id,
                        dir: n.kind == NodeKind::Dir,
                        size: n.size,
                        writable: false,
                        mtime_ms: n.mtime_ms,
                    },
                ));
            }
            if len < 256 {
                break;
            }
            offset += 256;
        }
        Ok(sort_past(out, marker))
    }

    #[cfg(test)]
    pub fn read(&mut self, id: u64, at: u64, out: &mut [u8]) -> Result<usize, Error> {
        match self.read_local(id, at, out)? {
            Ok(n) => Ok(n),
            Err(reader) => Self::read_core(&reader, at, out, None),
        }
    }

    pub fn parent_attr(&mut self, id: u64) -> Attr {
        let parent = self
            .lock_overlay()
            .ok()
            .and_then(|o| o.get(id).map(|e| e.parent))
            .or_else(|| {
                let core = self.core_id(id).ok()?;
                let src = self.vault.node_source(&hex::encode(core)).ok()?;
                Some(self.intern(src.parent_id))
            })
            .unwrap_or(ROOT);
        self.getattr(parent).unwrap_or(Attr {
            id: ROOT,
            dir: true,
            size: 0,
            writable: false,
            mtime_ms: 0,
        })
    }

    pub fn read_local(
        &mut self,
        id: u64,
        at: u64,
        out: &mut [u8],
    ) -> Result<Result<usize, FileReader>, Error> {
        if id == ROOT {
            return Err(Error::IsDirectory);
        }
        let core = {
            let o = self.lock_overlay()?;
            match o.get(id) {
                Some(e) if e.dir => return Err(Error::IsDirectory),
                Some(_) => return Ok(Ok(o.read(id, at, out).map_err(|_| Error::Other)?)),
                None => self.core_id(id)?,
            }
        };
        let hex_id = hex::encode(core);
        if self
            .vault
            .get_node(hex_id.clone())
            .map_err(|_| Error::NotFound)?
            .kind
            == NodeKind::Dir
        {
            return Err(Error::IsDirectory);
        }
        let reader = self.vault.open_file(hex_id).map_err(|_| Error::NotFound)?;
        Ok(Err(reader))
    }

    pub fn read_core(
        reader: &FileReader,
        at: u64,
        out: &mut [u8],
        stop: Option<Arc<TransportInterrupt>>,
    ) -> Result<usize, Error> {
        if reader.size().map_err(|_| Error::Other)? <= at {
            return Ok(0);
        }
        let want = out.len().try_into().map_err(|_| Error::Inval)?;
        let bytes = Zeroizing::new(
            match stop {
                Some(stop) => reader.read_interruptible(at, want, stop),
                None => reader.read(at, want),
            }
            .map_err(|_| Error::Other)?,
        );
        let n = bytes.len().min(out.len());
        out[..n].copy_from_slice(&bytes[..n]);
        Ok(n)
    }

    pub fn write(&mut self, id: u64, at: u64, input: &[u8]) -> Result<(), Error> {
        {
            let mut o = self.lock_overlay()?;
            self.mutable(&o, id)?;
            if o.get(id).ok_or(Error::NotFound)?.dir {
                return Err(Error::IsDirectory);
            }
            o.write(id, at, input).map_err(|_| Error::NoSpace)?;
        }
        self.uploaded.remove(&id);
        Ok(())
    }

    pub fn truncate(&mut self, id: u64, len: u64) -> Result<(), Error> {
        {
            let mut o = self.lock_overlay()?;
            self.mutable(&o, id)?;
            if o.get(id).ok_or(Error::NotFound)?.dir {
                return Err(Error::IsDirectory);
            }
            o.truncate(id, len).map_err(|_| Error::NoSpace)?;
        }
        self.uploaded.remove(&id);
        Ok(())
    }

    pub fn create(&mut self, parent: u64, name: &str, dir: bool) -> Result<u64, Error> {
        if blocked(name) || reserved_at(parent, name) {
            return Err(Error::AccessDenied);
        }
        if self.closing {
            return Err(Error::ReadOnly);
        }
        if !self.getattr(parent)?.dir {
            return Err(Error::NotDirectory);
        }
        if self.find(parent, name)?.is_some() {
            return Err(Error::NameCollision);
        }
        let node = random_id().map_err(|_| Error::Other)?;
        let mut o = self.lock_overlay()?;
        let id = o
            .insert(parent, name.to_owned(), dir)
            .map_err(|_| Error::NoSpace)?;
        drop(o);
        self.staged.insert(id, node);
        Ok(id)
    }

    pub fn remove(&mut self, id: u64) -> Result<(), Error> {
        let mut o = self.lock_overlay()?;
        self.mutable(&o, id)?;
        if o.entries().any(|(_, e)| e.parent == id) {
            return Err(Error::NotEmpty);
        }
        o.remove(id);
        drop(o);
        self.staged.remove(&id);
        self.uploaded.remove(&id);
        Ok(())
    }

    pub fn rename(&mut self, id: u64, parent: u64, name: &str, replace: bool) -> Result<(), Error> {
        if blocked(name) || reserved_at(parent, name) {
            return Err(Error::AccessDenied);
        }
        if self.closing {
            return Err(Error::ReadOnly);
        }
        if !self.getattr(parent)?.dir {
            return Err(Error::NotDirectory);
        }
        let is_staged = self.lock_overlay()?.get(id).is_some();
        if !is_staged {
            if id == ROOT {
                return Err(Error::AccessDenied);
            }
            let core_id = self.core_id(id)?;
            let parent_core_id = self.core_id(parent).map_err(|_| Error::ReadOnly)?;
            let hex_id = hex::encode(core_id);
            let current = self
                .vault
                .get_node(hex_id.clone())
                .map_err(|_| Error::NotFound)?;
            if current.kind != NodeKind::Dir {
                return Err(Error::ReadOnly);
            }
            if let Some(existing) = self.find(parent, name)? {
                if existing != id {
                    return Err(if replace {
                        Error::ReadOnly
                    } else {
                        Error::NameCollision
                    });
                }
                if current.name == name {
                    return Ok(());
                }
            }
            let map_err = |e: ssync_core::SsyncError| match e {
                ssync_core::SsyncError::NotFound => Error::NotFound,
                ssync_core::SsyncError::Locked | ssync_core::SsyncError::NotConfigured => {
                    Error::ReadOnly
                }
                ssync_core::SsyncError::InvalidArgument(_) => Error::Inval,
                ssync_core::SsyncError::Conflict(msg) => {
                    if msg.contains("cycle") {
                        Error::Inval
                    } else {
                        Error::NameCollision
                    }
                }
                ssync_core::SsyncError::NoSpace => Error::NoSpace,
                ssync_core::SsyncError::Protocol(msg)
                    if msg.eq_ignore_ascii_case("forbidden") =>
                {
                    Error::ReadOnly
                }
                _ => Error::Other,
            };
            let src = self.vault.node_source(&hex_id).map_err(map_err)?;
            if src.parent_id != parent_core_id {
                self.vault
                    .move_nodes(vec![hex_id.clone()], hex::encode(parent_core_id))
                    .map_err(map_err)?;
            }
            if current.name != name {
                self.vault
                    .rename_node(hex_id, name.to_owned())
                    .map_err(map_err)?;
            }
            return Ok(());
        }
        {
            let o = self.lock_overlay()?;
            self.mutable(&o, id)?;
            let is_dir = o.get(id).ok_or(Error::NotFound)?.dir;
            if is_dir {
                let mut cur = parent;
                loop {
                    if cur == id {
                        return Err(Error::Inval);
                    }
                    match o.get(cur) {
                        Some(e) => cur = e.parent,
                        None => break,
                    }
                }
            }
        }
        let existing = self.find(parent, name)?;
        let mut removed_target = None;
        {
            let mut o = self.lock_overlay()?;
            self.mutable(&o, id)?;
            if let Some(t) = existing {
                if t != id {
                    if !replace {
                        return Err(Error::NameCollision);
                    }
                    self.mutable(&o, t)?;
                    if o.entries().any(|(_, e)| e.parent == t) {
                        return Err(Error::NotEmpty);
                    }
                    o.remove(t);
                    removed_target = Some(t);
                }
            }
            o.rename(id, parent, name.to_owned())
                .map_err(|_| Error::Other)?;
        }
        if let Some(t) = removed_target {
            self.staged.remove(&t);
            self.uploaded.remove(&t);
        }
        Ok(())
    }

    fn complete_staged(&mut self, id: u64, generation: u64, node: Id) -> Result<bool, Error> {
        let removed = self.lock_overlay()?.complete(id, generation);
        if removed {
            self.staged.remove(&id);
            self.uploaded.remove(&id);
            self.nodes.insert(id, node);
            self.by_node.insert(node, id);
        }
        Ok(removed)
    }
}

struct FlushCandidate {
    id: u64,
    generation: u64,
    parent_id: Id,
    name: String,
    dir: bool,
    size: u64,
    node: Id,
    cached_file: Option<FileInfo>,
    vault: Vault,
    overlay: Shared,
}

/// Auto-flush on a shared `Vfs`: releases the `Vfs` mutex across all network I/O so
/// filesystem callbacks never block on uploads. Reuses uploaded blobs across retries,
/// maps flushed directories into `nodes` so children publish cleanly, skips failing
/// entries so they do not head-of-line block others, and aborts promptly on `stop`.
pub fn flush_shared(
    vfs: &Arc<Mutex<Vfs>>,
    sink: impl FnOnce() -> Result<Box<dyn Remote>>,
    force: bool,
    stop: &Arc<TransportInterrupt>,
) -> Result<u64> {
    let lane = vfs.lock().map_err(|_| Error::Other)?.flush_lane.clone();
    let _lane = lane.lock().map_err(|_| Error::Other)?;
    if stop.is_interrupted() {
        return Err(ssync_core::SsyncError::Cancelled.into());
    }
    let sink = sink()?;
    let mut flushed = 0u64;
    let mut skipped: HashSet<u64> = HashSet::new();
    let mut last_err: Option<anyhow::Error> = None;
    loop {
        if stop.is_interrupted() {
            return Err(anyhow::anyhow!("interrupted"));
        }
        let next = {
            let mut v = vfs.lock().map_err(|_| Error::Other)?;
            let due = v
                .lock_overlay()?
                .due_excluding(Instant::now(), force, &skipped);
            let Some((id, generation)) = due else { break };
            let snapshot = {
                let o = v.lock_overlay()?;
                if !o.generation_matches(id, generation) {
                    skipped.insert(id);
                    continue;
                }
                let Some(e) = o.get(id) else {
                    skipped.insert(id);
                    continue;
                };
                let Some(&node) = v.staged.get(&id) else {
                    skipped.insert(id);
                    continue;
                };
                match v.core_id(e.parent) {
                    Ok(parent_id) => Ok(FlushCandidate {
                        id,
                        generation,
                        parent_id,
                        name: e.name.clone(),
                        dir: e.dir,
                        size: e.len,
                        node,
                        cached_file: v
                            .uploaded
                            .get(&id)
                            .and_then(|(g, f)| (*g == generation).then(|| f.clone())),
                        vault: v.vault.clone(),
                        overlay: v.overlay.clone(),
                    }),
                    Err(e) => Err(e),
                }
            };
            match snapshot {
                Ok(c) => {
                    v.publishing.insert(c.id);
                    c
                }
                Err(e) => {
                    skipped.insert(id);
                    last_err = Some(e.into());
                    continue;
                }
            }
        };

        let result: Result<()> = (|| {
            let file = if next.dir {
                None
            } else if let Some(cached) = next.cached_file {
                Some(cached)
            } else {
                let uploaded =
                    upload_overlay(&next.overlay, sink.as_ref(), next.id, next.size, stop)?;
                if let Ok(mut v) = vfs.lock() {
                    if v.staged.contains_key(&next.id) {
                        v.uploaded
                            .insert(next.id, (next.generation, uploaded.clone()));
                    }
                }
                Some(uploaded)
            };
            next.vault.publish_staged_node(
                next.node,
                next.parent_id,
                &next.name,
                file,
                stop.clone(),
            )?;
            Ok(())
        })();
        let mut v = vfs.lock().map_err(|_| Error::Other)?;
        v.publishing.remove(&next.id);
        match result {
            Ok(()) => {
                v.complete_staged(next.id, next.generation, next.node)?;
                flushed += 1;
            }
            Err(e) => {
                if stop.is_interrupted() {
                    return Err(anyhow::anyhow!("interrupted"));
                }
                skipped.insert(next.id);
                last_err = Some(e.into());
            }
        }
    }
    if let Some(err) = last_err {
        return Err(err);
    }
    Ok(flushed)
}

fn upload_overlay(
    overlay: &Shared,
    sink: &dyn Remote,
    id: u64,
    size: u64,
    stop: &TransportInterrupt,
) -> Result<FileInfo> {
    let key = FileKey::generate().map_err(|_| Error::Other)?;
    let mut file = FileInfo {
        format_version: 1,
        key_slots: Vec::new(),
        chunk_key_slots: Vec::new(),
        size,
        chunk_size: CHUNK,
        file_key: key.as_bytes().to_vec(),
        chunk_ids: vec![],
        content_hash: vec![],
        thumb: None,
        media: None,
     chunk_lengths: Vec::new() };
    let mut hasher = Zeroizing::new(blake3::Hasher::new());
    for i in 0..writer_chunk_count(size, CHUNK).map_err(|_| Error::Inval)? {
        if stop.is_interrupted() {
            return Err(ssync_core::SsyncError::Cancelled.into());
        }
        let plain = Zeroizing::new({
            let mut buf = vec![0u8; chunk_len(size, CHUNK, i).map_err(|_| Error::Inval)? as usize];
            let n = overlay
                .lock()
                .map_err(|_| Error::Other)?
                .read(id, i * u64::from(CHUNK), &mut buf)
                .map_err(|_| Error::Other)?;
            buf.truncate(n);
            buf
        });
        let blob = seal_chunk(&key, i, size, CHUNK, &plain).map_err(|_| Error::Other)?;
        let bid = blob_id(&blob);
        sink.put_blob(&bid, &blob)?;
        hasher.update(&plain);
        file.chunk_ids.extend(bid);
    }
    file.content_hash = hasher.finalize().as_bytes().to_vec();
    Ok(file)
}

fn sort_past(mut v: Vec<(u64, String, Attr)>, marker: Option<&str>) -> Vec<(u64, String, Attr)> {
    v.sort_by(|a, b| {
        a.1.to_lowercase()
            .cmp(&b.1.to_lowercase())
            .then_with(|| a.1.cmp(&b.1))
    });
    if let Some(m) = marker {
        let m = m.to_lowercase();
        v.retain(|e| e.1.to_lowercase() > m);
    }
    v
}

fn random_id() -> Result<Id, ssync_format::Error> {
    ssync_format::random_id()
}

/// Flush cadence for the daemon's background loop.
pub const FLUSH_IDLE: Duration = overlay::DIRTY_AFTER;

#[cfg(test)]
mod tests {
    use super::*;
    use ssync_format::random_id;
    use std::sync::atomic::Ordering;

    #[test]
    fn blocked_names() {
        for n in [
            "Thumbs.db",
            "THUMBS.DB",
            "ehthumbs.db",
            "desktop.ini",
            "$RECYCLE.BIN",
            "System Volume Information",
            "note.txt:Zone.Identifier",
            "a:b",
            "",
            ".",
            "..",
            r"a\b",
            "a/b",
            "CON",
            "con.txt",
            "NUL",
            "COM1",
            "LPT9.log",
            "x.",
            "x ",
            "bad\x01name",
        ] {
            assert!(blocked(n), "{n}");
        }
        assert!(blocked(&"a".repeat(256)));
        for n in [
            "notes.txt",
            "desktop.ini.bak",
            "thumbs.dbx",
            "S.docx",
            "console.txt",
        ] {
            assert!(!blocked(n), "{n}");
        }
        assert!(!blocked(&"a".repeat(255)));
    }

    #[test]
    fn sddl_is_current_user_only() {
        let s = sddl_user_only("S-1-5-21-1-2-3-1001");
        assert_eq!(
            s,
            "O:S-1-5-21-1-2-3-1001G:S-1-5-21-1-2-3-1001D:P(A;;FA;;;S-1-5-21-1-2-3-1001)"
        );
        assert!(s.contains("D:P"), "ACL must be protected");
        assert_eq!(s.matches('(').count(), 1, "exactly one ACE");
    }

    #[test]
    fn dll_path_only_from_absolute_installdir() {
        let arch = match std::env::consts::ARCH {
            "x86" => "x86",
            "aarch64" => "a64",
            _ => "x64",
        };
        assert_eq!(
            winfsp_dll(r"C:\Program Files (x86)\WinFsp").as_deref(),
            Some(format!(r"C:\Program Files (x86)\WinFsp\bin\winfsp-{arch}.dll").as_str())
        );
        assert_eq!(winfsp_dll(r"C:\WinFsp\\"), winfsp_dll(r"C:\WinFsp"));
        assert_eq!(winfsp_dll("bin"), None);
        assert_eq!(winfsp_dll(""), None);
        assert_eq!(winfsp_dll(r"\\evil\share\..\x"), None);
        assert_eq!(winfsp_dll(r"\\host\share\WinFsp"), None);
        assert_eq!(winfsp_dll(r"\WinFsp"), None);
        assert_eq!(winfsp_dll("C:WinFsp"), None);
        assert_eq!(winfsp_dll(r"C:\WinFsp\..\evil"), None);
    }

    #[test]
    fn staged_writes_read_back_and_flush_800ms() {
        let tmp = std::env::temp_dir().join(format!("ssync-vfs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let remote = ssync_net::MemoryRemote::new();
        let (header, _, recovery) = ssync_format::VaultHeader::create("pass phrase").unwrap();
        remote.create_vault(&header.to_json().unwrap()).unwrap();
        let vault = Vault::open_with_remote(
            tmp.join("data").to_str().unwrap().into(),
            tmp.join("cache").to_str().unwrap().into(),
            Box::new(remote),
        )
        .unwrap();
        vault
            .configure(
                "http://example.invalid".into(),
                "0123456789abcdef0123456789abcdef".into(),
                "dev".into(),
            )
            .unwrap();
        vault
            .unlock_with_recovery_key(recovery.to_text().to_string())
            .unwrap();
        let mut vfs = Vfs::new(
            vault,
            std::sync::Arc::new(std::sync::Mutex::new(overlay::Overlay::new(
                2,
                overlay::MAX_BYTES,
            ))),
        );
        let id = vfs.create(ROOT, "new.txt", false).unwrap();
        assert!(blocked("Thumbs.db") || vfs.create(ROOT, "Thumbs.db", false).is_err());
        assert_eq!(
            vfs.create(ROOT, "Thumbs.db", false).unwrap_err(),
            Error::AccessDenied
        );
        vfs.write(id, 0, b"hello").unwrap();
        let mut buf = [0u8; 8];
        assert_eq!(vfs.read(id, 1, &mut buf[..3]).unwrap(), 3);
        assert_eq!(&buf[..3], b"ell");
        let n = vfs.read(id, 0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"hello");
        assert_eq!(vfs.getattr(id).unwrap().size, 5);
        assert_eq!(vfs.readdir(ROOT, None).unwrap().len(), 1);
        assert_eq!(vfs.readdir(ROOT, Some("new.txt")).unwrap().len(), 0);
        let listed = vfs.readdir(ROOT, None).unwrap();
        assert_eq!(listed[0].1, "new.txt");
        assert_eq!(listed[0].2.writable, true);
        // Fresh edit: not due before 800 ms idle, due after.
        let later = Instant::now() + overlay::DIRTY_AFTER + Duration::from_millis(50);
        assert!(
            vfs.overlay
                .lock()
                .unwrap()
                .due(Instant::now(), false)
                .is_none()
        );
        let (oid, _) = vfs.overlay.lock().unwrap().due(later, false).unwrap();
        assert_eq!(oid, id);
        vfs.truncate(id, 2).unwrap();
        assert!(
            vfs.overlay
                .lock()
                .unwrap()
                .due(Instant::now(), false)
                .is_none()
        );
        vfs.wipe();
        assert!(
            vfs.overlay
                .lock()
                .unwrap()
                .due(Instant::now(), true)
                .is_none()
        );
        assert_eq!(vfs.getattr(id).unwrap_err(), Error::NotFound);
        let _ = std::fs::remove_dir_all(&tmp);
        let _ = random_id();
    }

    fn test_vault_and_creds(tag: &str) -> (std::path::PathBuf, HookRemote, Vault) {
        let tmp = std::env::temp_dir().join(format!("ssync-vfs-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let remote = ssync_net::MemoryRemote::new();
        let (header, _, recovery) = ssync_format::VaultHeader::create("pass phrase").unwrap();
        remote.create_vault(&header.to_json().unwrap()).unwrap();
        let hook = HookRemote(Arc::new(HookState {
            inner: remote,
            put_blobs: Default::default(),
            fail_appends: Default::default(),
            block_put: Default::default(),
        }));
        let vault = Vault::open_with_remote(
            tmp.join("data").to_str().unwrap().into(),
            tmp.join("cache").to_str().unwrap().into(),
            Box::new(hook.clone()),
        )
        .unwrap();
        vault
            .configure(
                "http://example.invalid".into(),
                "0123456789abcdef0123456789abcdef".into(),
                "dev".into(),
            )
            .unwrap();
        vault
            .unlock_with_recovery_key(recovery.to_text().to_string())
            .unwrap();
        (tmp, hook, vault)
    }

    #[derive(Clone)]
    struct HookRemote(Arc<HookState>);
    impl std::ops::Deref for HookRemote {
        type Target = HookState;
        fn deref(&self) -> &HookState {
            &self.0
        }
    }
    struct HookState {
        inner: ssync_net::MemoryRemote,
        put_blobs: std::sync::atomic::AtomicUsize,
        fail_appends: std::sync::atomic::AtomicUsize,
        block_put: Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
    }

    impl Remote for HookRemote {
        fn put_blob(
            &self,
            id: &ssync_net::BlobId,
            bytes: &[u8],
        ) -> ssync_net::RemoteResult<ssync_net::PutOutcome> {
            self.put_blobs.fetch_add(1, Ordering::SeqCst);
            if let Some((entered, release)) = self.block_put.lock().unwrap().take() {
                let _ = entered.send(());
                let _ = release.recv();
            }
            self.inner.put_blob(id, bytes)
        }
        fn get_blob(&self, id: &ssync_net::BlobId) -> ssync_net::RemoteResult<Vec<u8>> {
            self.inner.get_blob(id)
        }
        fn has_blob(&self, id: &ssync_net::BlobId) -> ssync_net::RemoteResult<bool> {
            self.inner.has_blob(id)
        }
        fn missing_blobs(
            &self,
            ids: &[ssync_net::BlobId],
        ) -> ssync_net::RemoteResult<Vec<ssync_net::BlobId>> {
            self.inner.missing_blobs(ids)
        }
        fn get_vault(&self) -> ssync_net::RemoteResult<Option<ssync_net::VaultHeader>> {
            self.inner.get_vault()
        }
        fn create_vault(&self, bytes: &[u8]) -> ssync_net::RemoteResult<()> {
            self.inner.create_vault(bytes)
        }
        fn replace_vault(&self, bytes: &[u8], if_match_etag: &str) -> ssync_net::RemoteResult<()> {
            self.inner.replace_vault(bytes, if_match_etag)
        }
        fn append_log(
            &self,
            record_id: &Id,
            body: &[u8],
            expected_head_seq: Option<u64>,
        ) -> ssync_net::RemoteResult<u64> {
            if self
                .fail_appends
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err(ssync_net::RemoteError::Network(
                    "injected append failure".into(),
                ));
            }
            self.inner.append_log(record_id, body, expected_head_seq)
        }
        fn read_log(
            &self,
            after: u64,
            limit: u32,
            max_bytes: u64,
        ) -> ssync_net::RemoteResult<ssync_net::LogPage> {
            self.inner.read_log(after, limit, max_bytes)
        }
        fn log_head(&self) -> ssync_net::RemoteResult<u64> {
            self.inner.log_head()
        }
        fn wait_log(&self, after: u64, timeout_s: u32) -> ssync_net::RemoteResult<u64> {
            self.inner.wait_log(after, timeout_s)
        }
        fn stats(&self) -> ssync_net::RemoteResult<ssync_net::ServerStats> {
            self.inner.stats()
        }
    }

    #[test]
    fn open_handle_waits_for_close_and_dir_child_publishes_once() {
        let (tmp, hook, vault) = test_vault_and_creds("handles-dir");
        let vfs = Arc::new(Mutex::new(Vfs::new(
            vault,
            Arc::new(Mutex::new(overlay::Overlay::new(2, overlay::MAX_BYTES))),
        )));

        let (dir_id, file_id) = {
            let mut v = vfs.lock().unwrap();
            let d = v.create(ROOT, "folder", true).unwrap();
            let f = v.create(d, "child.txt", false).unwrap();
            v.open_handle(f).unwrap();
            v.write(f, 0, b"part1").unwrap();
            // Case-insensitive lookup works on staged entries.
            assert_eq!(v.find(d, "CHILD.TXT").unwrap(), Some(f));
            (d, f)
        };

        // Even past 800ms, the open file is NOT due for auto-flush.
        let later = Instant::now() + overlay::DIRTY_AFTER + Duration::from_millis(50);
        {
            let v = vfs.lock().unwrap();
            let o = v.overlay.lock().unwrap();
            // Folder itself has no open handles so it is due first.
            assert_eq!(o.due(later, false).map(|(id, _)| id), Some(dir_id));
        }

        // Flush directory (force=false, but force=true on dir only? Let's test via open handle:
        // flush_shared with force=true publishes dir, then let's verify open file waits when force=false).
        // First close nothing and test with a fresh open file directly under ROOT:
        let open_root = {
            let mut v = vfs.lock().unwrap();
            let f = v.create(ROOT, "streaming.txt", false).unwrap();
            v.open_handle(f).unwrap();
            v.write(f, 0, b"hello ").unwrap();
            f
        };
        // Even past 800ms, open_root is not eligible for non-forced flush.
        {
            let v = vfs.lock().unwrap();
            let o = v.overlay.lock().unwrap();
            let mut skip = HashSet::new();
            skip.insert(dir_id);
            assert_eq!(o.due_excluding(later, false, &skip), None);
        }
        // Writer resumes after pause and closes handle.
        {
            let mut v = vfs.lock().unwrap();
            v.write(open_root, 6, b"world").unwrap();
            v.close_handle(open_root);
            v.close_handle(file_id);
        }

        // Force flush publishes folder, child.txt, and streaming.txt cleanly!
        let n = flush_shared(&vfs, || Ok(Box::new(hook.clone())), true, &Arc::default()).unwrap();
        assert_eq!(n, 3);
        // Exactly 2 files -> 2 blob PUTs (folder has 0 blobs, child.txt has 1, streaming.txt has 1).
        assert_eq!(hook.put_blobs.load(Ordering::SeqCst), 2);
        let header =
            ssync_format::VaultHeader::from_json(&hook.get_vault().unwrap().unwrap().bytes)
                .unwrap();
        let master = header.open_with_password("pass phrase").unwrap();
        let log = hook.read_log(0, 10, 1 << 20).unwrap();
        let mut device = None;
        for (i, entry) in log.entries.iter().enumerate() {
            let r = ssync_format::open_record(
                &master.log_key(),
                header.vault_id(),
                &entry.record_id,
                &entry.payload,
            )
            .unwrap();
            assert_eq!(r.device_counter, i as u64 + 1);
            assert_eq!(
                &r.device_id,
                device.get_or_insert_with(|| r.device_id.clone())
            );
        }
        assert_eq!(log.head_seq, 3);

        // Flushed directory `dir_id` is now mapped in `nodes`, so `find` and `read` work seamlessly.
        let mut v = vfs.lock().unwrap();
        let found_child = v.find(dir_id, "CHILD.TXT").unwrap().unwrap();
        let mut buf = [0u8; 16];
        let r = v.read(found_child, 0, &mut buf).unwrap();
        assert_eq!(&buf[..r], b"part1");
        let found_stream = v.find(ROOT, "streaming.txt").unwrap().unwrap();
        let r = v.read(found_stream, 0, &mut buf).unwrap();
        assert_eq!(&buf[..r], b"hello world");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn flush_failure_no_hol_block_and_reuses_uploaded_blobs() {
        let (tmp, hook, vault) = test_vault_and_creds("retry-reuse");
        let vfs = Arc::new(Mutex::new(Vfs::new(
            vault,
            Arc::new(Mutex::new(overlay::Overlay::new(2, overlay::MAX_BYTES))),
        )));
        hook.fail_appends.store(3, Ordering::SeqCst);
        {
            let mut v = vfs.lock().unwrap();
            let a = v.create(ROOT, "a.txt", false).unwrap();
            v.write(a, 0, b"alpha").unwrap();
            let b = v.create(ROOT, "b.txt", false).unwrap();
            v.write(b, 0, b"beta").unwrap();
        }
        // First pass: a.txt fails on append_log, but b.txt still flushes (no HOL blocking).
        assert!(flush_shared(&vfs, || Ok(Box::new(hook.clone())), true, &Arc::default()).is_err());
        assert_eq!(hook.put_blobs.load(Ordering::SeqCst), 2);
        {
            let v = vfs.lock().unwrap();
            // Only a.txt remains staged.
            assert_eq!(v.overlay.lock().unwrap().entries().count(), 1);
        }
        // Second pass: a.txt retries using cached FileInfo — ZERO extra put_blob calls!
        assert_eq!(
            flush_shared(&vfs, || Ok(Box::new(hook.clone())), true, &Arc::default()).unwrap(),
            1
        );
        assert_eq!(hook.put_blobs.load(Ordering::SeqCst), 2);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn flush_does_not_hold_vfs_lock_across_network_and_honors_stop() {
        let (tmp, hook, vault) = test_vault_and_creds("lockfree");
        let vfs = Arc::new(Mutex::new(Vfs::new(
            vault,
            Arc::new(Mutex::new(overlay::Overlay::new(2, overlay::MAX_BYTES))),
        )));
        {
            let mut v = vfs.lock().unwrap();
            let a = v.create(ROOT, "slow.txt", false).unwrap();
            v.write(a, 0, b"payload").unwrap();
        }
        let (enter_tx, enter_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        *hook.block_put.lock().unwrap() = Some((enter_tx, rel_rx));
        let stop = Arc::new(TransportInterrupt::new());
        let vfs2 = vfs.clone();
        let stop2 = stop.clone();
        let t =
            std::thread::spawn(move || flush_shared(&vfs2, || Ok(Box::new(hook)), true, &stop2));

        // Wait until put_blob is mid-flight.
        enter_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // VFS lock MUST be immediately acquirable while network I/O is blocked!
        {
            let mut v = vfs
                .try_lock()
                .expect("VFS lock must not be held during upload");
            assert_eq!(v.readdir(ROOT, None).unwrap().len(), 1);
        }
        // Signal stop and unblock put_blob -> flush aborts without committing.
        stop.interrupt();
        rel_tx.send(()).unwrap();
        assert!(t.join().unwrap().is_err());
        assert_eq!(
            vfs.lock()
                .unwrap()
                .overlay
                .lock()
                .unwrap()
                .entries()
                .count(),
            1
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn rename_checks_replace_core_collisions_and_descendant_cycles() {
        let (tmp, hook, vault) = test_vault_and_creds("rename");
        let vfs = Arc::new(Mutex::new(Vfs::new(
            vault,
            Arc::new(Mutex::new(overlay::Overlay::new(2, overlay::MAX_BYTES))),
        )));
        // Publish a committed core file `committed.txt`.
        {
            let mut v = vfs.lock().unwrap();
            let c = v.create(ROOT, "committed.txt", false).unwrap();
            v.write(c, 0, b"core").unwrap();
        }
        flush_shared(&vfs, || Ok(Box::new(hook.clone())), true, &Arc::default()).unwrap();

        let mut v = vfs.lock().unwrap();
        let a = v.create(ROOT, "a.txt", false).unwrap();
        let b = v.create(ROOT, "b.txt", false).unwrap();
        // replace=false onto existing staged target returns NameCollision.
        assert_eq!(v.rename(a, ROOT, "b.txt", false), Err(Error::NameCollision));
        // replace=false onto existing core target returns NameCollision.
        assert_eq!(
            v.rename(a, ROOT, "committed.txt", false),
            Err(Error::NameCollision)
        );
        // replace=true onto existing core target returns ReadOnly.
        assert_eq!(
            v.rename(a, ROOT, "committed.txt", true),
            Err(Error::ReadOnly)
        );
        // replace=true onto existing staged file succeeds.
        assert_eq!(v.rename(a, ROOT, "b.txt", true), Ok(()));
        assert!(v.getattr(b).is_err());

        // Moving a directory into itself or its own descendant is rejected.
        let d1 = v.create(ROOT, "d1", true).unwrap();
        let d2 = v.create(d1, "d2", true).unwrap();
        assert_eq!(v.rename(d1, d1, "self", false), Err(Error::Inval));
        assert_eq!(v.rename(d1, d2, "cycle", false), Err(Error::Inval));

        // Reserved `.ssync-trash` container at ROOT is blocked for create, rename, find, and readdir.
        for trash_name in [".ssync-trash", ".SSYNC-TRASH"] {
            assert_eq!(
                v.create(ROOT, trash_name, true),
                Err(Error::AccessDenied),
                "{trash_name}"
            );
            assert_eq!(
                v.create(ROOT, trash_name, false),
                Err(Error::AccessDenied),
                "{trash_name}"
            );
            assert_eq!(
                v.rename(a, ROOT, trash_name, false),
                Err(Error::AccessDenied),
                "{trash_name}"
            );
            assert_eq!(v.find(ROOT, trash_name), Ok(None), "{trash_name}");
        }
        drop(v);

        // Explorer "New folder" flushed after 800ms can still be renamed to its user-chosen name,
        // while committed files remain immutable (`ReadOnly`).
        let nf = {
            let mut v = vfs.lock().unwrap();
            v.create(ROOT, "New folder", true).unwrap()
        };
        flush_shared(&vfs, || Ok(Box::new(hook.clone())), true, &Arc::default()).unwrap();
        {
            let mut v = vfs.lock().unwrap();
            assert_eq!(v.rename(nf, ROOT, "Projects", false), Ok(()));
            assert_eq!(v.find(ROOT, "New folder"), Ok(None));
            assert_eq!(v.find(ROOT, "Projects"), Ok(Some(nf)));
            assert_eq!(
                v.rename(nf, ROOT, "committed.txt", false),
                Err(Error::NameCollision)
            );
            let committed_file = v.find(ROOT, "committed.txt").unwrap().unwrap();
            assert_eq!(
                v.rename(committed_file, ROOT, "moved.txt", false),
                Err(Error::ReadOnly)
            );
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
