use crate::staging::{MARKER, Overlay, metadata};
use async_trait::async_trait;
use nfsserve::{
    nfs::*,
    vfs::{DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities},
};
use nfsstat3::*;
use ssync_core::{NodeKind, SortKey, Vault};
use ssync_format::{Id, normalize_name, random_id};
use std::collections::{HashMap, VecDeque};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::AbortHandle;
use zeroize::Zeroizing;

type R<T> = Result<T, nfsstat3>;
pub type Shared = Arc<Mutex<Overlay>>;
const PREFETCH_BLOCK_BYTES: u64 = 4 << 20;
const MAX_CACHE_BYTES: u64 = 32 << 20;
const LOOKAHEAD: u64 = 2;
const WORKERS: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Revision {
    id: Id,
    seq: u64,
    size: u64,
}
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Block {
    file: Revision,
    index: u64,
}

type Completion = watch::Receiver<Option<R<()>>>;
struct Flight {
    done: watch::Sender<Option<R<()>>>,
    task: AbortHandle,
}
impl Flight {
    fn cancel(&self, error: nfsstat3) {
        self.task.abort();
        self.done.send_replace(Some(Err(error)));
    }
}
#[derive(Default)]
struct CacheState {
    closed: bool,
    // Sole ownership: waiters receive status, never a reference to cached plaintext.
    blocks: VecDeque<(Block, Zeroizing<Vec<u8>>)>,
    flights: HashMap<Block, Flight>,
}
impl CacheState {
    fn check(&self) -> R<()> {
        if self.closed {
            Err(NFS3ERR_STALE)
        } else {
            Ok(())
        }
    }
    fn invalidate(&mut self, obsolete: impl Fn(Block) -> bool) {
        self.blocks.retain(|(b, _)| !obsolete(*b));
        self.flights.retain(|b, f| {
            if obsolete(*b) {
                f.cancel(NFS3ERR_JUKEBOX);
                false
            } else {
                true
            }
        });
    }
}
#[cfg(test)]
type ReadHook = Arc<dyn Fn(u64) + Send + Sync>;

pub struct ReadCache {
    vault: Vault,
    state: Mutex<CacheState>,
    workers: Arc<Semaphore>,
    stopped: Notify,
    #[cfg(test)]
    reads: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    after_read: Mutex<Option<ReadHook>>,
}
impl ReadCache {
    fn new(vault: Vault) -> Self {
        Self {
            vault,
            state: Mutex::default(),
            workers: Arc::new(Semaphore::new(WORKERS)),
            stopped: Notify::new(),
            #[cfg(test)]
            reads: Default::default(),
            #[cfg(test)]
            after_read: Default::default(),
        }
    }
    pub fn purge_cache(&self) {
        let mut s = self.state.lock().unwrap();
        s.closed = true; // terminal; a new mount always gets a fresh controller
        self.stopped.notify_waiters();
        self.workers.close();
        for (_, f) in s.flights.drain() {
            f.cancel(NFS3ERR_STALE);
        }
        s.blocks.clear();
    }
    fn error(&self, e: ssync_core::SsyncError) -> nfsstat3 {
        if e == ssync_core::SsyncError::Locked {
            self.purge_cache();
        }
        err(e)
    }
    fn revision(&self, id: Id) -> R<Revision> {
        self.state.lock().unwrap().check()?;
        let source = self.vault.node_source(&hex::encode(id)).map_err(|e| {
            if e == ssync_core::SsyncError::NotFound {
                self.state.lock().unwrap().invalidate(|b| b.file.id == id);
            }
            self.error(e)
        })?;
        let mut s = self.state.lock().unwrap();
        s.check()?;
        // Out-of-order metadata queries must never evict a newer generation.
        s.invalidate(|b| b.file.id == id && b.file.seq < source.seq);
        Ok(Revision {
            id,
            seq: source.seq,
            size: source.file.as_ref().ok_or(NFS3ERR_ISDIR)?.size,
        })
    }
    fn fetch(&self, b: Block, ticket: &watch::Sender<Option<R<()>>>) -> R<Zeroizing<Vec<u8>>> {
        let current = || {
            let s = self.state.lock().unwrap();
            s.check()?;
            if s.flights
                .get(&b)
                .is_some_and(|f| f.done.same_channel(ticket))
            {
                Ok(())
            } else {
                Err(NFS3ERR_JUKEBOX)
            }
        };
        current()?;
        let f = self
            .vault
            .open_file(hex::encode(b.file.id))
            .map_err(|e| self.error(e))?;
        if f.size().map_err(|e| self.error(e))? != b.file.size {
            return Err(NFS3ERR_JUKEBOX);
        }
        current()?;
        let at = b.index * PREFETCH_BLOCK_BYTES;
        #[cfg(test)]
        self.reads.fetch_add(1, Ordering::Relaxed);
        let bytes = Zeroizing::new(
            f.read(at, PREFETCH_BLOCK_BYTES as u32)
                .map_err(|e| self.error(e))?,
        );
        drop(f);
        #[cfg(test)]
        {
            let hook = self.after_read.lock().unwrap().clone();
            if let Some(hook) = hook {
                hook(b.index);
            }
        }
        current()?;
        // open_file pins a snapshot, not necessarily the revision the caller saw.
        if self.revision(b.file.id)? != b.file {
            return Err(NFS3ERR_JUKEBOX);
        }
        if bytes.len() as u64 != PREFETCH_BLOCK_BYTES.min(b.file.size - at) {
            return Err(NFS3ERR_IO);
        }
        Ok(bytes)
    }
    // Called with state locked, so the flight exists before its worker can enter Core.
    fn start(
        self: &Arc<Self>,
        s: &mut CacheState,
        b: Block,
        permit: OwnedSemaphorePermit,
        speculative: bool,
    ) -> Completion {
        let (done, rx) = watch::channel(None);
        let cache = self.clone();
        let ticket = done.clone();
        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let result = cache.fetch(b, &ticket);
            let mut s = cache.state.lock().unwrap();
            if !s
                .flights
                .get(&b)
                .is_some_and(|f| f.done.same_channel(&ticket))
            {
                return;
            }
            s.flights.remove(&b);
            let status = result.map(|bytes| {
                if s.blocks.len() >= (MAX_CACHE_BYTES / PREFETCH_BLOCK_BYTES) as usize {
                    s.blocks.pop_front();
                }
                s.blocks.push_back((b, bytes));
            });
            // A demand that joined a failed speculative fetch can retry as foreground work.
            ticket.send_replace(Some(if speculative { Ok(()) } else { status }));
        });
        s.flights.insert(
            b,
            Flight {
                done,
                task: task.abort_handle(),
            },
        );
        rx
    }
    fn lookahead(self: &Arc<Self>, s: &mut CacheState, b: Block) {
        let first = b.index + 1;
        let end = (first + LOOKAHEAD).min(b.file.size.div_ceil(PREFETCH_BLOCK_BYTES));
        for index in first..end {
            let next = Block { index, ..b };
            if s.blocks.iter().any(|(k, _)| *k == next) || s.flights.contains_key(&next) {
                continue;
            }
            // Never queue speculative work behind the semaphore; reserve a foreground slot.
            if self.workers.available_permits() <= 1 {
                break;
            }
            let Ok(permit) = self.workers.clone().try_acquire_owned() else {
                break;
            };
            self.start(s, next, permit, true);
        }
    }
    async fn append(
        self: &Arc<Self>,
        b: Block,
        offset: usize,
        len: usize,
        out: &mut Vec<u8>,
    ) -> R<()> {
        let mut reserved = None;
        loop {
            let wait = {
                let mut s = self.state.lock().unwrap();
                s.check()?;
                if let Some((_, bytes)) = s.blocks.iter().find(|(k, _)| *k == b) {
                    out.extend_from_slice(&bytes[offset..offset + len]);
                    self.lookahead(&mut s, b);
                    return Ok(());
                }
                let wait = if let Some(f) = s.flights.get(&b) {
                    Some(f.done.subscribe())
                } else {
                    reserved
                        .take()
                        .or_else(|| self.workers.clone().try_acquire_owned().ok())
                        .map(|permit| self.start(&mut s, b, permit, false))
                };
                if wait.is_some() {
                    self.lookahead(&mut s, b);
                }
                wait
            };
            if let Some(mut rx) = wait {
                drop(reserved.take());
                rx.changed().await.map_err(|_| NFS3ERR_IO)?;
                (*rx.borrow()).ok_or(NFS3ERR_IO)??;
            } else {
                reserved = Some(
                    self.workers
                        .clone()
                        .acquire_owned()
                        .await
                        .map_err(|_| NFS3ERR_STALE)?,
                );
            }
        }
    }
}
#[cfg(test)]
impl ReadCache {
    pub fn cached_bytes(&self) -> usize {
        self.state
            .lock()
            .unwrap()
            .blocks
            .iter()
            .map(|(_, b)| b.len())
            .sum()
    }
    pub fn cached_blocks(&self) -> usize {
        self.state.lock().unwrap().blocks.len()
    }
    pub fn reads(&self) -> usize {
        self.reads.load(Ordering::Relaxed)
    }
    pub fn waiters(&self, index: u64) -> usize {
        self.state
            .lock()
            .unwrap()
            .flights
            .iter()
            .filter(|(b, _)| b.index == index)
            .map(|(_, f)| f.done.receiver_count())
            .sum()
    }
    pub fn on_read(&self, hook: ReadHook) {
        *self.after_read.lock().unwrap() = Some(hook);
    }
}

pub struct Vfs {
    vault: Vault,
    pub cache: Arc<ReadCache>,
    overlay: Shared,
    token: Zeroizing<Id>,
    mount_suffix: String,
    pub mounting: Arc<AtomicBool>,
}
fn name(n: &filename3) -> R<String> {
    normalize_name(std::str::from_utf8(n.as_ref()).map_err(|_| NFS3ERR_INVAL)?)
        .map_err(|_| NFS3ERR_INVAL)
}
fn parse(s: &str) -> R<Id> {
    hex::decode(s)
        .ok()
        .and_then(|v| v.try_into().ok())
        .ok_or(NFS3ERR_IO)
}
fn err(e: ssync_core::SsyncError) -> nfsstat3 {
    match e {
        ssync_core::SsyncError::NotFound => NFS3ERR_NOENT,
        ssync_core::SsyncError::Locked => NFS3ERR_STALE,
        ssync_core::SsyncError::NoSpace => NFS3ERR_NOSPC,
        ssync_core::SsyncError::Cancelled => NFS3ERR_JUKEBOX,
        ssync_core::SsyncError::InvalidArgument(_) => NFS3ERR_NOTDIR,
        _ => NFS3ERR_IO,
    }
}
fn attr(id: u64, dir: bool, size: u64, writable: bool, ms: i64) -> fattr3 {
    let t = nfstime3 {
        seconds: (ms.max(0) / 1000) as u32,
        nseconds: (ms.max(0) % 1000) as u32 * 1_000_000,
    };
    fattr3 {
        ftype: if dir { ftype3::NF3DIR } else { ftype3::NF3REG },
        mode: if dir {
            0o700
        } else if writable {
            0o600
        } else {
            0o400
        },
        nlink: if dir { 2 } else { 1 },
        uid: rustix::process::geteuid().as_raw(),
        gid: rustix::process::getegid().as_raw(),
        size,
        used: size,
        fsid: 1,
        fileid: id,
        mtime: t,
        atime: t,
        ctime: t,
        ..Default::default()
    }
}
impl Drop for Vfs {
    fn drop(&mut self) {
        self.purge_cache();
    }
}
impl Vfs {
    pub fn purge_cache(&self) {
        self.cache.purge_cache();
    }
    pub fn new(vault: Vault, overlay: Shared, mount_suffix: String) -> anyhow::Result<Self> {
        Ok(Self {
            cache: Arc::new(ReadCache::new(vault.clone())),
            vault,
            overlay,
            token: Zeroizing::new(random_id()?),
            mount_suffix,
            mounting: Arc::new(AtomicBool::new(true)),
        })
    }
    fn attributes(&self, o: &Overlay, id: u64) -> R<fattr3> {
        let dir_ms = o.events.catalog_change_ms();
        if id == 1 {
            return Ok(attr(1, true, 0, false, dir_ms));
        }
        if id == 2 {
            return Ok(attr(2, false, 0, false, 0));
        }
        if let Some(s) = o.items.get(&id) {
            return Ok(attr(
                id,
                s.dir,
                s.data.len as u64,
                true,
                if s.dir { dir_ms } else { 0 },
            ));
        }
        let n = self
            .vault
            .get_node(hex::encode(o.nodes.get(&id).ok_or(NFS3ERR_STALE)?))
            .map_err(|e| self.cache.error(e))?;
        let is_dir = n.kind == NodeKind::Dir;
        let ms = if is_dir {
            n.mtime_ms.max(dir_ms)
        } else {
            n.mtime_ms
        };
        Ok(attr(id, is_dir, n.size, false, ms))
    }
    fn parent(&self, o: &Overlay, id: u64) -> R<()> {
        if self.attributes(o, id)?.ftype as u32 != ftype3::NF3DIR as u32 {
            return Err(NFS3ERR_NOTDIR);
        }
        Ok(())
    }
    fn find(&self, o: &mut Overlay, parent: u64, n: &str) -> R<Option<u64>> {
        self.parent(o, parent)?;
        if parent == 1 && n == MARKER {
            return Ok(Some(2));
        }
        if parent == 1 && n == ssync_core::TRASH_DIR_NAME {
            return Ok(None);
        }
        if let Some((&id, _)) = o
            .items
            .iter()
            .find(|(_, s)| s.parent == parent && s.name == n)
        {
            return Ok(Some(id));
        }
        if o.items.contains_key(&parent) || metadata(n) {
            return Ok(None);
        }
        let nodes = self
            .vault
            .lookup_children(&hex::encode(o.nodes[&parent]), n)
            .map_err(|e| self.cache.error(e))?;
        nodes
            .first()
            .map(|n| Ok(o.intern(parse(&n.id)?)))
            .transpose()
    }
    fn create_item(
        &self,
        parent: u64,
        n: &filename3,
        dir: bool,
        a: Option<&sattr3>,
    ) -> R<(u64, fattr3)> {
        let n = name(n)?;
        if parent == 1 && n == ssync_core::TRASH_DIR_NAME {
            return Err(NFS3ERR_ACCES);
        }
        let mut o = self.overlay.lock().unwrap();
        if let Some(id) = self.find(&mut o, parent, &n)? {
            return Err(if o.items.contains_key(&id) {
                NFS3ERR_EXIST
            } else {
                NFS3ERR_ROFS
            });
        }
        writable(
            &o,
            metadata(&n) || o.items.get(&parent).is_some_and(|s| s.scratch),
        )?;
        let id = o.insert(parent, n, dir).map_err(|_| NFS3ERR_NOSPC)?;
        if let Some(sattr3 {
            size: set_size3::size(len),
            ..
        }) = a
            && let Err(e) = o.edit(id, *len as usize, None)
        {
            o.remove(id);
            return Err(stage_error(e));
        }
        Ok((id, self.attributes(&o, id)?))
    }
}
fn stage_error(e: anyhow::Error) -> nfsstat3 {
    if e.downcast_ref::<crate::error::Code>()
        .is_some_and(|e| e.0 == "no_space")
    {
        NFS3ERR_NOSPC
    } else {
        NFS3ERR_IO
    }
}
fn mutable(o: &Overlay, id: u64) -> R<()> {
    match o.items.get(&id) {
        None => Err(NFS3ERR_ROFS),
        Some(s) if s.pending.is_some() || Arc::strong_count(&s.data) > 1 => Err(NFS3ERR_JUKEBOX),
        Some(_) => Ok(()),
    }
}
/// A read-only token can never publish a change, so Finder learns the volume is read-only
/// at once instead of staging bytes in RAM that no flush could send. Finder metadata never
/// leaves this Mac and stays writable so browsing keeps working.
fn writable(o: &Overlay, scratch: bool) -> R<()> {
    if !scratch && o.events.read_only() {
        Err(NFS3ERR_ROFS)
    } else {
        Ok(())
    }
}
#[async_trait]
impl NFSFileSystem for Vfs {
    fn capabilities(&self) -> VFSCapabilities {
        VFSCapabilities::ReadWrite
    }
    fn root_dir(&self) -> u64 {
        1
    }
    fn id_to_fh(&self, id: u64) -> nfs_fh3 {
        let mut data = self.token.to_vec();
        data.extend(id.to_be_bytes());
        nfs_fh3 { data }
    }
    fn fh_to_id(&self, fh: &nfs_fh3) -> R<u64> {
        if fh.data.len() != 24 || fh.data[..16] != *self.token {
            return Err(NFS3ERR_BADHANDLE);
        }
        Ok(u64::from_be_bytes(fh.data[16..].try_into().unwrap()))
    }
    async fn path_to_id(&self, path: &[u8]) -> R<u64> {
        if self.mounting.load(Ordering::Acquire)
            && path.strip_prefix(b"/") == Some(self.mount_suffix.as_bytes())
        {
            Ok(1)
        } else {
            Err(NFS3ERR_ACCES)
        }
    }
    async fn fsinfo(&self, id: u64) -> R<fsinfo3> {
        Ok(fsinfo3 {
            obj_attributes: post_op_attr::attributes(self.getattr(id).await?),
            rtmax: 1 << 20,
            rtpref: 1 << 20,
            rtmult: 4096,
            wtmax: 1 << 20,
            wtpref: 1 << 20,
            wtmult: 4096,
            dtpref: 65536,
            maxfilesize: u64::MAX,
            time_delta: nfstime3 {
                seconds: 0,
                nseconds: 1_000_000,
            },
            properties: FSF_HOMOGENEOUS,
        })
    }
    async fn getattr(&self, id: u64) -> R<fattr3> {
        self.attributes(&self.overlay.lock().unwrap(), id)
    }
    async fn lookup(&self, d: u64, n: &filename3) -> R<u64> {
        self.find(&mut self.overlay.lock().unwrap(), d, &name(n)?)?
            .ok_or(NFS3ERR_NOENT)
    }
    async fn readdir(&self, d: u64, after: u64, max: usize) -> R<ReadDirResult> {
        let mut o = self.overlay.lock().unwrap();
        self.parent(&o, d)?;
        let dir_ms = o.events.catalog_change_ms();
        let mut entries = Vec::new();
        let mut entry = |id, n: String, a| {
            if id > after {
                entries.push(DirEntry {
                    fileid: id,
                    name: n.into_bytes().into(),
                    attr: a,
                })
            }
        };
        if d == 1 {
            entry(2, MARKER.into(), attr(2, false, 0, false, 0))
        }
        for (&id, s) in &o.items {
            if s.parent == d {
                entry(
                    id,
                    s.name.clone(),
                    attr(
                        id,
                        s.dir,
                        s.data.len as u64,
                        true,
                        if s.dir { dir_ms } else { 0 },
                    ),
                )
            }
        }
        if !o.items.contains_key(&d) {
            let parent = hex::encode(o.nodes[&d]);
            let mut offset = 0;
            loop {
                let page = self
                    .vault
                    .list_children(parent.clone(), SortKey::Name, false, offset, 256)
                    .map_err(|e| self.cache.error(e))?;
                let len = page.len();
                for n in page {
                    if metadata(&n.display_name)
                        || (d == 1
                            && (n.display_name == MARKER
                                || n.display_name == ssync_core::TRASH_DIR_NAME))
                    {
                        continue;
                    }
                    let id = o.intern(parse(&n.id)?);
                    if !o.items.contains_key(&id) {
                        let is_dir = n.kind == NodeKind::Dir;
                        let ms = if is_dir {
                            n.mtime_ms.max(dir_ms)
                        } else {
                            n.mtime_ms
                        };
                        entry(id, n.display_name, attr(id, is_dir, n.size, false, ms))
                    }
                }
                if len < 256 {
                    break;
                }
                offset += 256;
            }
        }
        entries.sort_by_key(|e| e.fileid);
        let end = entries.len() <= max;
        entries.truncate(max);
        Ok(ReadDirResult { entries, end })
    }
    async fn read(&self, id: u64, at: u64, count: u32) -> R<(Vec<u8>, bool)> {
        if id == 2 {
            return Ok((vec![], true));
        }
        let node = {
            let o = self.overlay.lock().unwrap();
            if let Some(s) = o.items.get(&id) {
                if s.dir {
                    return Err(NFS3ERR_ISDIR);
                }
                let mut b = s
                    .data
                    .read(at as usize, count as usize)
                    .map_err(stage_error)?;
                return Ok((
                    std::mem::take(&mut *b),
                    at.saturating_add(count as u64) >= s.data.len as u64,
                ));
            }
            *o.nodes.get(&id).ok_or(NFS3ERR_STALE)?
        };
        if id == 1 {
            return Err(NFS3ERR_ISDIR);
        }
        // A metadata query may itself be queued behind a blocking GET.
        let stopped = self.cache.stopped.notified();
        self.cache.state.lock().unwrap().check()?;
        let cache = self.cache.clone();
        let rev = tokio::select! {
            biased;
            _ = stopped => return Err(NFS3ERR_STALE),
            r = tokio::task::spawn_blocking(move || cache.revision(node)) => r.map_err(|_| NFS3ERR_IO)??,
        };
        let len = rev.size.saturating_sub(at).min(u64::from(count)) as usize;
        let mut out = Zeroizing::new(Vec::with_capacity(len));
        while out.len() < len {
            let pos = at + out.len() as u64;
            let offset = (pos % PREFETCH_BLOCK_BYTES) as usize;
            let take = (len - out.len()).min(PREFETCH_BLOCK_BYTES as usize - offset);
            self.cache
                .append(
                    Block {
                        file: rev,
                        index: pos / PREFETCH_BLOCK_BYTES,
                    },
                    offset,
                    take,
                    &mut out,
                )
                .await?;
        }
        let eof = at.saturating_add(out.len() as u64) >= rev.size;
        Ok((std::mem::take(&mut *out), eof))
    }
    async fn write(&self, id: u64, at: u64, b: &[u8]) -> R<fattr3> {
        let mut o = self.overlay.lock().unwrap();
        mutable(&o, id)?;
        writable(&o, o.items[&id].scratch)?;
        if o.items[&id].dir {
            return Err(NFS3ERR_ISDIR);
        }
        o.edit(id, at as usize, Some(b)).map_err(stage_error)?;
        self.attributes(&o, id)
    }
    async fn setattr(&self, id: u64, a: sattr3) -> R<fattr3> {
        let mut o = self.overlay.lock().unwrap();
        mutable(&o, id)?;
        if let set_size3::size(n) = a.size {
            writable(&o, o.items[&id].scratch)?;
            if o.items[&id].dir {
                return Err(NFS3ERR_ISDIR);
            }
            o.edit(id, n as usize, None).map_err(stage_error)?
        }
        self.attributes(&o, id)
    }
    async fn create(&self, d: u64, n: &filename3, a: sattr3) -> R<(u64, fattr3)> {
        self.create_item(d, n, false, Some(&a))
    }
    async fn create_exclusive(&self, d: u64, n: &filename3) -> R<u64> {
        Ok(self.create_item(d, n, false, None)?.0)
    }
    async fn mkdir(&self, d: u64, n: &filename3) -> R<(u64, fattr3)> {
        self.create_item(d, n, true, None)
    }
    async fn remove(&self, d: u64, n: &filename3) -> R<()> {
        let mut o = self.overlay.lock().unwrap();
        let id = self.find(&mut o, d, &name(n)?)?.ok_or(NFS3ERR_NOENT)?;
        mutable(&o, id)?;
        writable(&o, o.items[&id].scratch)?;
        if o.items.values().any(|s| s.parent == id) {
            return Err(NFS3ERR_NOTEMPTY);
        }
        o.remove(id);
        Ok(())
    }
    async fn rename(&self, d: u64, n: &filename3, to: u64, new: &filename3) -> R<()> {
        let old = name(n)?;
        let new = name(new)?;
        if (d == 1 && (old == ssync_core::TRASH_DIR_NAME || old == MARKER))
            || (to == 1 && (new == ssync_core::TRASH_DIR_NAME || new == MARKER))
        {
            return Err(NFS3ERR_ACCES);
        }
        let committed_dir = {
            let mut o = self.overlay.lock().unwrap();
            let id = self.find(&mut o, d, &old)?.ok_or(NFS3ERR_NOENT)?;
            if o.items.contains_key(&id) {
                mutable(&o, id)?;
                writable(&o, o.items[&id].scratch)?;
                let target = self.find(&mut o, to, &new)?;
                if target == Some(id) {
                    return Ok(());
                }
                let mut parent = to;
                while let Some(s) = o.items.get(&parent) {
                    if parent == id {
                        return Err(NFS3ERR_INVAL);
                    }
                    parent = s.parent
                }
                let scratch = metadata(&new) || o.items.get(&to).is_some_and(|s| s.scratch);
                // Scratch provenance is sticky: renaming a sidecar cannot turn it
                // into a real upload, even if its new basename looks ordinary.
                if scratch && !o.items[&id].scratch {
                    return Err(NFS3ERR_XDEV);
                }
                if let Some(t) = target {
                    mutable(&o, t)?;
                    // Overwriting the target removes it, which is a change to that item.
                    writable(&o, o.items[&t].scratch)?;
                    if o.items[&id].scratch != o.items[&t].scratch {
                        return Err(NFS3ERR_XDEV);
                    }
                    if o.items[&id].dir != o.items[&t].dir {
                        return Err(NFS3ERR_INVAL);
                    }
                    if o.items.values().any(|s| s.parent == t) {
                        return Err(NFS3ERR_NOTEMPTY);
                    }
                    o.remove(t);
                }
                let s = o.items.get_mut(&id).unwrap();
                s.parent = to;
                s.name = new;
                s.dirty = std::time::Instant::now();
                o.events.bump_catalog_change();
                return Ok(());
            }
            // Committed node: allow non-destructive directory rename / move (e.g. Finder "New Folder" / "untitled folder"
            // renamed after the 800 ms background auto-flush), while keeping committed files immutable.
            if id <= 2 {
                return Err(NFS3ERR_ACCES);
            }
            writable(&o, false)?;
            if metadata(&new) {
                return Err(NFS3ERR_ACCES);
            }
            if o.items.contains_key(&to) {
                // Target parent directory is still staged; ask NFS client to retry after flush.
                return Err(NFS3ERR_JUKEBOX);
            }
            let target = self.find(&mut o, to, &new)?;
            if target == Some(id) && old == new {
                return Ok(());
            }
            if target.is_some() && target != Some(id) {
                return Err(NFS3ERR_EXIST);
            }
            let node_id = *o.nodes.get(&id).ok_or(NFS3ERR_STALE)?;
            let dest_parent_id = *o.nodes.get(&to).ok_or(NFS3ERR_STALE)?;
            let events = o.events.clone();
            let epoch = events.credential_epoch();
            (node_id, dest_parent_id, d == to, new, events, epoch)
        };
        let (node_id, dest_parent_id, same_parent, new_name, events, epoch) = committed_dir;
        let vault = self.vault.clone();
        let cache = self.cache.clone();
        tokio::task::spawn_blocking(move || -> R<()> {
            let hex_id = hex::encode(node_id);
            let current = vault
                .get_node(hex_id.clone())
                .map_err(|e| cache.error(e))?;
            if current.kind != NodeKind::Dir {
                return Err(NFS3ERR_ROFS);
            }
            let map_mut_err = |e: ssync_core::SsyncError| -> nfsstat3 {
                match &e {
                    ssync_core::SsyncError::Conflict(msg) => {
                        if msg.contains("cycle") {
                            NFS3ERR_INVAL
                        } else {
                            NFS3ERR_EXIST
                        }
                    }
                    ssync_core::SsyncError::Protocol(msg)
                        if msg.eq_ignore_ascii_case("forbidden") =>
                    {
                        if events.set_read_only(epoch) {
                            crate::events::event(
                                "error",
                                crate::error::safe(&anyhow::Error::new(e)),
                            );
                        }
                        NFS3ERR_ROFS
                    }
                    _ => cache.error(e),
                }
            };
            if !same_parent {
                vault
                    .move_nodes(vec![hex_id.clone()], hex::encode(dest_parent_id))
                    .map_err(map_mut_err)?;
            }
            if current.name != new_name {
                vault
                    .rename_node(hex_id.clone(), new_name)
                    .map_err(map_mut_err)?;
            }
            let head = vault.node_source(&hex_id).map(|s| s.seq).unwrap_or(0);
            events.bump_catalog_change();
            events.synced_for_epoch(
                epoch,
                &ssync_core::SyncResult {
                    head_seq: head,
                    applied_records: 1,
                    rejected_records: 0,
                    changed: true,
                },
            );
            Ok(())
        })
        .await
        .map_err(|_| NFS3ERR_IO)??;
        Ok(())
    }
    async fn symlink(&self, _: u64, _: &filename3, _: &nfspath3, _: &sattr3) -> R<(u64, fattr3)> {
        Err(NFS3ERR_NOTSUPP)
    }
    async fn readlink(&self, _: u64) -> R<nfspath3> {
        Err(NFS3ERR_NOTSUPP)
    }
}
