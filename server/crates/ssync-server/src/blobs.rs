use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io,
    os::unix::fs::MetadataExt,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use anyhow::{Context, ensure};
use axum::body::{Body, Bytes};
use futures_util::StreamExt;
use tempfile::TempPath;

use crate::{
    directory::{Directory, create_child_status, sync_dir},
    error::{Error, Result},
    parse_id,
};

pub(crate) mod batch;

pub(crate) const MAX: u64 = 16_781_312;
pub(crate) type Id = [u8; 32];

type Shards = [ShardIndex; 256];

pub(crate) struct Index {
    shards: Shards,
    packs: Arc<crate::packfile::PackStore>,
}

#[derive(Default)]
pub(crate) struct ShardIndex {
    lengths: HashMap<Id, u64>,
    bytes: u64,
    pending: HashSet<Id>,
}

impl ShardIndex {
    fn length(&self, id: &Id) -> Option<u64> {
        self.lengths.get(id).copied()
    }
    fn insert(&mut self, id: Id, len: u64) {
        self.bytes = self.bytes - self.lengths.insert(id, len).unwrap_or(0) + len;
    }
    fn remove(&mut self, id: &Id) {
        if let Some(len) = self.lengths.remove(id) {
            self.bytes -= len;
        }
    }
}

// Verification happens before queueing, so reject a replaced or modified
// staging inode rather than trusting a receipt for a different version.
#[derive(PartialEq)]
struct Version(u64, u64, u64, i64, i64);

impl From<fs::Metadata> for Version {
    fn from(m: fs::Metadata) -> Self {
        Self(m.dev(), m.ino(), m.len(), m.ctime(), m.ctime_nsec())
    }
}

struct UploadTemp {
    file: File,
    tmp: TempPath,
    reservation: Arc<crate::space::Reservation>,
    _dir: Arc<Directory>,
}

impl UploadTemp {
    async fn write(self: &Arc<Self>, bytes: Bytes) -> Result<()> {
        use std::io::Write as _;
        // A cancelled body cannot release the space or LOCK during an in-flight write.
        let stage = self.clone();
        crate::storage_job(move || (&stage.file).write_all(&bytes))
            .await
            .map_err(|_| Error::Internal)??;
        Ok(())
    }

    async fn finish(
        self: Arc<Self>,
        id: Id,
        length: u64,
    ) -> Result<(TempPath, Version, Arc<crate::space::Reservation>)> {
        #[cfg(test)]
        if length >= crate::packfile::MICRO_BLOB {
            batch::stage_sync_point()?;
        }
        crate::storage_job(move || {
            // Pack publication fences micro payloads; loose staging is renamed.
            if length >= crate::packfile::MICRO_BLOB {
                #[cfg(feature = "s1-overlap-diag")]
                let _g = crate::overlap_diag::SyncGuard::start("stage_sync", 0, id[0], id[1]);
                self.file.sync_all()?;
            }
            #[cfg(feature = "s1-overlap-diag")]
            let _gv = (length >= crate::packfile::MICRO_BLOB)
                .then(|| crate::overlap_diag::PhaseGuard::start("stage_verify", 0, id[0], id[1]));
            let version = stage_verify(&self.tmp, id, length)?;
            #[cfg(feature = "s1-overlap-diag")]
            drop(_gv);
            let stage = Arc::try_unwrap(self).map_err(|_| Error::Internal)?;
            let UploadTemp {
                file,
                tmp,
                reservation,
                ..
            } = stage;
            drop(file);
            Ok((tmp, version, reservation))
        })
        .await
        .map_err(|_| Error::Internal)?
    }
}

/// Micro-blob frames (both batch and standalone PUTs) remain private in memory
/// (bounded by a global budget with automatic disk fallback) until wire hashes
/// pass, and are verified via installed pack read-back before any ack. Loose
/// blobs and overflowed standalone micro PUTs retain on-disk staging
/// receipts; a batch's overflowed micro frames share one unlinked spill file
/// and are re-hashed by the pack append instead.
pub(crate) struct MemorySlice {
    pub(crate) slab: Arc<batch::Slab>,
    pub(crate) range: std::ops::Range<usize>,
}

/// One overflowed micro frame inside its batch's unlinked spill file.
pub(crate) struct SpillSlice {
    pub(crate) file: Arc<File>,
    pub(crate) offset: u64,
    pub(crate) length: u64,
}

impl io::Read for SpillSlice {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        use std::os::unix::fs::FileExt as _;
        let want = (buf.len() as u64).min(self.length) as usize;
        let n = self.file.read_at(&mut buf[..want], self.offset)?;
        self.offset += n as u64;
        self.length -= n as u64;
        Ok(n)
    }
}

enum UploadSource {
    Disk(TempPath, Version),
    Memory(MemorySlice),
    Spill(SpillSlice),
}

impl UploadSource {
    fn reader(&self) -> Result<Box<dyn io::Read + '_>> {
        match self {
            Self::Disk(tmp, version) => {
                if *version != Version::from(fs::symlink_metadata(tmp)?) {
                    return Err(
                        io::Error::new(io::ErrorKind::InvalidData, "blob staging changed").into(),
                    );
                }
                Ok(Box::new(File::open(tmp)?))
            }
            Self::Memory(slice) => Ok(Box::new(io::Cursor::new(
                &slice.slab.bytes[slice.range.clone()],
            ))),
            Self::Spill(slice) => Ok(Box::new(SpillSlice {
                file: slice.file.clone(),
                offset: slice.offset,
                length: slice.length,
            })),
        }
    }
}

struct Upload {
    source: UploadSource,
    id: Id,
    length: u64,
    lease: crate::auth::Identity,
    reply: tokio::sync::oneshot::Sender<Result<bool>>,
    repair: bool,
    reservation: Option<Arc<crate::space::Reservation>>,
    #[cfg(feature = "s1-overlap-diag")]
    put_id: u64,
    #[cfg(feature = "s1-overlap-diag")]
    enqueued_ns: u64,
}

/// One upload past its append/rename, not yet durable or visible.
struct Ready<'a> {
    id: Id,
    length: u64,
    outcome: Installation,
    reply: tokio::sync::oneshot::Sender<Result<bool>>,
    _entered: crate::auth::Entered,
    _bracket: crate::gc::WriterGuard<'a>,
    reservation: Option<Arc<crate::space::Reservation>>,
}

/// Everything one leaf published in a turn, sharing one loose leaf fence.
struct Group<'a> {
    /// The 16-bit leaf the items share, hence the shard to re-lock.
    leaf_id: u16,
    leaf: Option<PathBuf>,
    ready: Vec<Ready<'a>>,
}

struct Fence {
    loose: Vec<Option<io::Result<()>>>,
    pack: io::Result<()>,
}

type PackFenceReply = std::sync::mpsc::Sender<io::Result<()>>;
type LooseRootTurn = Arc<OnceLock<io::Result<()>>>;
const LOOSE_ROOT_COHORT: usize = 16;

#[derive(PartialEq)]
struct LooseRootReceipt {
    root: Version,
    shard: (u64, u64),
}

/// The same proof for an `aa/` fence and the `bb` entries it made durable.
/// `entries` is the shard directory's state under the shard's publication
/// lock, the only mutator of `aa/`, taken before the fence: a directory
/// that still matches it holds exactly the entries one successful sync
/// covered.
#[derive(PartialEq)]
struct LooseShardReceipt {
    shard: (u64, u64),
    entries: Version,
}

struct LooseFences {
    open: Option<(LooseRootTurn, usize)>,
    roots: [Option<LooseRootReceipt>; 256],
    shards: [Option<LooseShardReceipt>; 256],
}

impl LooseFences {
    fn admit(&mut self) -> LooseRootTurn {
        let (turn, count) = self.open.get_or_insert_with(|| (Arc::default(), 0));
        *count += 1;
        let turn = Arc::clone(turn);
        if *count == LOOSE_ROOT_COHORT {
            self.open = None;
        }
        turn
    }

    fn close(&mut self, turn: &LooseRootTurn) {
        if self
            .open
            .as_ref()
            .is_some_and(|(open, _)| Arc::ptr_eq(open, turn))
        {
            self.open = None;
        }
    }
}

const PACK_COLLECT: std::time::Duration = std::time::Duration::from_millis(1);

/// Counts micro-PUT publication workers, including preparation and fence wait.
struct PackWorker<'a>(&'a AtomicUsize);

impl Drop for PackWorker<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

enum Installation {
    Created,
    Existing,
    /// A durable pack record from an earlier interrupted publication must be
    /// indexed on retry, but this request did not create it.
    PackedExisting,
    Repaired,
}

#[derive(Default)]
struct ShardQueue {
    draining: bool,
    pending: Vec<Upload>,
}

struct Shard {
    index: RwLock<ShardIndex>,
    queue: Mutex<ShardQueue>,
}

pub(crate) struct Blobs {
    dir: Arc<Directory>,
    db: crate::db::Db,
    shards: Box<[Shard]>,
    /// In-flight writer bracket shared with the GC engine: held across every
    /// publish/damage mutation turn, entered before the turn's epoch bump and
    /// released after its last observable effect, so a GC capture/freeze can
    /// never decide over a store with a pending namespace mutation (gate M04).
    writers: Arc<crate::gc::Writers>,
    confirmed: Box<[AtomicBool]>,
    packs: Arc<crate::packfile::PackStore>,
    // Only prepared pack-only shard turns join. One caller per shard can
    // wait here; the elected shard worker does the fence itself.
    pack_turn: Mutex<Option<Vec<PackFenceReply>>>,
    // Serializes the directory + pack fence, including batch callers, without
    // blocking admission to the next standalone cohort.
    pack_fence: Mutex<()>,
    pack_workers: AtomicUsize,
    batch_memory: batch::BatchMemory,
    loose_fences: Mutex<LooseFences>,
    /// The pack lifecycle's policy step, owned by this store's lifetime.
    maintenance: Maintenance,
}

impl Blobs {
    pub fn scan(dir: &Directory) -> anyhow::Result<Index> {
        let (packs, packed) =
            crate::packfile::PackStore::open_locked(&dir.root, dir.clone_locked_root()?)?;
        let root = dir.root.join("blobs");
        let mut shards = Vec::new();
        for entry in fs::read_dir(&root)? {
            let entry = entry?;
            if let Some(a) = shard(&entry)? {
                shards.push((a, entry.path()));
            }
        }
        let workers = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(8)
            .min(shards.len());
        let mut index = scan_parallel(&shards, workers, scan_shard)?;
        for (id, location) in &packed {
            index[id[0] as usize].insert(*id, location.length);
        }
        Ok(Index {
            shards: index,
            packs,
        })
    }

    pub fn new(
        dir: Arc<Directory>,
        db: crate::db::Db,
        index: Index,
        writers: Arc<crate::gc::Writers>,
    ) -> anyhow::Result<Arc<Self>> {
        let maintenance = Maintenance::start(index.packs.clone(), dir.clone())?;
        Ok(Arc::new(Self {
            dir,
            db,
            shards: index
                .shards
                .into_iter()
                .map(|index| Shard {
                    index: RwLock::new(index),
                    queue: Mutex::default(),
                })
                .collect(),
            writers,
            confirmed: (0..=u16::MAX).map(|_| AtomicBool::new(false)).collect(),
            packs: index.packs,
            pack_turn: Mutex::default(),
            pack_fence: Mutex::default(),
            pack_workers: AtomicUsize::new(0),
            batch_memory: batch::BatchMemory::default(),
            loose_fences: Mutex::new(LooseFences {
                open: None,
                roots: std::array::from_fn(|_| None),
                shards: std::array::from_fn(|_| None),
            }),
            maintenance,
        }))
    }

    pub(crate) fn packs(&self) -> Arc<crate::packfile::PackStore> {
        self.packs.clone()
    }

    pub fn directory(&self) -> Arc<Directory> {
        self.dir.clone()
    }

    pub fn path(&self, id: &Id) -> PathBuf {
        let name = hex::encode(id);
        self.dir
            .root
            .join("blobs")
            .join(&name[..2])
            .join(&name[2..4])
            .join(name)
    }
    // A process may have died between rename and directory fsync. Fence a
    // recovered leaf once, on first use rather than during the startup scan.
    fn confirm(&self, shard: u16) -> Result<()> {
        let done = &self.confirmed[usize::from(shard)];
        if !done.load(Ordering::Acquire) {
            let [a, b] = shard.to_be_bytes();
            sync_dir(
                &self
                    .dir
                    .root
                    .join("blobs")
                    .join(format!("{a:02x}"))
                    .join(format!("{b:02x}")),
            )?;
            done.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn pin(&self, id: &Id, index: &ShardIndex) -> Result<Option<(u64, crate::packfile::BlobFile)>> {
        let Some(len) = index.length(id) else {
            return Ok(None);
        };
        if let Some(location) = self.packs.location(id)? {
            if location.length != len {
                return Ok(None);
            }
            let file = match self.packs.open_blob(location) {
                Ok(file) => file,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::UnexpectedEof
                    ) =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(e.into()),
            };
            return Ok(Some((len, file)));
        }
        // Fence before opening the blob: each reader uses at most one storage
        // descriptor, including concurrent first reads on a recovered leaf.
        match self.confirm(u16::from_be_bytes([id[0], id[1]])) {
            Err(Error::Io(io::ErrorKind::NotFound)) => return Ok(None),
            other => other?,
        }
        let file = match File::open(self.path(id)) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let m = file.metadata()?;
        Ok((m.is_file() && m.len() == len)
            .then(|| (len, crate::packfile::PackStore::open_loose(file))))
    }
    pub async fn open_read(self: &Arc<Self>, id: Id) -> Result<(u64, crate::packfile::BlobFile)> {
        let blobs = self.clone();
        crate::storage_job(move || blobs.checked_pin(id)?.ok_or(Error::NotFound))
            .await
            .map_err(|_| Error::Internal)?
    }

    pub(crate) fn checked_pin(&self, id: Id) -> Result<Option<(u64, crate::packfile::BlobFile)>> {
        {
            let index = self.shards[id[0] as usize]
                .index
                .read()
                .map_err(|_| Error::Internal)?;
            if index.length(&id).is_none() && !index.pending.contains(&id) {
                return Ok(None);
            }
            if let Some(pinned) = self.pin(&id, &index)? {
                return Ok(Some(pinned));
            }
        }
        // Serialize the second observation and its durable consequence with
        // installation. Return the new inode if a repair won this race.
        let mut finding = Finding(None);
        let mut index = self.shards[id[0] as usize]
            .index
            .write()
            .map_err(|_| Error::Internal)?;
        let pinned = self.pin(&id, &index)?;
        if pinned.is_none() && (index.length(&id).is_some() || index.pending.contains(&id)) {
            self.mark(&mut index, id, &mut finding)?;
        }
        Ok(pinned)
    }

    fn mark(&self, index: &mut ShardIndex, id: Id, finding: &mut Finding) -> Result<()> {
        // Real in-flight writer bracket: held across the whole damage turn,
        // entered BEFORE the epoch bump so a GC decision that sees the bumped
        // epoch also sees this bracket (or the settled turn), and released
        // only after the pending bookkeeping is closed (gate M04).
        let _bracket = self.writers.enter();
        writer_point("damage_entered");
        // Coherence order: the epoch moves BEFORE the first observable effect
        // of the damage mark (index removal and the on-disk mark). Any
        // observer that can see the marked store therefore also sees the
        // bumped epoch; invalidating a plan before the commit is safe (a
        // refusal is conservative), the reverse order is not.
        self.db.bump_epoch();
        index.remove(&id);
        if index.pending.insert(id) {
            finding.0 = Some(id);
        }
        // A packed record is marked in the durable pack damage ledger (never
        // truncated or deleted) before its location stops being served; the
        // next valid record for the id is a repair appended after it.
        if self
            .packs
            .mark_damaged_with_budget(&id, &self.dir)
            .map_err(|e| Error::BlobMark(e.kind()))?
        {
            index.pending.remove(&id);
            return Ok(());
        }
        let path = self.path(&id);
        let leaf = path.parent().expect("blob shard");
        let fence = || match sync_dir(leaf) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        };
        let mark = || -> io::Result<()> {
            match fs::rename(&path, path.with_extension("bad")) {
                Ok(()) => fence(),
                Err(e) if e.kind() == io::ErrorKind::NotFound => fence(),
                Err(_) => {
                    let file = File::options().write(true).open(&path)?;
                    file.set_len(0)?;
                    file.sync_all()
                }
            }
        };
        mark().map_err(|e| Error::BlobMark(e.kind()))?;
        index.pending.remove(&id);
        Ok(())
    }

    /// Up to `limit` committed (loose or packed) entries after `after`, in ID
    /// order, and whether more follow.
    pub(crate) fn list(&self, after: Option<Id>, limit: usize) -> Result<(Vec<(Id, u64)>, bool)> {
        let mut out = Vec::new();
        for shard in &self.shards[after.map_or(0, |id| usize::from(id[0]))..] {
            let from = out.len();
            let index = shard.index.read().map_err(|_| Error::Internal)?;
            out.extend(
                index
                    .lengths
                    .iter()
                    .filter(|(id, _)| after.is_none_or(|a| **id > a))
                    .map(|(id, len)| (*id, *len)),
            );
            drop(index);
            out[from..].sort_unstable();
            if out.len() > limit {
                out.truncate(limit);
                return Ok((out, true));
            }
        }
        Ok((out, false))
    }

    pub fn stats(&self) -> Result<(usize, u64)> {
        let mut count = 0usize;
        let mut bytes = 0u64;
        for (idx, shard) in self.shards.iter().enumerate() {
            stats_point(idx);
            let guard = shard.index.read().map_err(|_| Error::Internal)?;
            count += guard.lengths.len();
            bytes += guard.bytes;
        }
        Ok((count, bytes))
    }

    /// The bytes these uploads would add; stored blobs add nothing.
    pub fn absent_bytes(&self, uploads: &[(Id, u64)]) -> Result<u64> {
        let mut bytes = 0;
        for (id, len) in uploads {
            let index = self.shards[usize::from(id[0])]
                .index
                .read()
                .map_err(|_| Error::Internal)?;
            if !index.lengths.contains_key(id) {
                bytes += len;
            }
        }
        Ok(bytes)
    }

    /// Physically reclaim every unreferenced blob recorded in a sealed GC
    /// candidate manifest (`40`-byte records `id[32] || len_be[8]`). Unlinks
    /// loose blobs, syncs touched leaf directories, and rewrites/unlinks pack
    /// segments holding swept micro-blobs. Returns `(reclaimed_ids, reclaimed_bytes)`.
    pub fn reclaim_gc_manifest(&self, manifest_path: &std::path::Path) -> Result<(u64, u64)> {
        use std::io::Read as _;
        let _bracket = self.writers.enter();
        self.db.bump_epoch();
        let mut file = File::open(manifest_path)?;
        let len = file.metadata()?.len();
        if !len.is_multiple_of(40) {
            return Err(Error::Internal);
        }
        let records = len / 40;
        let mut buf = [0u8; 40];
        let mut reclaimed_ids = 0u64;
        let mut reclaimed_bytes = 0u64;
        let mut touched_leaves = std::collections::BTreeSet::new();
        let mut packed_candidates = std::collections::BTreeSet::new();

        for _ in 0..records {
            file.read_exact(&mut buf)?;
            let id: Id = buf[..32].try_into().expect("32-byte id");
            let shard = &self.shards[usize::from(id[0])];
            let mut index = shard.index.write().map_err(|_| Error::Internal)?;
            let path = self.path(&id);
            match fs::remove_file(&path) {
                Ok(()) => {
                    if let Some(removed_len) = index.lengths.remove(&id) {
                        index.bytes = index.bytes.saturating_sub(removed_len);
                        reclaimed_ids += 1;
                        reclaimed_bytes += removed_len;
                    }
                    let _ = fs::remove_file(path.with_extension("bad"));
                    if let Some(leaf) = path.parent() {
                        touched_leaves.insert(leaf.to_path_buf());
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    if index.lengths.contains_key(&id) {
                        packed_candidates.insert(id);
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }

        for leaf in touched_leaves {
            match sync_dir(&leaf) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }

        if !packed_candidates.is_empty() {
            let (removed_packed, _) = self
                .packs
                .sweep_reclaim_candidates(&self.dir, &packed_candidates)?;
            for (id, removed_len) in removed_packed {
                let shard = &self.shards[usize::from(id[0])];
                let mut index = shard.index.write().map_err(|_| Error::Internal)?;
                if let Some(idx_len) = index.lengths.remove(&id) {
                    index.bytes = index.bytes.saturating_sub(idx_len);
                    reclaimed_ids += 1;
                    reclaimed_bytes += idx_len;
                } else {
                    reclaimed_ids += 1;
                    reclaimed_bytes += removed_len;
                }
            }
        }

        Ok((reclaimed_ids, reclaimed_bytes))
    }
    pub fn missing(&self, ids: Vec<Id>) -> Result<Vec<String>> {
        let mut missing = Vec::new();
        let mut observations = HashMap::new();
        for id in ids {
            // Report duplicates in order, but inspect each inode only once
            // per batch (a batch may repeat one ID ten thousand times).
            let absent = match observations.entry(id) {
                std::collections::hash_map::Entry::Occupied(e) => *e.get(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    *e.insert(self.checked_pin(id)?.is_none())
                }
            };
            if absent {
                missing.push(hex::encode(id));
            }
        }
        Ok(missing)
    }

    async fn reserve_upload(
        &self,
        budget: crate::space::UploadBudget,
    ) -> Result<Arc<crate::space::Reservation>> {
        self.dir.ensure_write_ready().await?;
        let dir = self.dir.clone();
        let packs = self.packs.clone();
        let reservation = crate::storage_job(move || packs.reserve_upload(&dir, budget))
            .await
            .map_err(|_| Error::Internal)??;
        Ok(Arc::new(reservation))
    }

    async fn upload_temp(
        &self,
        reservation: Arc<crate::space::Reservation>,
    ) -> Result<Arc<UploadTemp>> {
        let dir = self.dir.clone();
        Ok(crate::storage_job(move || -> io::Result<_> {
            // Keep a name for the eventual rename, but require successful unlink
            // on this inode before writing any payload (e.g. append-only tmp).
            let (file, original) = dir.temp_file()?.into_parts();
            let path = original.with_extension("upload");
            fs::hard_link(&original, &path)?;
            let tmp = TempPath::try_from_path(path)?;
            original.close()?;
            Ok(Arc::new(UploadTemp {
                file,
                tmp,
                reservation,
                _dir: dir,
            }))
        })
        .await
        .map_err(|_| Error::Internal)??)
    }

    pub async fn put(
        self: Arc<Self>,
        lease: &crate::auth::Identity,
        id: Id,
        declared: u64,
        body: Body,
    ) -> Result<bool> {
        let packed = declared < crate::packfile::MICRO_BLOB;
        #[cfg(feature = "s1-overlap-diag")]
        let put_id = if !packed {
            crate::overlap_diag::next_put_id()
        } else {
            0
        };
        #[cfg(feature = "s1-overlap-diag")]
        let _put_guard =
            (!packed).then(|| crate::overlap_diag::PutGuard::start(put_id, id[0], id[1]));
        #[cfg(feature = "s1-overlap-diag")]
        let _reserve_g = (!packed)
            .then(|| crate::overlap_diag::PhaseGuard::start("reserve", put_id, id[0], id[1]));
        let reservation = self
            .reserve_upload(crate::space::UploadBudget {
                body: declared,
                stages: 1,
                loose: u64::from(!packed),
                records: u64::from(packed),
                pack_payload: if packed { declared } else { 0 },
            })
            .await?;
        #[cfg(feature = "s1-overlap-diag")]
        drop(_reserve_g);
        let mem_lease = if packed {
            self.batch_memory.try_reserve(declared)
        } else {
            None
        };
        let (source, length, reservation) = if let Some(mem_lease) = mem_lease {
            let mut bytes = Vec::new();
            let mut hash = blake3::Hasher::new();
            let mut length = 0u64;
            let mut stream = body.into_data_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|_| Error::Bad("Incomplete upload"))?;
                length = length
                    .checked_add(chunk.len() as u64)
                    .ok_or(Error::Bad("Content-Length mismatch"))?;
                if length > declared {
                    return Err(Error::Bad("Content-Length mismatch"));
                }
                hash.update(&chunk);
                bytes.extend_from_slice(&chunk);
            }
            if length != declared {
                return Err(Error::Bad("Content-Length mismatch"));
            }
            if hash.finalize().as_bytes() != &id {
                return Err(Error::HashMismatch);
            }
            bytes.shrink_to_fit();
            let slab = Arc::new(batch::Slab {
                bytes,
                leases: vec![mem_lease],
            });
            (
                UploadSource::Memory(MemorySlice {
                    slab,
                    range: 0..(length as usize),
                }),
                length,
                reservation,
            )
        } else {
            #[cfg(feature = "s1-overlap-diag")]
            let _ut_g = (!packed).then(|| {
                crate::overlap_diag::PhaseGuard::start("upload_temp", put_id, id[0], id[1])
            });
            let stage = self.upload_temp(reservation).await?;
            #[cfg(feature = "s1-overlap-diag")]
            drop(_ut_g);
            #[cfg(feature = "s1-overlap-diag")]
            let _sw_g = (!packed).then(|| {
                crate::overlap_diag::PhaseGuard::start("stage_write", put_id, id[0], id[1])
            });
            let mut hash = blake3::Hasher::new();
            let mut length = 0u64;
            let mut stream = body.into_data_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|_| Error::Bad("Incomplete upload"))?;
                length += chunk.len() as u64;
                if length > declared {
                    return Err(Error::Bad("Content-Length mismatch"));
                }
                hash.update(&chunk);
                stage.write(chunk).await?;
            }
            #[cfg(feature = "s1-overlap-diag")]
            drop(_sw_g);
            if length != declared {
                return Err(Error::Bad("Content-Length mismatch"));
            }
            if hash.finalize().as_bytes() != &id {
                return Err(Error::HashMismatch);
            }
            let (tmp, version, reservation) = stage.finish(id, length).await?;
            (UploadSource::Disk(tmp, version), length, reservation)
        };
        // Publication owns the reservation and LOCK even if the request goes away.
        let lease = lease.clone();
        #[cfg(feature = "s1-overlap-diag")]
        let (rx, spawn_drain) =
            self.enqueue_install_source_diag(source, id, length, lease, Some(reservation), put_id)?;
        #[cfg(not(feature = "s1-overlap-diag"))]
        let (rx, spawn_drain) =
            self.enqueue_install_source(source, id, length, lease, Some(reservation))?;
        if spawn_drain {
            let blobs = Arc::clone(&self);
            tokio::task::spawn_blocking(move || blobs.drain_shard(id[0] as usize));
        }
        rx.await.map_err(|_| Error::Internal)?
    }

    #[cfg(test)]
    fn enqueue_install(
        &self,
        tmp: TempPath,
        version: Version,
        id: Id,
        length: u64,
        lease: crate::auth::Identity,
        reservation: Option<Arc<crate::space::Reservation>>,
    ) -> Result<(tokio::sync::oneshot::Receiver<Result<bool>>, bool)> {
        self.enqueue_install_source(
            UploadSource::Disk(tmp, version),
            id,
            length,
            lease,
            reservation,
        )
    }

    #[cfg(feature = "s1-overlap-diag")]
    fn enqueue_install_source_diag(
        &self,
        source: UploadSource,
        id: Id,
        length: u64,
        lease: crate::auth::Identity,
        reservation: Option<Arc<crate::space::Reservation>>,
        put_id: u64,
    ) -> Result<(tokio::sync::oneshot::Receiver<Result<bool>>, bool)> {
        let shard = &self.shards[id[0] as usize];
        let (reply, rx) = tokio::sync::oneshot::channel();
        let spawn_drain = {
            let mut queue = shard.queue.lock().map_err(|_| Error::Internal)?;
            queue.pending.push(Upload {
                source,
                id,
                length,
                lease,
                reply,
                repair: true,
                reservation,
                put_id,
                enqueued_ns: crate::overlap_diag::now_ns(),
            });
            let first = !queue.draining;
            if first {
                queue.draining = true;
            }
            first
        };
        writer_point("queued");
        Ok((rx, spawn_drain))
    }
    #[cfg_attr(feature = "s1-overlap-diag", allow(dead_code))]
    fn enqueue_install_source(
        &self,
        source: UploadSource,
        id: Id,
        length: u64,
        lease: crate::auth::Identity,
        reservation: Option<Arc<crate::space::Reservation>>,
    ) -> Result<(tokio::sync::oneshot::Receiver<Result<bool>>, bool)> {
        let shard = &self.shards[id[0] as usize];
        let (reply, rx) = tokio::sync::oneshot::channel();
        let spawn_drain = {
            let mut queue = shard.queue.lock().map_err(|_| Error::Internal)?;
            queue.pending.push(Upload {
                source,
                id,
                length,
                lease,
                reply,
                repair: true,
                reservation,
                #[cfg(feature = "s1-overlap-diag")]
                put_id: 0,
                #[cfg(feature = "s1-overlap-diag")]
                enqueued_ns: 0,
            });
            let first = !queue.draining;
            if first {
                queue.draining = true;
            }
            first
        };
        writer_point("queued");
        Ok((rx, spawn_drain))
    }

    fn drain_shard(&self, shard_idx: usize) {
        let shard = &self.shards[shard_idx];
        loop {
            let queued = {
                let Ok(mut queue) = shard.queue.lock() else {
                    return;
                };
                if queue.pending.is_empty() {
                    queue.draining = false;
                    return;
                }
                std::mem::take(&mut queue.pending)
            };
            #[cfg(feature = "s1-overlap-diag")]
            let popped_ns = crate::overlap_diag::now_ns();
            #[cfg(feature = "s1-overlap-diag")]
            for u in &queued {
                if u.put_id != 0 {
                    crate::overlap_diag::record_span(
                        "queue_wait",
                        u.put_id,
                        u.id[0],
                        u.id[1],
                        u.enqueued_ns,
                        popped_ns,
                        queued.len(),
                        false,
                    );
                }
            }
            #[cfg(feature = "s1-overlap-diag")]
            let lock_t0 = crate::overlap_diag::now_ns();
            let Ok(mut index) = shard.index.write() else {
                for upload in queued {
                    let _ = upload.reply.send(Err(Error::Internal));
                }
                if let Ok(mut queue) = shard.queue.lock() {
                    queue.draining = false;
                }
                return;
            };
            #[cfg(feature = "s1-overlap-diag")]
            {
                let lock_t1 = crate::overlap_diag::now_ns();
                for u in &queued {
                    if u.put_id != 0 {
                        crate::overlap_diag::record_span(
                            "shard_lock_wait",
                            u.put_id,
                            u.id[0],
                            u.id[1],
                            lock_t0,
                            lock_t1,
                            queued.len(),
                            false,
                        );
                    }
                }
            }
            let mut leaves = HashMap::<u8, Vec<Upload>>::new();
            for upload in queued {
                leaves.entry(upload.id[1]).or_default().push(upload);
            }
            let mut fenced = false;
            for uploads in leaves.into_values() {
                // Repeated IDs must observe the settled result of the previous PUT.
                let mut ids = HashSet::new();
                let mut batch = Vec::new();
                for upload in uploads {
                    if !ids.insert(upload.id) {
                        fenced |= self.publish_leaf(&mut index, std::mem::take(&mut batch));
                        ids.clear();
                        ids.insert(upload.id);
                    }
                    batch.push(upload);
                }
                fenced |= self.publish_leaf(&mut index, batch);
            }
            drop(index);
            if fenced {
                self.request_reclaim();
            }
        }
    }

    #[cfg(test)]
    fn install(
        &self,
        tmp: TempPath,
        id: Id,
        length: u64,
        lease: crate::auth::Identity,
    ) -> Result<bool> {
        let version = stage_verify(&tmp, id, length)?;
        let (rx, spawn_drain) = self.enqueue_install(tmp, version, id, length, lease, None)?;
        if spawn_drain {
            self.drain_shard(id[0] as usize);
        }
        rx.blocking_recv().map_err(|_| Error::Internal)?
    }

    /// One publication turn per leaf for the single-PUT queue: prepare,
    /// fence and finish under the shard's publication lock the caller holds.
    fn publish_leaf(&self, index: &mut ShardIndex, uploads: Vec<Upload>) -> bool {
        let _worker = uploads
            .iter()
            .any(|upload| upload.length < crate::packfile::MICRO_BLOB)
            .then(|| {
                self.pack_workers.fetch_add(1, Ordering::Relaxed);
                PackWorker(&self.pack_workers)
            });
        // Validate the pack write namespace before mutating any pack segment
        // on the first micro-blob of this turn; subsequent items in the same
        // turn reuse the validated turn and the covering fence revalidates
        // before syncing or committing.
        let group = self.prepare_group(index, uploads, true);
        if group.ready.is_empty() {
            return false;
        }
        let (loose, pack) = if group.leaf.is_none()
            && group
                .ready
                .iter()
                .all(|item| item.length < crate::packfile::MICRO_BLOB)
        {
            writer_point("covering_sync");
            (None, self.join_pack_turn())
        } else {
            let mut fence = self.fence(std::slice::from_ref(&group));
            (fence.loose.pop().expect("one leaf"), fence.pack)
        };
        for item in group.ready {
            self.finish(index, item, &loose, &pack);
        }
        // Run maintenance only after releasing this shard's publication lock.
        pack.is_ok()
    }

    fn join_pack_turn(&self) -> io::Result<()> {
        let wait = {
            let mut open = self.pack_turn.lock().map_err(|_| io::ErrorKind::Other)?;
            if let Some(followers) = open.as_mut() {
                let (tx, rx) = std::sync::mpsc::channel();
                followers.push(tx);
                Some(rx)
            } else {
                *open = Some(Vec::new());
                None
            }
        };
        if let Some(wait) = wait {
            writer_point("pack_turn_joined");
            return wait.recv().map_err(|_| io::ErrorKind::Other)?;
        }
        writer_point("pack_turn_open");
        let _fence = match self.pack_fence.try_lock() {
            Ok(gate) => {
                // This is only a batching hint, never a durability condition.
                // A lone worker has nothing to collect. Under contention the
                // preceding fence itself supplies the collection window.
                if self.pack_workers.load(Ordering::Relaxed) > 1 {
                    writer_point("pack_turn_collect");
                    std::thread::sleep(PACK_COLLECT);
                }
                gate
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                writer_point("pack_turn_waiting");
                self.pack_fence.lock().map_err(|_| io::ErrorKind::Other)?
            }
            Err(std::sync::TryLockError::Poisoned(_)) => {
                return Err(io::ErrorKind::Other.into());
            }
        };
        // Acquire the fence gate BEFORE closing admission: exactly one next
        // cohort can collect while a fence runs, and leaders cannot overtake.
        // Never hold the admission mutex over I/O. Arrivals after this take
        // need their own poison-checking fence even if ours covers their bytes.
        let followers = self
            .pack_turn
            .lock()
            .map_err(|_| io::ErrorKind::Other)?
            .take()
            .expect("elected pack turn leader");
        writer_point("pack_turn_closed");
        let result = self.fence_pack_locked();
        for tx in followers {
            let _ = tx.send(result.as_ref().copied().map_err(|e| e.kind().into()));
        }
        result
    }

    /// The policy step of the pack lifecycle after a clean fence: a request
    /// to the maintenance thread, never the rewrite itself, so the request
    /// whose upload tripped the threshold does not pay for copying a segment
    /// before its reply. One request at most is pending; a fence that finds
    /// the slot full is covered by it. A store with no damage ledger has
    /// nothing the policy could want, and does not wake the thread at all.
    fn request_reclaim(&self) {
        if self.packs.has_damage() {
            self.maintenance.request();
        }
    }

    /// Block until every policy request the store accepted has had its turn,
    /// so a test reads a settled pack.
    #[cfg(test)]
    pub(crate) fn settle(&self) {
        self.maintenance.settle();
    }

    /// Install a reclaim cutpoint hook on the maintenance thread and wait
    /// until it is in place: the policy step runs there, not on the caller.
    #[cfg(test)]
    fn install_maintenance_hook(&self, hook: crate::packfile::lifecycle::ReclaimHook) {
        // A hook request waits behind the slot's back pressure instead of
        // taking it, so count it as a turn first: the thread must not finish
        // it before `settle` knows to wait for it.
        {
            let (lock, _) = &*self.maintenance.turns;
            lock.lock().unwrap_or_else(|e| e.into_inner()).requested += 1;
        }
        self.maintenance
            .request
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .expect("maintenance thread alive")
            .send(Request::Hook(hook))
            .expect("maintenance thread alive");
        self.settle();
    }

    /// Prepare every upload of one leaf under its shard's exclusive lock:
    /// pack appends and loose renames only. Nothing is indexed here, so no
    /// blob is visible until the caller's fence has passed. Each item keeps
    /// its lease entry and GC writer bracket until it is finished.
    fn prepare_group<'a>(
        &'a self,
        index: &mut ShardIndex,
        uploads: Vec<Upload>,
        validate_pack_namespace: bool,
    ) -> Group<'a> {
        let mut ready = Vec::new();
        let mut leaf = None;
        let mut validate_next_pack = validate_pack_namespace;
        for Upload {
            reservation,
            source,
            id,
            length,
            lease,
            reply,
            repair,
            #[cfg(feature = "s1-overlap-diag")]
            put_id,
            #[cfg(feature = "s1-overlap-diag")]
                enqueued_ns: _,
        } in uploads
        {
            let Some(entered) = lease.try_enter() else {
                let _ = reply.send(Err(Error::Unauthorized));
                continue;
            };
            let bracket = self.writers.enter();
            writer_point("publish_entered");
            self.db.bump_epoch();
            let prepared = if length < crate::packfile::MICRO_BLOB {
                let validate_now = validate_next_pack;
                let outcome = self.prepare_micro(
                    index,
                    source,
                    id,
                    length,
                    &mut leaf,
                    repair,
                    reservation.clone(),
                    validate_now,
                );
                if outcome.is_ok() {
                    validate_next_pack = false;
                }
                outcome
            } else if let UploadSource::Disk(tmp, version) = source {
                #[cfg(feature = "s1-overlap-diag")]
                let _ = put_id;
                self.prepare(index, tmp, version, id, length, &mut leaf, repair)
            } else {
                Err(Error::Internal)
            };
            match prepared {
                Ok(outcome) => ready.push(Ready {
                    id,
                    length,
                    outcome,
                    reply,
                    _entered: entered,
                    _bracket: bracket,
                    reservation,
                }),
                Err(error) => {
                    drop(reservation);
                    let _ = reply.send(Err(error));
                }
            }
        }
        Group {
            leaf_id: 0,
            leaf,
            ready,
        }
    }

    /// The covering fence for one publication turn or one whole batch: one
    /// `sync_dir` per touched loose leaf, then the pack directory when
    /// records are pending and exactly one pack fence. Its result is shared
    /// by every item, as the per-leaf turn always shared one fence.
    fn fence(&self, groups: &[Group<'_>]) -> Fence {
        writer_point("covering_sync");
        let loose: Vec<Option<io::Result<()>>> = groups
            .iter()
            .map(|group| {
                #[cfg(not(feature = "s1-overlap-diag"))]
                {
                    group
                        .leaf
                        .as_deref()
                        .map(|path| sync_dir_for_publish(path, || sync_dir(path)))
                }
                #[cfg(feature = "s1-overlap-diag")]
                {
                    group.leaf.as_deref().map(|path| {
                        let (s, l) = group
                            .ready
                            .first()
                            .map(|r| (r.id[0], r.id[1]))
                            .unwrap_or((0, 0));
                        let _g = crate::overlap_diag::SyncGuard::start("leaf_sync", 0, s, l);
                        sync_dir_for_publish(path, || sync_dir(path))
                    })
                }
            })
            .collect();
        // The production build keeps the original text byte for byte; only the
        // diagnostic build wraps the pack fence in a phase guard.
        #[cfg(not(feature = "s1-overlap-diag"))]
        {
            Fence {
                loose,
                pack: self.fence_pack(),
            }
        }
        #[cfg(feature = "s1-overlap-diag")]
        {
            let (s, l) = groups
                .first()
                .and_then(|g| g.ready.first())
                .map(|r| (r.id[0], r.id[1]))
                .unwrap_or((0, 0));
            let _pf = crate::overlap_diag::PhaseGuard::start("pack_fence", 0, s, l);
            let pack = self.fence_pack();
            drop(_pf);
            Fence { loose, pack }
        }
    }

    fn fence_pack(&self) -> io::Result<()> {
        let _fence = self.pack_fence.lock().map_err(|_| io::ErrorKind::Other)?;
        self.fence_pack_locked()
    }

    /// Caller holds pack_fence, never pack_turn. Batch and standalone fences
    /// share this gate so a pending-directory check cannot duplicate a sync
    /// while another publication fence is in flight.
    fn fence_pack_locked(&self) -> io::Result<()> {
        if self.packs.has_pending().unwrap_or(true) {
            #[cfg(test)]
            let hook_installed = SYNC_DIR_HOOK.with(|hook| hook.borrow().is_some());
            #[cfg(not(test))]
            let hook_installed = false;
            if hook_installed || self.packs.needs_directory_sync() {
                sync_dir_for_publish(self.packs.directory(), || self.packs.sync_directory())?;
            }
        }
        // Always called: a poisoned store refuses even when nothing is
        // dirty, so an uncommitted record can never be indexed.
        self.packs.sync_pending()
    }

    /// Make one prepared item visible once its leaf and the shared pack fence
    /// are durable; the caller holds the shard's exclusive lock.
    fn finish(
        &self,
        index: &mut ShardIndex,
        item: Ready<'_>,
        loose: &Option<io::Result<()>>,
        pack: &io::Result<()>,
    ) {
        let Ready {
            id,
            length,
            outcome,
            reply,
            _entered: entered,
            _bracket: bracket,
            reservation,
        } = item;
        let result = (|| {
            if let Some(Err(e)) = loose {
                return Err(Error::Io(e.kind()));
            }
            pack.as_ref().map_err(|e| Error::Io(e.kind()))?;
            if matches!(loose, Some(Ok(()))) {
                self.confirmed[usize::from(u16::from_be_bytes([id[0], id[1]]))]
                    .store(true, Ordering::Release);
            }
            self.db.blob_barrier()?;
            match fs::remove_file(self.path(&id).with_extension("bad")) {
                Ok(()) => {
                    sync_dir(self.path(&id).parent().expect("blob leaf"))?;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
            if matches!(
                outcome,
                Installation::Created
                    | Installation::Existing
                    | Installation::PackedExisting
                    | Installation::Repaired
            ) {
                index.insert(id, length);
            }
            if matches!(outcome, Installation::Repaired) {
                diagnostic!("replaced damaged blob {}", hex::encode(id));
            }
            Ok(matches!(outcome, Installation::Created))
        })();
        drop(reservation);
        // All publication effects are settled. Close this decision before a
        // caller can observe its reply and reload the named registry.
        drop(bracket);
        drop(entered);
        let _ = reply.send(result);
        #[cfg(test)]
        writer_point("replied");
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_micro(
        &self,
        index: &mut ShardIndex,
        source: UploadSource,
        id: Id,
        length: u64,
        leaf: &mut Option<PathBuf>,
        allow_repair: bool,
        reservation: Option<Arc<crate::space::Reservation>>,
        validate_namespace: bool,
    ) -> Result<Installation> {
        self.db.blob_barrier()?;
        let staged = source.reader()?;
        let path = self.path(&id);
        let mut finding = Finding(None);
        // An earlier finding whose mark did not complete: finish it first.
        if index.pending.contains(&id) {
            self.mark(index, id, &mut finding)?;
        }
        let mut repair = false;
        if let Some(location) = self.packs.location(&id)? {
            let intact = match self.packs.open_blob(location) {
                Ok(mut stored) => stored_matches(&mut stored, length, &id)?,
                // The pinned segment no longer covers the indexed extent.
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => false,
                Err(e) => return Err(e.into()),
            };
            if intact {
                return Ok(Installation::PackedExisting);
            }
            if !allow_repair {
                return Err(Error::Internal);
            }
            // Same finding as a read: durably marked and absent before the
            // repair is tried, so a failed repair leaves the blob absent.
            self.mark(index, id, &mut finding)?;
            repair = true;
        } else {
            match File::open(&path) {
                Ok(mut stored) => {
                    if stored_matches(&mut stored, length, &id)? {
                        stored.sync_all()?;
                        *leaf = Some(path.parent().expect("blob leaf").to_path_buf());
                        return Ok(Installation::Existing);
                    }
                    if !allow_repair {
                        return Err(Error::Internal);
                    }
                    self.mark(index, id, &mut finding)?;
                    repair = true;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        self.packs
            .append_verified_in_turn(
                id,
                length,
                staged,
                reservation,
                validate_namespace,
                |location| self.packs.verify_installed(location, &id),
            )
            .map(|_| {
                if repair {
                    Installation::Repaired
                } else {
                    Installation::Created
                }
            })
            .map_err(|e| {
                if e.kind() == io::ErrorKind::InvalidData {
                    Error::Internal
                } else {
                    Error::Io(e.kind())
                }
            })
    }

    /// An upload can collect alongside other shards while doing its own `aa`
    /// sync. The first to finish that work syncs `blobs/` for the turn. Both
    /// ancestor fences must pass before a loose blob can be installed. Each
    /// is reused only through a receipt that still matches its directory, so
    /// a PUT into an existing leaf pays the `aa/` fence once per process.
    fn prepare_loose_leaf(&self, id: &Id) -> io::Result<PathBuf> {
        let name = hex::encode(id);
        let root = self.dir.root.join("blobs");
        let (aa, created) = create_child_status(&root, &name[..2])?;
        let shard = usize::from(id[0]);
        let identity = crate::directory::identity(&aa)?;
        let root_receipt = LooseRootReceipt {
            root: Version::from(fs::symlink_metadata(&root)?),
            shard: identity,
        };
        let turn = {
            let mut fences = self.loose_fences.lock().map_err(|_| io::ErrorKind::Other)?;
            // The shard lock serializes reuse and creation of this aa. Do not
            // reuse a receipt on mkdir, after restart, or after a namespace change.
            if created {
                fences.roots[shard] = None;
                fences.shards[shard] = None;
            }
            let prior = fences.roots[shard].take();
            if !created && prior.as_ref() == Some(&root_receipt) {
                fences.roots[shard] = prior;
                None
            } else {
                Some(fences.admit())
            }
        };
        let admitted = turn.is_some();
        if admitted {
            writer_point("loose_root_admitted");
        }
        let leaf = create_child_status(&aa, &name[2..4]);
        // The caller holds this shard's publication lock, so `aa/` holds
        // exactly the entries a fence of it from here makes durable.
        let (shard_receipt, fresh) = match &leaf {
            Ok((_, fresh)) => (
                Some(LooseShardReceipt {
                    shard: identity,
                    entries: Version::from(fs::symlink_metadata(&aa)?),
                }),
                *fresh,
            ),
            Err(_) => (None, false),
        };
        // A leaf this turn created changed `aa/` and always needs the fence.
        let fence_shard = {
            let mut fences = self.loose_fences.lock().map_err(|_| io::ErrorKind::Other)?;
            shard_receipt.filter(|receipt| {
                if fresh {
                    return true;
                }
                let prior = fences.shards[shard].take();
                if prior.as_ref() == Some(receipt) {
                    fences.shards[shard] = prior;
                    return false;
                }
                true
            })
        };
        let fenced_shard = fence_shard.map(|receipt| {
            writer_point("loose_shard_fence");
            #[cfg(feature = "s1-overlap-diag")]
            let _g = crate::overlap_diag::SyncGuard::start("aa_sync", 0, id[0], id[1]);
            (sync_dir_for_publish(&aa, || sync_dir(&aa)), receipt)
        });
        if let Some(turn) = turn {
            // Fence even if our own leaf failed: others may depend on this turn.
            #[cfg(feature = "s1-overlap-diag")]
            let rt_t0 = crate::overlap_diag::now_ns();
            #[cfg(feature = "s1-overlap-diag")]
            let mut ran_root_sync = false;
            turn.get_or_init(|| {
                #[cfg(feature = "s1-overlap-diag")]
                {
                    ran_root_sync = true;
                }
                self.loose_fences
                    .lock()
                    .map_err(|_| io::ErrorKind::Other)?
                    .close(&turn);
                #[cfg(feature = "s1-overlap-diag")]
                let _g = crate::overlap_diag::SyncGuard::start("root_sync", 0, id[0], id[1]);
                sync_dir_for_publish(&root, || sync_dir(&root))
            })
            .as_ref()
            .map_err(|e| e.kind())?;
            #[cfg(feature = "s1-overlap-diag")]
            if !ran_root_sync {
                crate::overlap_diag::record_span(
                    "root_turn_wait",
                    0,
                    id[0],
                    id[1],
                    rt_t0,
                    crate::overlap_diag::now_ns(),
                    0,
                    false,
                );
            }
        }
        let (leaf, _) = leaf?;
        // A failed `aa/` fence, like a failed root fence or a failed leaf,
        // leaves no receipt for either directory.
        if let Some((fence, receipt)) = fenced_shard {
            fence?;
            self.loose_fences
                .lock()
                .map_err(|_| io::ErrorKind::Other)?
                .shards[shard] = Some(receipt);
        }
        if admitted {
            self.loose_fences
                .lock()
                .map_err(|_| io::ErrorKind::Other)?
                .roots[shard] = Some(root_receipt);
        }
        Ok(leaf)
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare(
        &self,
        index: &mut ShardIndex,
        tmp: TempPath,
        version: Version,
        id: Id,
        length: u64,
        leaf: &mut Option<PathBuf>,
        allow_repair: bool,
    ) -> Result<Installation> {
        self.db.blob_barrier()?;
        if version != Version::from(fs::symlink_metadata(&tmp)?) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "blob staging changed").into());
        }
        let mut finding = Finding(None);
        if index.pending.contains(&id) {
            self.mark(index, id, &mut finding)?;
        }
        let indexed = index.length(&id);
        let path = self.path(&id);
        let mut repair = false;
        let present = match File::open(&path) {
            Ok(mut stored) => {
                if stored_matches(&mut stored, length, &id)? {
                    stored.sync_all()?;
                } else {
                    if !allow_repair {
                        return Err(Error::Internal);
                    }
                    self.mark(index, id, &mut finding)?;
                    repair = true;
                }
                true
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                repair = indexed.is_some();
                if repair {
                    self.mark(index, id, &mut finding)?;
                }
                repair
            }
            Err(e) => return Err(e.into()),
        };
        if leaf.is_none() {
            *leaf = Some(self.prepare_loose_leaf(&id)?);
        }
        if repair {
            tmp.persist(&path).map_err(|e| e.error)?;
        } else if !present {
            #[cfg(feature = "s1-overlap-diag")]
            let _g = crate::overlap_diag::PhaseGuard::start("persist", 0, id[0], id[1]);
            tmp.persist_noclobber(&path).map_err(|e| e.error)?;
        }
        if repair || !present {
            // Validate the installed inode, not merely the staged metadata
            // receipt, before syncing and indexing it.
            #[cfg(feature = "s1-overlap-diag")]
            let _g = crate::overlap_diag::PhaseGuard::start("installed_verify", 0, id[0], id[1]);
            if !stored_matches(&mut File::open(&path)?, length, &id)? {
                self.mark(index, id, &mut finding)?;
                return Err(Error::Internal);
            }
        }
        Ok(if repair {
            Installation::Repaired
        } else if present {
            Installation::Existing
        } else {
            Installation::Created
        })
    }
}

fn stage_verify(tmp: &TempPath, id: Id, length: u64) -> Result<Version> {
    // Check scratch storage against the verified streaming digest while
    // isolated, not while holding the publication lock.
    let mut staged = File::open(tmp)?;
    let version = Version::from(staged.metadata()?);
    if !stored_matches(&mut staged, length, &id)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "blob staging read-back mismatch",
        )
        .into());
    }
    Ok(version)
}

/// The pack lifecycle's policy step, on a thread this store owns for its
/// lifetime. A fence used to run the rewrite inline, so the request whose
/// acknowledged upload tripped the threshold paid for copying a whole
/// segment before its reply; now the fence only posts a request. Bounded:
/// one thread per store, one rewrite at a time (the pack store refuses a
/// second), one pending request at most (a fence that finds the slot full is
/// already covered), and no spinning (a turn ends when the policy finds
/// nothing eligible). Lifecycle-owned: `Drop` closes the channel and joins,
/// so a turn never outlives the store, the directory lease is released only
/// after the last turn, and a test that drops the store sees a settled pack.
/// The copy itself holds no append gate: uploads beside it pay only for the
/// reservation and the switch, two metadata publishes.
struct Maintenance {
    request: Mutex<Option<std::sync::mpsc::SyncSender<Request>>>,
    turns: Arc<(Mutex<Turns>, std::sync::Condvar)>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[derive(Default)]
struct Turns {
    /// Requests accepted by the slot.
    requested: u64,
    /// Requests whose turn ended.
    completed: u64,
}

enum Request {
    /// Run the policy until it finds nothing eligible.
    Reclaim,
    /// Install a cutpoint hook on the maintenance thread (tests).
    #[cfg(test)]
    Hook(crate::packfile::lifecycle::ReclaimHook),
}

impl Maintenance {
    fn start(packs: Arc<crate::packfile::PackStore>, dir: Arc<Directory>) -> anyhow::Result<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let turns = Arc::new((Mutex::new(Turns::default()), std::sync::Condvar::new()));
        let thread = {
            let turns = turns.clone();
            std::thread::Builder::new()
                .name("pack-maintenance".into())
                .spawn(move || maintain(packs, dir, rx, turns))
                .context("cannot spawn the pack maintenance thread")?
        };
        Ok(Maintenance {
            request: Mutex::new(Some(tx)),
            turns,
            thread: Some(thread),
        })
    }

    /// Post a policy request; returns whether this call filled the slot.
    fn request(&self) -> bool {
        let (lock, _) = &*self.turns;
        // Under the turn lock, so `completed` can never run ahead of a
        // request the thread has already taken out of the slot.
        let mut turns = lock.lock().unwrap_or_else(|e| e.into_inner());
        let sent = {
            let slot = self.request.lock().unwrap_or_else(|e| e.into_inner());
            slot.as_ref()
                .is_some_and(|tx| tx.try_send(Request::Reclaim).is_ok())
        };
        if sent {
            turns.requested += 1;
        }
        sent
    }

    /// Block until every accepted request has had its turn.
    #[cfg(test)]
    fn settle(&self) {
        let (lock, cv) = &*self.turns;
        let mut turns = lock.lock().unwrap_or_else(|e| e.into_inner());
        while turns.completed < turns.requested {
            turns = cv.wait(turns).unwrap_or_else(|e| e.into_inner());
        }
    }

    #[cfg(test)]
    fn turn_count(&self) -> (u64, u64) {
        let turns = self.turns.0.lock().unwrap_or_else(|e| e.into_inner());
        (turns.requested, turns.completed)
    }

    /// Stop the thread after its current turn.
    fn close(&mut self) {
        self.request
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            diagnostic!("pack maintenance thread panicked");
        }
    }
}

impl Drop for Blobs {
    fn drop(&mut self) {
        self.maintenance.close();
    }
}

/// The thread body: one turn per request. A hook request installs a
/// cutpoint hook on this thread (replacing the previous one) and counts as
/// a turn, so a test that settles after it knows it is in place.
fn maintain(
    packs: Arc<crate::packfile::PackStore>,
    dir: Arc<Directory>,
    rx: std::sync::mpsc::Receiver<Request>,
    turns: Arc<(Mutex<Turns>, std::sync::Condvar)>,
) {
    #[cfg(test)]
    let mut hook = None;
    while let Ok(request) = rx.recv() {
        match request {
            Request::Reclaim => reclaim_packs(&packs, &dir),
            #[cfg(test)]
            Request::Hook(h) => {
                // Held until replaced or the thread ends; dropping restores
                // the thread-local slot.
                hook = Some(crate::packfile::lifecycle::install_reclaim_hook(h));
            }
        }
        let (lock, cv) = &*turns;
        lock.lock().unwrap_or_else(|e| e.into_inner()).completed += 1;
        cv.notify_all();
    }
    #[cfg(test)]
    drop(hook);
}

/// The policy step: rewrite eligible segments until the policy finds none.
/// A refusal (nothing eligible, no room) is silent; a failure leaves the
/// pack as it was and is reported, never propagated to an acknowledged
/// upload. The next fence asks again.
fn reclaim_packs(packs: &crate::packfile::PackStore, dir: &Directory) {
    loop {
        match packs.reclaim(dir) {
            Ok(Some(done)) => diagnostic!(
                "pack reclaim: segment {} rewritten into {} ({} records, {} superseded bytes dropped)",
                done.retired,
                done.created,
                done.records,
                done.superseded_bytes
            ),
            Ok(None) => break,
            Err(e) => {
                diagnostic!("pack reclaim deferred: {}", e.kind());
                break;
            }
        }
    }
}

// Even on an early error, log the diagnosis after the mark/fence attempt.
struct Finding(Option<Id>);
impl Drop for Finding {
    fn drop(&mut self) {
        if let Some(id) = self.0 {
            diagnostic!(
                "stored blob missing, wrong size or hash: {}",
                hex::encode(id)
            );
        }
    }
}

// Deterministic interleaving hook for tests: fired inside a real
// publish/damage turn while the writer bracket is held (before the turn's
// epoch bump), so a test can hold a mutation mid-flight on another thread
// and drive GC capture/seal decisions against the exact interleaving the
// epoch alone cannot fence (gate M04). Compiled out of production builds.
// The hook is thread-local because each test runs install/mark on its own
// writer thread, which installs its own hook; tests therefore never share
// state (the process-global hook pattern is what made the inventory
// mid-scan tests flaky under the full parallel suite). Macro invocations
// carry no rustdoc, so this block is a plain comment.
/// The hook payload type, factored out for the thread-local slot.
#[cfg(test)]
type WriterHook = Box<dyn Fn(&str) + Send>;

#[cfg(test)]
thread_local! {
    static WRITER_HOOK: std::cell::RefCell<Option<WriterHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn writer_point(stage: &'static str) {
    WRITER_HOOK.with(|hook| {
        if let Some(hook) = hook.borrow().as_ref() {
            hook(stage);
        }
    });
}

#[cfg(not(test))]
fn writer_point(stage: &'static str) {
    let _ = stage;
}

/// Installs a writer hook for the current thread; dropped even on panic.
#[cfg(test)]
struct WriterHookGuard;

#[cfg(test)]
impl Drop for WriterHookGuard {
    fn drop(&mut self) {
        WRITER_HOOK.with(|hook| *hook.borrow_mut() = None);
    }
}

#[cfg(test)]
fn install_writer_hook(hook: WriterHook) -> WriterHookGuard {
    WRITER_HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
    WriterHookGuard
}

#[cfg(test)]
type StatsHook = Box<dyn Fn(usize) + Send>;

#[cfg(test)]
thread_local! {
    static STATS_HOOK: std::cell::RefCell<Option<StatsHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn stats_point(shard_idx: usize) {
    STATS_HOOK.with(|hook| {
        if let Some(hook) = hook.borrow().as_ref() {
            hook(shard_idx);
        }
    });
}

#[cfg(not(test))]
fn stats_point(shard_idx: usize) {
    let _ = shard_idx;
}

#[cfg(test)]
struct StatsHookGuard;

#[cfg(test)]
impl Drop for StatsHookGuard {
    fn drop(&mut self) {
        STATS_HOOK.with(|hook| *hook.borrow_mut() = None);
    }
}

#[cfg(test)]
fn install_stats_hook(hook: StatsHook) -> StatsHookGuard {
    STATS_HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
    StatsHookGuard
}

#[cfg(test)]
type SyncDirHook = Box<dyn Fn(&std::path::Path) -> Option<io::Result<()>> + Send>;

#[cfg(test)]
thread_local! {
    static SYNC_DIR_HOOK: std::cell::RefCell<Option<SyncDirHook>> =
        const { std::cell::RefCell::new(None) };
}

fn sync_dir_for_publish(
    _path: &std::path::Path,
    sync: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    #[cfg(test)]
    if let Some(res) = SYNC_DIR_HOOK.with(|hook| hook.borrow().as_ref().and_then(|h| h(_path))) {
        return res;
    }
    sync()
}

#[cfg(test)]
struct SyncDirHookGuard;

#[cfg(test)]
impl Drop for SyncDirHookGuard {
    fn drop(&mut self) {
        SYNC_DIR_HOOK.with(|hook| *hook.borrow_mut() = None);
    }
}

#[cfg(test)]
fn install_sync_dir_hook(hook: SyncDirHook) -> SyncDirHookGuard {
    SYNC_DIR_HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
    SyncDirHookGuard
}

fn stored_matches(file: &mut impl io::Read, length: u64, id: &Id) -> io::Result<bool> {
    crate::readback::Receipt {
        length,
        hash: (*id).into(),
    }
    .matches(file)
}

fn scan_parallel(
    shards: &[(u8, PathBuf)],
    workers: usize,
    scan: impl Fn(u8, &std::path::Path, &mut ShardIndex) -> anyhow::Result<()> + Sync,
) -> anyhow::Result<Shards> {
    let mut index: Shards = std::array::from_fn(|_| ShardIndex::default());
    std::thread::scope(|scope| -> anyhow::Result<()> {
        let jobs: Vec<_> = (0..workers)
            .map(|i| {
                let scan = &scan;
                scope.spawn(move || -> anyhow::Result<Shards> {
                    let mut index: Shards = std::array::from_fn(|_| ShardIndex::default());
                    for (a, path) in shards.iter().skip(i).step_by(workers) {
                        scan(*a, path, &mut index[*a as usize])?;
                    }
                    Ok(index)
                })
            })
            .collect();
        for job in jobs {
            let part = job
                .join()
                .map_err(|_| anyhow::anyhow!("blob scan worker panicked"))??;
            for (slot, shard) in index.iter_mut().zip(part) {
                if !shard.lengths.is_empty() {
                    ensure!(slot.lengths.is_empty(), "overlapping scan shards");
                    *slot = shard;
                }
            }
        }
        Ok(())
    })?;
    Ok(index)
}

fn scan_shard(a: u8, path: &std::path::Path, index: &mut ShardIndex) -> anyhow::Result<()> {
    for bb in fs::read_dir(path)? {
        let bb = bb?;
        let Some(b) = shard(&bb)? else { continue };
        let mut marked = Vec::new();
        for file in fs::read_dir(bb.path())? {
            let file = file?;
            let inspect = || -> anyhow::Result<Option<(Id, bool, u64)>> {
                if skip_dot(&file)? {
                    return Ok(None);
                }
                ensure!(file.file_type()?.is_file(), "not a regular blob file");
                let name = file.file_name();
                let name = name.to_str().context("invalid blob filename")?;
                let bad = name.strip_suffix(".bad");
                let id: Id = parse_id(bad.unwrap_or(name))
                    .ok()
                    .context("invalid blob filename")?;
                ensure!(id[..2] == [a, b], "misplaced blob");
                let len = file.metadata()?.len();
                ensure!(bad.is_some() || len <= MAX, "invalid sized blob");
                Ok(Some((id, bad.is_some(), len)))
            };
            match inspect().with_context(|| file.path().display().to_string())? {
                Some((id, true, _)) => marked.push(id),
                Some((id, false, len)) if len > 0 => index.insert(id, len),
                _ => (),
            }
        }
        // A repair died between install and removal of the mark. A PUT
        // rechecks the canonical inode before removing that evidence.
        for id in marked {
            index.remove(&id);
        }
    }
    Ok(())
}

pub(crate) fn dot_file(entry: &fs::DirEntry) -> io::Result<bool> {
    Ok(entry.file_name().as_encoded_bytes().starts_with(b".") && entry.file_type()?.is_file())
}
fn skip_dot(entry: &fs::DirEntry) -> io::Result<bool> {
    let skip = dot_file(entry)?;
    if skip {
        diagnostic!("skipping {}", entry.path().display());
    }
    Ok(skip)
}
fn shard(entry: &fs::DirEntry) -> anyhow::Result<Option<u8>> {
    if skip_dot(entry)? {
        return Ok(None);
    }
    ensure!(
        entry.file_type()?.is_dir(),
        "expected a blob shard directory: {}",
        entry.path().display()
    );
    let name = entry.file_name();
    let [byte] = name
        .to_str()
        .and_then(|s| parse_id(s).ok())
        .with_context(|| format!("invalid shard name: {}", entry.path().display()))?;
    Ok(Some(byte))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write as _};
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;
    use std::time::Duration;
    #[test]
    fn scan_distributes_disjoint_shards_and_propagates_worker_errors() {
        let shards: Vec<_> = (0..12).map(|n| (n, PathBuf::new())).collect();
        let threads = std::sync::Mutex::new(std::collections::HashSet::new());
        let index = scan_parallel(&shards, 3, |n, _, i| {
            threads.lock().unwrap().insert(std::thread::current().id());
            i.insert([n; 32], 1);
            Ok(())
        })
        .unwrap();
        assert_eq!(threads.into_inner().unwrap().len(), 3);
        assert_eq!(
            (
                index.iter().map(|s| s.lengths.len()).sum::<usize>(),
                index.iter().map(|s| s.bytes).sum::<u64>()
            ),
            (12, 12)
        );
        assert!(
            scan_parallel(&shards, 3, |n, _, _| {
                ensure!(n != 7, "invalid shard");
                Ok(())
            })
            .is_err()
        );
    }

    #[test]
    fn batch_group_commit_has_one_fence_and_no_visibility_before_it() {
        use std::time::Duration;
        for fail in [false, true] {
            let stack = bracket_stack();
            let bodies = same_leaf();
            let mut wire = Vec::new();
            for body in bodies.into_iter().chain([bodies[0]]) {
                wire.extend_from_slice(blake3::hash(&body).as_bytes());
                wire.extend_from_slice(&4u32.to_be_bytes());
                wire.extend_from_slice(&body);
            }
            let runtime = tokio::runtime::Runtime::new().unwrap();
            // Deliberately split every header and payload across body chunks.
            let length = wire.len() as u64;
            let body = Body::from_stream(futures_util::stream::iter(
                wire.into_iter()
                    .map(|b| Ok::<_, io::Error>(axum::body::Bytes::from(vec![b]))),
            ));
            let staged = runtime
                .block_on(stack.blobs.stage_batch(length, body))
                .unwrap();
            assert_eq!(stack.blobs.stats().unwrap(), (0, 0));
            let (at_sync, sync_rx) = mpsc::channel();
            let (release, released) = mpsc::channel();
            let blobs = stack.blobs.clone();
            let worker = std::thread::spawn(move || {
                let _hook = install_sync_dir_hook(Box::new(move |_| {
                    at_sync.send(()).unwrap();
                    released.recv_timeout(Duration::from_secs(10)).unwrap();
                    Some(if fail {
                        Err(io::ErrorKind::StorageFull.into())
                    } else {
                        Ok(())
                    })
                }));
                blobs.commit_batch(staged, crate::auth::Identity::legacy(0))
            });
            sync_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let id = *blake3::hash(&bodies[0]).as_bytes();
            // The batch fence runs with every shard lock released, so readers of
            // any shard stay independent of it; nothing is indexed before the
            // covering fence, so every read endpoint still sees an empty store.
            assert!(stack.blobs.shards[id[0] as usize].index.try_read().is_ok());
            assert_eq!(stack.blobs.stats().unwrap(), (0, 0));
            assert!(!worker.is_finished());
            release.send(()).unwrap();
            let result = worker.join().unwrap();
            assert!(sync_rx.try_recv().is_err(), "exactly one covering fence");
            if fail {
                assert!(result.is_err());
                assert_eq!(stack.blobs.stats().unwrap(), (0, 0));
                assert!(stack.dir.bodies.has_upload_reservations());
                // The interrupted fence can be settled by a later upload, but
                // it must retain its scratch allowance until that fence runs.
                assert!(
                    !runtime
                        .block_on(stack.blobs.clone().put(
                            &crate::auth::Identity::legacy(0),
                            id,
                            bodies[0].len() as u64,
                            Body::from(bodies[0].to_vec()),
                        ))
                        .unwrap()
                );
            } else {
                let result = serde_json::to_value(result.unwrap()).unwrap();
                assert_eq!(
                    result,
                    serde_json::json!({"created":2,"existing":1,"bytes_stored":8})
                );
                assert_eq!(stack.blobs.stats().unwrap(), (2, 8));
            }
            assert!(!stack.dir.bodies.has_upload_reservations());
            shutdown(stack);
        }
    }

    // ---- Finding 6: one grouped pack fence per batch, independent readers,
    // and no per-frame staging sync for packed micro frames.

    fn wire(bodies: &[Vec<u8>]) -> Vec<u8> {
        let mut wire = Vec::new();
        for body in bodies {
            wire.extend_from_slice(blake3::hash(body).as_bytes());
            wire.extend_from_slice(&(body.len() as u32).to_be_bytes());
            wire.extend_from_slice(body);
        }
        wire
    }

    /// Length of the micro payloads below: 26 text bytes plus a 32-byte tail.
    const MICRO: u64 = 58;

    /// Distinct small payloads whose ids spread over many leaves.
    fn micro_bodies(first: u32, count: usize) -> Vec<Vec<u8>> {
        (first..first + count as u32)
            .map(|n| {
                let mut body = format!("finding-six-micro-{n:08}").into_bytes();
                body.extend_from_slice(blake3::hash(&n.to_le_bytes()).as_bytes());
                body
            })
            .collect()
    }

    /// Stage one batch on this thread, counting staging data syncs.
    fn stage_counting(
        stack: &BracketStack,
        bodies: &[Vec<u8>],
        stage_syncs: &Arc<AtomicUsize>,
    ) -> batch::Staged {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let counter = stage_syncs.clone();
            let _hook = batch::install_stage_sync_hook(Box::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                None
            }));
            let bytes = wire(bodies);
            let length = bytes.len() as u64;
            let body = Body::from_stream(futures_util::stream::once(async move {
                Ok::<_, io::Error>(axum::body::Bytes::from(bytes))
            }));
            stack.blobs.stage_batch(length, body).await.unwrap()
        })
    }

    fn distinct_leaves(bodies: &[Vec<u8>]) -> usize {
        bodies
            .iter()
            .map(|body| {
                u16::from_be_bytes([
                    blake3::hash(body).as_bytes()[0],
                    blake3::hash(body).as_bytes()[1],
                ])
            })
            .collect::<HashSet<_>>()
            .len()
    }

    #[test]
    fn batch_pays_one_pack_fence_and_one_index_block_whatever_its_leaf_count() {
        let stack = bracket_stack();
        assert_eq!(micro_bodies(0, 1)[0].len() as u64, MICRO);
        let stage_syncs = Arc::new(AtomicUsize::new(0));
        let bodies = micro_bodies(0, 300);
        let leaves = distinct_leaves(&bodies);
        assert!(
            leaves > 120,
            "expected a spread-out batch, got {leaves} leaves"
        );
        let staged = stage_counting(&stack, &bodies, &stage_syncs);
        assert_eq!(
            stage_syncs.load(Ordering::SeqCst),
            0,
            "micro frames need no staging sync"
        );
        let result = stack
            .blobs
            .commit_batch(staged, crate::auth::Identity::legacy(0))
            .unwrap();
        assert_eq!(
            serde_json::to_value(&result).unwrap(),
            serde_json::json!({"created":300,"existing":0,"bytes_stored":300 * MICRO})
        );
        // fences, data syncs, boundary publishes, index rewrites, index appends, index bytes
        let (fences, data, committed, rewrites, appends, bytes) = stack.blobs.packs.fence_stats();
        assert_eq!(
            (fences, data, committed, rewrites, appends),
            (1, 1, 1, 1, 0)
        );
        assert!(bytes > b"ssync-pack-index 2\n".len() as u64);
        let index = fs::read(stack.dir.root.join("packs/index")).unwrap();
        assert_eq!(bytes, index.len() as u64, "rewrite wrote exactly the file");
        assert!(index.starts_with(b"ssync-pack-index 2\n"));
        // 300 rows, one header line and one checksum line.
        assert_eq!(index.iter().filter(|b| **b == b'\n').count(), 300 + 2);

        // A second batch appends one block: only its own rows cost I/O.
        let more = micro_bodies(1000, 200);
        let staged = stage_counting(&stack, &more, &stage_syncs);
        assert_eq!(stage_syncs.load(Ordering::SeqCst), 0);
        let result = stack
            .blobs
            .commit_batch(staged, crate::auth::Identity::legacy(0))
            .unwrap();
        assert_eq!(result.created, 200);
        let (fences2, data2, committed2, rewrites2, appends2, bytes2) =
            stack.blobs.packs.fence_stats();
        assert_eq!(
            (fences2, data2, committed2, rewrites2, appends2),
            (2, 2, 2, 1, 1)
        );
        let appended = bytes2 - bytes;
        let after = fs::read(stack.dir.root.join("packs/index")).unwrap();
        assert_eq!(appended, (after.len() - index.len()) as u64);
        // One row is 64 hex digits, three numbers and spaces (~74 bytes); 200
        // rows plus one checksum line: proportional to the new records, not
        // to the 500-row store, and no header or earlier rows are rewritten.
        assert!(
            appended < 40 * 1024,
            "appended {appended} bytes for 200 rows"
        );
        assert!(
            appended > 200 * 70,
            "appended {appended} bytes for 200 rows"
        );
        assert_eq!(stack.blobs.stats().unwrap(), (500, 500 * MICRO));

        // The derived index reads back as the exact pack-order row set.
        let rows = crate::packfile::index::IndexScan::new(
            File::open(stack.dir.root.join("packs/index")).unwrap(),
        )
        .unwrap();
        let mut rows = rows;
        let mut seen = Vec::new();
        while let Some((id, loc)) = rows.next().unwrap() {
            seen.push((id, loc));
        }
        assert_eq!(seen.len(), 500);
        for (id, loc) in &seen {
            assert_eq!(loc.length, MICRO);
            assert_eq!(stack.blobs.packs.location(id).unwrap(), Some(*loc));
        }
        let offsets: Vec<u64> = seen.iter().map(|(_, loc)| loc.offset).collect();
        assert!(
            offsets.windows(2).all(|w| w[0] < w[1]),
            "rows follow pack order"
        );

        // Contrast: the single-PUT path still fences once per publication turn.
        let before = stack.blobs.packs.fence_stats().0;
        for body in micro_bodies(5000, 20) {
            let mut tmp = stack.blobs.dir.temp_file().unwrap();
            tmp.write_all(&body).unwrap();
            tmp.as_file().sync_all().unwrap();
            assert!(
                stack
                    .blobs
                    .install(
                        tmp.into_temp_path(),
                        *blake3::hash(&body).as_bytes(),
                        MICRO,
                        crate::auth::Identity::legacy(0)
                    )
                    .unwrap()
            );
        }
        assert_eq!(stack.blobs.packs.fence_stats().0, before + 20);
        assert_eq!(stack.blobs.stats().unwrap().0, 520);
        shutdown(stack);
    }

    #[test]
    fn readers_stay_independent_of_the_batch_fence_and_see_nothing_before_it() {
        let stack = bracket_stack();
        let seed = b"committed before the batch".to_vec();
        let seed_id = *blake3::hash(&seed).as_bytes();
        let mut tmp = stack.blobs.dir.temp_file().unwrap();
        tmp.write_all(&seed).unwrap();
        assert!(
            stack
                .blobs
                .install(
                    tmp.into_temp_path(),
                    seed_id,
                    seed.len() as u64,
                    crate::auth::Identity::legacy(0)
                )
                .unwrap()
        );
        let (_, mut pinned) = stack.blobs.checked_pin(seed_id).unwrap().unwrap();

        let bodies = micro_bodies(9000, 8);
        let stage_syncs = Arc::new(AtomicUsize::new(0));
        let staged = stage_counting(&stack, &bodies, &stage_syncs);
        let (at_fence, fence_rx) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let blobs = stack.blobs.clone();
        let worker = std::thread::spawn(move || {
            let _hook = crate::packfile::install_fence_hook(Box::new(move |stage| {
                if stage == "fence_data" {
                    at_fence.send(()).unwrap();
                    released.recv_timeout(Duration::from_secs(10)).unwrap();
                }
                None
            }));
            blobs.commit_batch(staged, crate::auth::Identity::legacy(0))
        });
        fence_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(!worker.is_finished());
        assert_eq!(
            stack.writers.in_flight(),
            8,
            "every item keeps its GC bracket"
        );

        // A reader pinned before the fence keeps its own generation and cursor.
        let mut first = [0u8; 9];
        pinned.read_exact(&mut first).unwrap();
        assert_eq!(&first, b"committed");
        // A fresh reader of a committed record completes during the fence: no
        // state lock is held across the data sync.
        let (done, done_rx) = mpsc::channel();
        let reader = stack.blobs.clone();
        std::thread::spawn(move || {
            let read = reader.checked_pin(seed_id).map(|p| p.map(|(len, _)| len));
            done.send(read).unwrap();
        });
        assert_eq!(
            done_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap(),
            Some(seed.len() as u64)
        );
        // Nothing from the batch is visible yet, through any read path.
        for body in &bodies {
            assert!(
                stack
                    .blobs
                    .checked_pin(*blake3::hash(body).as_bytes())
                    .unwrap()
                    .is_none()
            );
        }
        assert_eq!(stack.blobs.stats().unwrap(), (1, seed.len() as u64));
        assert!(
            stack.blobs.shards[seed_id[0] as usize]
                .index
                .try_read()
                .is_ok()
        );

        release.send(()).unwrap();
        assert_eq!(worker.join().unwrap().unwrap().created, 8);
        assert_eq!(stack.writers.in_flight(), 0);
        for body in &bodies {
            let id = *blake3::hash(body).as_bytes();
            let (len, mut file) = stack.blobs.checked_pin(id).unwrap().unwrap();
            assert_eq!(len, MICRO);
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, *body);
        }
        let mut rest = Vec::new();
        pinned.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, seed[9..]);
        assert_eq!(stack.blobs.packs.fence_stats().0, 2);
        shutdown(stack);
    }

    #[test]
    fn batch_micro_staging_uses_no_private_files_and_drop_releases_reservation() {
        let stack = bracket_stack();
        let bodies = micro_bodies(30000, 1024);
        let staged = stage_counting(&stack, &bodies, &Arc::new(AtomicUsize::new(0)));
        assert_eq!(staged.frames, 1024);
        assert_eq!(fs::read_dir(stack.dir.root.join("tmp")).unwrap().count(), 0);
        assert!(stack.dir.bodies.has_upload_reservations());
        assert_eq!(stack.blobs.stats().unwrap(), (0, 0));
        drop(staged);
        assert!(!stack.dir.bodies.has_upload_reservations());
        assert_eq!(
            stack
                .blobs
                .packs
                .location(blake3::hash(&bodies[0]).as_bytes())
                .unwrap(),
            None
        );
        shutdown(stack);
    }

    /// Gate 9 SHOULDFIX-1: duplicates inside a batch used to drop their lease
    /// at verification while their bytes stayed in the slab until the whole
    /// batch was consumed, so a duplicate-heavy 64 MiB request bypassed the
    /// 8 MiB cap. Every staged byte, duplicates included, now counts against
    /// the cap for exactly as long as it is resident.
    #[test]
    fn duplicate_frames_keep_their_slab_bytes_counted_until_the_batch_is_consumed() {
        let stack = bracket_stack();
        let bodies = micro_bodies(50_000, 100);
        let frames: Vec<Vec<u8>> = (0..1024).map(|i| bodies[i % 100].clone()).collect();
        let staged_bytes: u64 = frames.iter().map(|b| b.len() as u64).sum();
        let staged = stage_counting(&stack, &frames, &Arc::new(AtomicUsize::new(0)));
        assert_eq!(staged.uploads(), 100, "duplicates verified, then dropped");
        assert_eq!(
            stack.blobs.batch_memory.used(),
            staged_bytes,
            "every staged byte counts, duplicates included"
        );
        assert_eq!(fs::read_dir(stack.dir.root.join("tmp")).unwrap().count(), 0);
        let result = stack
            .blobs
            .commit_batch(staged, crate::auth::Identity::legacy(0))
            .unwrap();
        assert_eq!(result.created, 100);
        assert_eq!(stack.blobs.batch_memory.used(), 0);
        shutdown(stack);
    }

    fn spill_frames(count: u32, frame: usize) -> Vec<Vec<u8>> {
        (0..count)
            .map(|n| {
                let mut body = vec![n as u8; frame];
                body[..4].copy_from_slice(&n.to_be_bytes());
                body
            })
            .collect()
    }

    /// The cap bounds concurrent memory across requests: past 8 MiB of live
    /// micro frames, further frames stage to disk (under the upload
    /// reservation) instead of growing resident memory, and the batch still
    /// commits as one group. The overflow shares ONE unlinked spill file per
    /// batch: a named temp file per frame (create, link, unlink, reopen)
    /// dominated S2 ingest, where concurrent batches overflow the cap
    /// constantly.
    #[test]
    fn batch_memory_cap_falls_back_to_disk_past_eight_mib() {
        let stack = bracket_stack();
        let frame = 16 * 1024usize;
        let frames = spill_frames(600, frame);
        let staged = stage_counting(&stack, &frames, &Arc::new(AtomicUsize::new(0)));
        let in_memory = (batch::BATCH_MEMORY_CAP / frame as u64) as usize;
        assert_eq!(
            stack.blobs.batch_memory.used(),
            batch::BATCH_MEMORY_CAP,
            "the cap is filled exactly, not exceeded"
        );
        let spilled: Vec<&SpillSlice> = staged
            .sources()
            .filter_map(|source| match source {
                UploadSource::Spill(slice) => Some(slice),
                _ => None,
            })
            .collect();
        assert_eq!(spilled.len(), frames.len() - in_memory, "the rest spilled");
        assert!(
            spilled
                .iter()
                .all(|slice| Arc::ptr_eq(&slice.file, &spilled[0].file)),
            "one spill file for the whole batch"
        );
        assert_eq!(
            spilled[0].file.metadata().unwrap().len(),
            (spilled.len() * frame) as u64,
            "exactly the overflow reached disk, not resident memory"
        );
        assert_eq!(spilled[0].file.metadata().unwrap().nlink(), 0);
        assert_eq!(
            fs::read_dir(stack.dir.root.join("tmp")).unwrap().count(),
            0,
            "no per-frame staging names"
        );
        assert!(stack.dir.bodies.has_upload_reservations());
        let result = stack
            .blobs
            .commit_batch(staged, crate::auth::Identity::legacy(0))
            .unwrap();
        assert_eq!(result.created, frames.len() as u32);
        assert_eq!(stack.blobs.batch_memory.used(), 0);
        assert!(!stack.dir.bodies.has_upload_reservations());
        for body in &frames {
            assert_eq!(&served(&stack, *blake3::hash(body).as_bytes()), body);
        }
        shutdown(stack);
    }

    /// The spill file is scratch storage, not a receipt: a frame whose
    /// spilled bytes changed after the wire digest matched is refused by the
    /// pack append's own hash, is never indexed or acknowledged, and leaves
    /// every other frame of the batch published.
    #[test]
    fn spilled_frame_changed_on_disk_is_refused_and_never_published() {
        use std::os::unix::fs::FileExt as _;
        let stack = bracket_stack();
        let frames = spill_frames(600, 16 * 1024);
        let staged = stage_counting(&stack, &frames, &Arc::new(AtomicUsize::new(0)));
        let (victim, offset, file) = staged
            .entries()
            .find_map(|(source, id)| match source {
                UploadSource::Spill(slice) => Some((id, slice.offset, slice.file.clone())),
                _ => None,
            })
            .unwrap();
        file.write_all_at(b"\xff\xff\xff\xff\xff", offset + 100)
            .unwrap();
        assert!(
            stack
                .blobs
                .commit_batch(staged, crate::auth::Identity::legacy(0))
                .is_err(),
            "the batch is not acknowledged"
        );
        assert!(stack.blobs.packs.location(&victim).unwrap().is_none());
        assert!(stack.blobs.checked_pin(victim).unwrap().is_none());
        for body in &frames {
            let id = *blake3::hash(body).as_bytes();
            if id != victim {
                assert_eq!(&served(&stack, id), body);
            }
        }
        assert_eq!(stack.blobs.batch_memory.used(), 0);
        assert!(!stack.dir.bodies.has_upload_reservations());
        shutdown(stack);
    }

    /// A spilled frame split across network chunks and across spill buffer
    /// flushes is reassembled byte-exactly.
    #[test]
    fn spilled_frames_survive_arbitrary_chunking_and_buffer_flushes() {
        let stack = bracket_stack();
        let held = stack
            .blobs
            .batch_memory
            .try_reserve(batch::BATCH_MEMORY_CAP)
            .unwrap();
        let frames: Vec<Vec<u8>> = (0..40u32)
            .map(|n| {
                let len = [1usize, 37, 4096, 65_535, 30_001][n as usize % 5];
                let mut body: Vec<u8> = (0..len).map(|i| (i as u32 * 31 + n) as u8).collect();
                body.extend_from_slice(&n.to_be_bytes());
                body.truncate(len.max(4));
                body
            })
            .collect();
        let bytes = wire(&frames);
        let length = bytes.len() as u64;
        let chunks: Vec<_> = bytes
            .chunks(7919)
            .map(|c| Ok::<_, io::Error>(axum::body::Bytes::copy_from_slice(c)))
            .collect();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let staged = runtime
            .block_on(stack.blobs.stage_batch(
                length,
                Body::from_stream(futures_util::stream::iter(chunks)),
            ))
            .unwrap();
        assert!(
            staged
                .sources()
                .all(|source| matches!(source, UploadSource::Spill(_)))
        );
        assert_eq!(fs::read_dir(stack.dir.root.join("tmp")).unwrap().count(), 0);
        let result = stack
            .blobs
            .commit_batch(staged, crate::auth::Identity::legacy(0))
            .unwrap();
        assert_eq!(result.created, frames.len() as u32);
        for body in &frames {
            assert_eq!(&served(&stack, *blake3::hash(body).as_bytes()), body);
        }
        drop(held);
        shutdown(stack);
    }

    #[test]
    fn spilled_duplicate_is_verified_before_publication_and_retry() {
        let stack = bracket_stack();
        let held = stack
            .blobs
            .batch_memory
            .try_reserve(batch::BATCH_MEMORY_CAP)
            .unwrap();
        let mut frames = spill_frames(6, 60 * 1024);
        let loose = vec![7; crate::packfile::MICRO_BLOB as usize];
        frames.insert(3, loose);
        frames.insert(6, frames[0].clone());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let stage = |bytes: Vec<u8>| {
            runtime.block_on(
                stack
                    .blobs
                    .stage_batch(bytes.len() as u64, Body::from(bytes)),
            )
        };
        let mut corrupt = wire(&frames);
        // Damage the duplicate after enough micro payload has spilled to flush.
        let duplicate_tail = corrupt.len() - frames.last().unwrap().len() - 36 - 1;
        corrupt[duplicate_tail] ^= 1;
        assert!(matches!(stage(corrupt), Err(Error::HashMismatch)));
        assert_eq!(stack.blobs.stats().unwrap(), (0, 0));
        assert_eq!(fs::read_dir(stack.dir.root.join("tmp")).unwrap().count(), 0);
        assert!(!stack.dir.bodies.has_upload_reservations());

        let staged = stage(wire(&frames)).unwrap();
        let result = stack
            .blobs
            .commit_batch(staged, crate::auth::Identity::legacy(0))
            .unwrap();
        assert_eq!(result.created, 7);
        assert_eq!(result.existing, 1);
        for body in &frames {
            assert_eq!(&served(&stack, *blake3::hash(body).as_bytes()), body);
        }
        drop(held);
        shutdown(stack);
    }

    #[test]
    fn batch_checks_duplicate_memory_frames_and_declared_budget_before_publication() {
        let stack = bracket_stack();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let bodies = micro_bodies(31000, 1);
        let mut duplicate = wire(&[bodies[0].clone(), bodies[0].clone()]);
        *duplicate.last_mut().unwrap() ^= 1;
        let result = runtime.block_on(
            stack
                .blobs
                .stage_batch(duplicate.len() as u64, Body::from(duplicate)),
        );
        assert!(matches!(result, Err(Error::HashMismatch)));
        // A full header claiming more than the admitted body cannot allocate
        // staging or publish, even when the body stream ends at that header.
        let mut header = blake3::hash(&bodies[0]).as_bytes().to_vec();
        header.extend_from_slice(&65535u32.to_be_bytes());
        assert!(
            runtime
                .block_on(stack.blobs.stage_batch(36, Body::from(header)))
                .is_err()
        );
        assert_eq!(stack.blobs.stats().unwrap(), (0, 0));
        assert_eq!(fs::read_dir(stack.dir.root.join("tmp")).unwrap().count(), 0);
        assert!(!stack.dir.bodies.has_upload_reservations());
        shutdown(stack);
    }

    #[test]
    fn memory_source_is_rehashed_by_pack_append_before_publication() {
        let stack = bracket_stack();
        let body = b"private memory staging".to_vec();
        let id = *blake3::hash(&body).as_bytes();
        let mut corrupted = body.clone();
        corrupted[0] ^= 1;
        let mut index = stack.blobs.shards[id[0] as usize].index.write().unwrap();
        let mem_slice = |bytes: Vec<u8>| {
            let len = bytes.len();
            let lease = stack.blobs.batch_memory.try_reserve(len as u64).unwrap();
            UploadSource::Memory(MemorySlice {
                slab: Arc::new(batch::Slab {
                    bytes,
                    leases: vec![lease],
                }),
                range: 0..len,
            })
        };
        assert!(
            stack
                .blobs
                .prepare_micro(
                    &mut index,
                    mem_slice(corrupted),
                    id,
                    body.len() as u64,
                    &mut None,
                    false,
                    None,
                    true,
                )
                .is_err()
        );
        assert!(stack.blobs.packs.location(&id).unwrap().is_none());
        assert_eq!(index.length(&id), None);
        assert!(matches!(
            stack
                .blobs
                .prepare_micro(
                    &mut index,
                    mem_slice(body.clone()),
                    id,
                    body.len() as u64,
                    &mut None,
                    false,
                    None,
                    true,
                )
                .unwrap(),
            Installation::Created
        ));
        assert_eq!(stack.blobs.batch_memory.used(), 0);
        stack.blobs.packs.sync_pending().unwrap();
        let location = stack.blobs.packs.location(&id).unwrap().unwrap();
        let mut stored = stack.blobs.packs.open_blob(location).unwrap();
        assert!(stored_matches(&mut stored, body.len() as u64, &id).unwrap());
        drop(index);
        shutdown(stack);
    }

    #[test]
    fn micro_frames_skip_the_staging_sync_but_loose_frames_keep_theirs() {
        let stack = bracket_stack();
        let stage_syncs = Arc::new(AtomicUsize::new(0));
        let mut bodies = micro_bodies(20000, 3);
        let mut loose = vec![7u8; crate::packfile::MICRO_BLOB as usize];
        loose[..8].copy_from_slice(b"loose-fr");
        bodies.push(loose.clone());
        let staged = stage_counting(&stack, &bodies, &stage_syncs);
        assert_eq!(staged.frames, 4);
        assert_eq!(fs::read_dir(stack.dir.root.join("tmp")).unwrap().count(), 1);
        assert_eq!(
            stage_syncs.load(Ordering::SeqCst),
            1,
            "only the loose frame syncs"
        );
        let result = stack
            .blobs
            .commit_batch(staged, crate::auth::Identity::legacy(0))
            .unwrap();
        assert_eq!(result.created, 4);
        assert_eq!(result.bytes_stored, 3 * MICRO + loose.len() as u64);
        let loose_id = *blake3::hash(&loose).as_bytes();
        assert!(
            stack.blobs.path(&loose_id).is_file(),
            "large frame stays loose"
        );
        assert!(
            !stack
                .blobs
                .path(blake3::hash(&bodies[0]).as_bytes())
                .exists()
        );
        let (len, mut file) = stack.blobs.checked_pin(loose_id).unwrap().unwrap();
        assert_eq!(len, loose.len() as u64);
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, loose);
        assert_eq!(
            stack.blobs.packs.fence_stats().0,
            1,
            "one fence for the mixed batch"
        );
        shutdown(stack);
    }

    #[tokio::test]
    async fn cancelling_batch_staging_cleans_all_private_files() {
        let stack = bracket_stack();
        let mut wire = Vec::new();
        let payload = vec![9; 128 * 1024];
        wire.extend_from_slice(blake3::hash(&payload).as_bytes());
        wire.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        wire.extend_from_slice(&payload);
        let length = wire.len() as u64 + 1;
        let body = Body::from_stream(
            futures_util::stream::once(
                async move { Ok::<_, io::Error>(axum::body::Bytes::from(wire)) },
            )
            .chain(futures_util::stream::pending()),
        );
        let blobs = stack.blobs.clone();
        let mut receive = Box::pin(blobs.stage_batch(length, body));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(250), &mut receive)
                .await
                .is_err()
        );
        assert!(stack.dir.bodies.has_upload_reservations());
        drop(receive);
        assert!(!stack.dir.bodies.has_upload_reservations());
        assert_eq!(stack.blobs.stats().unwrap(), (0, 0));
        assert_eq!(fs::read_dir(stack.dir.root.join("tmp")).unwrap().count(), 0);
        drop(blobs);
        tokio::task::spawn_blocking(move || shutdown(stack))
            .await
            .unwrap();
    }

    // ---- GC in-flight writer bracket (storage gate M04): forced real
    // install/damage interleavings against the real GC engine, sharing one
    // epoch and one bracket exactly as lib.rs wires the server.

    /// Full stack with one shared mutation epoch and one shared writer
    /// bracket, mirroring the server wiring.
    struct BracketStack {
        root: tempfile::TempDir,
        dir: Arc<Directory>,
        epoch: Arc<crate::gc::Epoch>,
        writers: Arc<crate::gc::Writers>,
        blobs: Arc<Blobs>,
        gc: crate::gc::Gc,
        closed: crate::db::Closed,
    }

    fn bracket_stack() -> BracketStack {
        bracket_stack_in(tempfile::tempdir().unwrap())
    }

    /// The same stack over a directory a previous stack already used, the
    /// way a process restarts over its data root.
    fn bracket_stack_in(root: tempfile::TempDir) -> BracketStack {
        let (dir, _) = Directory::open(root.path()).unwrap();
        let epoch = Arc::new(crate::gc::Epoch::default());
        let writers = Arc::new(crate::gc::Writers::default());
        let (index, journal) = crate::store::start(&dir).unwrap();
        let (db, closed) = crate::db::Db::open(dir.clone(), journal, epoch.clone()).unwrap();
        let blobs = Blobs::new(dir.clone(), db.clone(), index, writers.clone()).unwrap();
        let gc = crate::gc::Gc::open(
            true,
            false,
            true,
            epoch.clone(),
            writers.clone(),
            Some(dir.root.join("gc")),
        )
        .unwrap();
        BracketStack {
            root,
            dir,
            epoch,
            writers,
            blobs,
            gc,
            closed,
        }
    }

    fn snapshot(stack: &BracketStack) -> crate::gc::CheckedSnapshot {
        crate::gc::CheckedSnapshot {
            head: 0,
            vault_etag: "cd".repeat(32),
            epoch: stack.epoch.get(),
            prefix: None,
        }
    }

    fn capture_plan(
        stack: &BracketStack,
        request: &str,
    ) -> std::result::Result<String, crate::gc::GcFault> {
        match stack.gc.create_plan(
            crate::gc::CreatePlan {
                request_id: request.to_owned(),
                head: 0,
                vault_etag: "cd".repeat(32),
                coverage: crate::gc::Coverage::CurrentOnly,
            },
            snapshot(stack),
        ) {
            Ok(crate::gc::CreateOutcome::Created(s) | crate::gc::CreateOutcome::Reused(s)) => {
                Ok(s.plan)
            }
            Err(e) => Err(e),
        }
    }

    /// Runs the real preflight, blocking seal stage and freeze against the
    /// plan's durable sidecars with zero marks, using only the crate API the
    /// HTTP handler uses.
    fn seal_zero_marks(
        stack: &BracketStack,
        plan: &str,
    ) -> std::result::Result<(crate::gc::PlanStatus, String), crate::gc::GcFault> {
        let intent = match stack
            .gc
            .verify_seal(plan, 0, 0, empty_digest(), &snapshot(stack))?
        {
            crate::gc::SealStage::Replayed(s, e) => return Ok((s, e)),
            crate::gc::SealStage::Ready(intent) => intent,
        };
        let plan_dir = stack.gc.seal_plan_dir(&intent.plan)?;
        let blobs_root = stack.dir.root.join("blobs");
        let build = crate::gc::build_seal(
            &plan_dir,
            &blobs_root,
            &intent,
            stack.gc.scratch_cap(),
            stack.gc.mem_records(),
        )?;
        stack.gc.commit_seal(&intent, build, &snapshot(stack))
    }

    fn empty_digest() -> [u8; 32] {
        *blake3::hash(&[][..]).as_bytes()
    }

    /// Drops the stack so the journal worker sees a closed channel, then
    /// waits for its shutdown acknowledgement. Returns the directory, so a
    /// test can reopen it.
    fn shutdown(stack: BracketStack) -> tempfile::TempDir {
        let BracketStack {
            root,
            blobs,
            gc,
            closed,
            ..
        } = stack;
        drop(blobs);
        drop(gc);
        closed.blocking_recv().unwrap();
        root
    }

    /// Stages one upload exactly like `put` does (tmp inode kept alive by a
    /// hard link), for a test that runs the real `install` its own way.
    fn stage_like_put(stack: &BracketStack, content: &[u8]) -> (TempPath, Id, u64) {
        let id = *blake3::hash(content).as_bytes();
        let length = content.len() as u64;
        // Staging inode: keep the payload alive via a hard link, then close
        // the original name — exactly the put() discipline.
        let (mut file, original) = stack.blobs.dir.temp_file().unwrap().into_parts();
        let path = original.with_extension("upload");
        fs::hard_link(&original, &path).unwrap();
        original.close().unwrap();
        file.write_all(content).unwrap();
        file.sync_all().unwrap();
        drop(file);
        (TempPath::try_from_path(path).unwrap(), id, length)
    }

    /// The real `install` for a staged upload on a thread of its own, which
    /// reports `created` through the channel: a test can time the reply
    /// against something it holds mid-flight.
    fn install_reported(
        stack: &BracketStack,
        staged: (TempPath, Id, u64),
    ) -> std::sync::mpsc::Receiver<bool> {
        let (tmp, id, length) = staged;
        let blobs = stack.blobs.clone();
        let (done, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let created = blobs
                .install(tmp, id, length, crate::auth::Identity::legacy(0))
                .unwrap();
            done.send(created).ok();
        });
        rx
    }

    /// Runs the real `install` on its own thread, holding the turn mid-flight
    /// at `stage` until the test releases it. Returns the join handle, a
    /// receiver signalling the turn is mid-flight, and the release sender.
    fn install_on_thread(
        stack: &BracketStack,
        content: Vec<u8>,
        stage: &'static str,
    ) -> (
        std::thread::JoinHandle<bool>,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (tmp, id, length) = stage_like_put(stack, &content);
        let blobs = stack.blobs.clone();
        let (entered, entered_rx) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _guard = install_writer_hook(Box::new(move |reached| {
                if reached == stage {
                    entered.send(()).ok();
                    let _ = release_rx.recv();
                }
            }));
            blobs
                .install(tmp, id, length, crate::auth::Identity::legacy(0))
                .unwrap()
        });
        (handle, entered_rx, release)
    }

    #[test]
    fn a_stalled_leaf_sync_does_not_block_a_different_shard() {
        let stack = bracket_stack();
        let (a, b) = (b"first".to_vec(), b"second".to_vec());
        assert_ne!(
            blake3::hash(&a).as_bytes()[0],
            blake3::hash(&b).as_bytes()[0]
        );
        let (one, stalled, resume) = install_on_thread(&stack, a, "covering_sync");
        stalled
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        let (two, progressed, finish) = install_on_thread(&stack, b, "covering_sync");
        progressed
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        finish.send(()).unwrap();
        assert!(two.join().unwrap());
        resume.send(()).unwrap();
        assert!(one.join().unwrap());
        shutdown(stack);
    }

    #[test]
    fn standalone_pack_turn_lone_worker_does_not_collect() {
        let stack = bracket_stack();
        let _hook = install_writer_hook(Box::new(|stage| {
            assert_ne!(
                stage, "pack_turn_collect",
                "no unconditional collection wait"
            );
        }));
        let (tmp, id, len) = stage_like_put(&stack, b"lone worker");
        assert!(
            stack
                .blobs
                .install(tmp, id, len, crate::auth::Identity::legacy(0))
                .unwrap()
        );
        assert_eq!(stack.blobs.pack_workers.load(Ordering::Relaxed), 0);
        shutdown(stack);
    }

    #[test]
    fn standalone_pack_turn_late_join_collects_during_fence_and_checks_poison() {
        const WAIT: Duration = Duration::from_secs(10);
        for failure in [None, Some("fence_data"), Some("fence_index")] {
            let stack = bracket_stack();
            let bodies = [b"first", b"other", b"third"];
            let ids = bodies.map(|b| *blake3::hash(b).as_bytes());
            assert_eq!(ids.iter().map(|id| id[0]).collect::<HashSet<_>>().len(), 3);
            let mut replies = bodies.map(|body| {
                let (tmp, id, len) = stage_like_put(&stack, body);
                let version = stage_verify(&tmp, id, len).unwrap();
                let (rx, drain) = stack
                    .blobs
                    .enqueue_install(
                        tmp,
                        version,
                        id,
                        len,
                        crate::auth::Identity::legacy(0),
                        None,
                    )
                    .unwrap();
                assert!(drain);
                rx
            });
            let (prepared, preparation) = mpsc::channel();
            let (fencing, fence_started) = mpsc::channel();
            let (resume, resumed) = mpsc::channel();
            let mut resumed = Some(resumed);
            let (admitted, admission) = mpsc::channel();
            let closed = Arc::new(AtomicUsize::new(0));
            let directory_syncs = Arc::new(AtomicUsize::new(0));
            std::thread::scope(|scope| {
                for (n, id) in ids.iter().enumerate() {
                    let (prepared, admitted) = (prepared.clone(), admitted.clone());
                    let (closed, directory_syncs) = (closed.clone(), directory_syncs.clone());
                    let blobs = &stack.blobs;
                    // Only the first worker is allowed to drive the failing fence.
                    let fence = (n == 0).then(|| (fencing.clone(), resumed.take().unwrap()));
                    scope.spawn(move || {
                        let _writer = install_writer_hook(Box::new(move |stage| {
                            if stage == "covering_sync" {
                                let (go, wait) = mpsc::channel();
                                prepared.send((n, go)).unwrap();
                                wait.recv_timeout(WAIT).unwrap();
                            }
                            if stage == "pack_turn_waiting" || stage == "pack_turn_joined" {
                                admitted.send(stage.to_owned()).unwrap();
                            }
                            if stage == "pack_turn_closed" {
                                closed.fetch_add(1, Ordering::SeqCst);
                            }
                        }));
                        let _dir = install_sync_dir_hook(Box::new(move |_| {
                            directory_syncs.fetch_add(1, Ordering::SeqCst);
                            None
                        }));
                        let _fence = crate::packfile::install_fence_hook(Box::new(move |stage| {
                            if let Some((sender, receiver)) = &fence
                                && stage == failure.unwrap_or("fence_index")
                            {
                                sender.send(()).unwrap();
                                receiver.recv_timeout(WAIT).unwrap();
                                return failure.map(|_| Err(io::ErrorKind::StorageFull.into()));
                            }
                            None
                        }));
                        blobs.drain_shard(id[0] as usize);
                    });
                }
                let mut releases = HashMap::new();
                for _ in 0..3 {
                    let (n, go) = preparation.recv_timeout(WAIT).unwrap();
                    releases.insert(n, go);
                }
                releases.remove(&0).unwrap().send(()).unwrap();
                fence_started.recv_timeout(WAIT).unwrap();
                // Both late callers already appended/verified, but did not join
                // before admission closed. They must form ONE subsequent turn.
                releases.remove(&1).unwrap().send(()).unwrap();
                assert_eq!(admission.recv_timeout(WAIT).unwrap(), "pack_turn_waiting");
                releases.remove(&2).unwrap().send(()).unwrap();
                assert_eq!(admission.recv_timeout(WAIT).unwrap(), "pack_turn_joined");
                assert!(stack.blobs.pack_turn.try_lock().is_ok());
                assert_eq!(closed.load(Ordering::SeqCst), 1);
                for reply in &mut replies {
                    assert!(matches!(
                        reply.try_recv(),
                        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                    ));
                }
                resume.send(()).unwrap();
            });
            assert_eq!(closed.load(Ordering::SeqCst), 2);
            for (n, reply) in replies.into_iter().enumerate() {
                let result = reply.blocking_recv().unwrap();
                if failure.is_some() {
                    let expected = if n == 0 {
                        io::ErrorKind::StorageFull
                    } else {
                        io::ErrorKind::Other
                    };
                    assert!(matches!(result, Err(Error::Io(kind)) if kind == expected));
                } else {
                    assert!(result.unwrap());
                }
            }
            if failure.is_none() {
                assert_eq!(directory_syncs.load(Ordering::SeqCst), 1);
                assert_eq!(stack.blobs.packs.fence_stats().0, 1);
                assert_eq!(stack.blobs.stats().unwrap(), (3, 15));
            } else {
                assert_eq!(stack.blobs.stats().unwrap(), (0, 0));
            }
            assert_eq!(stack.writers.in_flight(), 0);
            assert_eq!(stack.blobs.pack_workers.load(Ordering::Relaxed), 0);
            let reopened = bracket_stack_in(shutdown(stack));
            for (id, body) in ids.into_iter().zip(bodies) {
                let pin = reopened.blobs.checked_pin(id).unwrap();
                if failure == Some("fence_data") {
                    assert!(pin.is_none());
                } else {
                    let (_, mut file) = pin.unwrap();
                    assert!(stored_matches(&mut file, body.len() as u64, &id).unwrap());
                }
            }
            shutdown(reopened);
        }
    }

    #[test]
    fn standalone_pack_turn_open_during_batch_poison_cannot_ack() {
        const WAIT: Duration = Duration::from_secs(10);
        for failure in ["fence_data", "fence_index"] {
            let stack = bracket_stack();
            let standalone = b"first";
            let batch_body = b"other".to_vec();
            assert_ne!(
                blake3::hash(standalone).as_bytes()[0],
                blake3::hash(&batch_body).as_bytes()[0]
            );
            let staged = stage_counting(&stack, &[batch_body], &Arc::new(AtomicUsize::new(0)));
            let (tmp, id, len) = stage_like_put(&stack, standalone);
            let (opened, open) = mpsc::channel();
            let (release, released) = mpsc::channel();
            std::thread::scope(|scope| {
                let blobs = &stack.blobs;
                let worker = scope.spawn(move || {
                    let _hook = install_writer_hook(Box::new(move |stage| {
                        if stage == "pack_turn_open" {
                            opened.send(()).unwrap();
                            released.recv_timeout(WAIT).unwrap();
                        }
                    }));
                    blobs.install(tmp, id, len, crate::auth::Identity::legacy(0))
                });
                open.recv_timeout(WAIT).unwrap();
                let _hook = crate::packfile::install_fence_hook(Box::new(move |stage| {
                    (stage == failure).then(|| Err(io::ErrorKind::StorageFull.into()))
                }));
                let batch = blobs.commit_batch(staged, crate::auth::Identity::legacy(0));
                assert!(matches!(batch, Err(Error::Io(io::ErrorKind::StorageFull))));
                assert!(!worker.is_finished());
                release.send(()).unwrap();
                assert!(matches!(
                    worker.join().unwrap(),
                    Err(Error::Io(io::ErrorKind::Other))
                ));
            });
            assert_eq!(stack.blobs.stats().unwrap(), (0, 0));
            assert_eq!(stack.writers.in_flight(), 0);
            assert!(!stack.dir.bodies.has_upload_reservations());
            let reopened = bracket_stack_in(shutdown(stack));
            for body in [b"first", b"other"] {
                let id = *blake3::hash(body).as_bytes();
                let pin = reopened.blobs.checked_pin(id).unwrap();
                if failure == "fence_data" {
                    assert!(pin.is_none());
                } else {
                    let (_, mut file) = pin.unwrap();
                    assert!(stored_matches(&mut file, body.len() as u64, &id).unwrap());
                }
                let (tmp, _, len) = stage_like_put(&reopened, body);
                assert_eq!(
                    reopened
                        .blobs
                        .install(tmp, id, len, crate::auth::Identity::legacy(0))
                        .unwrap(),
                    failure == "fence_data"
                );
            }
            shutdown(reopened);
        }
    }

    #[test]
    fn standalone_pack_turn_shares_fence_and_settles_cancelled_reply_on_reopen() {
        const WAIT: Duration = Duration::from_secs(10);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let bodies = [b"first", b"other", b"third"];
        let ids = bodies.map(|body| *blake3::hash(body).as_bytes());
        assert_eq!(ids.iter().map(|id| id[0]).collect::<HashSet<_>>().len(), 3);

        for (failure, rotate) in [
            (None, false),
            (Some("fence_data"), false),
            (Some("fence_index"), false),
            (None, true),
            (Some("fence_index"), true),
        ] {
            let stack = bracket_stack();
            let mut replies = bodies.map(|body| {
                let (tmp, id, length) = stage_like_put(&stack, body);
                let reservation = runtime
                    .block_on(stack.blobs.reserve_upload(crate::space::UploadBudget {
                        body: length,
                        stages: 1,
                        loose: 0,
                        records: 1,
                        pack_payload: length,
                    }))
                    .unwrap();
                let version = stage_verify(&tmp, id, length).unwrap();
                let (rx, drain) = stack
                    .blobs
                    .enqueue_install(
                        tmp,
                        version,
                        id,
                        length,
                        crate::auth::Identity::legacy(0),
                        Some(reservation),
                    )
                    .unwrap();
                assert!(drain);
                rx
            });
            let (open, opened) = mpsc::channel();
            let (join, joined) = mpsc::channel();
            let (close, closed) = mpsc::channel();
            let (fence, fencing) = mpsc::channel();
            let (resume, resumed) = mpsc::channel();
            let blobs = &*stack.blobs;
            std::thread::scope(|scope| {
                scope.spawn(move || {
                    let _writer = install_writer_hook(Box::new(move |stage| {
                        if stage == "pack_turn_open" {
                            open.send(()).unwrap();
                            closed.recv_timeout(WAIT).unwrap();
                        }
                    }));
                    let _fence = crate::packfile::install_fence_hook(Box::new(move |stage| {
                        if stage != failure.unwrap_or("fence_index") {
                            return None;
                        }
                        fence.send(()).unwrap();
                        resumed.recv_timeout(WAIT).unwrap();
                        failure.map(|_| Err(io::ErrorKind::StorageFull.into()))
                    }));
                    blobs.drain_shard(ids[0][0] as usize);
                });
                opened.recv_timeout(WAIT).unwrap();
                for id in &ids[1..] {
                    if rotate {
                        blobs.packs.force_rotation();
                    }
                    let join = join.clone();
                    scope.spawn(move || {
                        let _writer = install_writer_hook(Box::new(move |stage| {
                            if stage == "pack_turn_joined" {
                                join.send(()).unwrap();
                            }
                        }));
                        blobs.drain_shard(id[0] as usize);
                    });
                    joined.recv_timeout(WAIT).unwrap();
                }
                close.send(()).unwrap();
                fencing.recv_timeout(WAIT).unwrap();
                for rx in &mut replies {
                    assert!(matches!(
                        rx.try_recv(),
                        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                    ));
                }
                let [leader, follower, cancelled] = replies;
                drop(cancelled); // the request future owns only this receiver after enqueue
                assert_eq!(stack.writers.in_flight(), 3);
                assert!(stack.dir.bodies.has_upload_reservations());
                for id in ids {
                    assert!(blobs.shards[id[0] as usize].index.try_read().is_err());
                }
                resume.send(()).unwrap();
                for rx in [leader, follower] {
                    let result = runtime
                        .block_on(async { tokio::time::timeout(WAIT, rx).await })
                        .unwrap()
                        .unwrap();
                    if failure.is_some() {
                        assert!(matches!(result, Err(Error::Io(io::ErrorKind::StorageFull))));
                    } else {
                        assert!(result.unwrap());
                    }
                }
            });
            assert_eq!(stack.writers.in_flight(), 0);
            assert!(!stack.dir.bodies.has_upload_reservations());
            assert_eq!(fs::read_dir(stack.dir.root.join("tmp")).unwrap().count(), 0);
            if failure.is_some() {
                assert_eq!(blobs.stats().unwrap(), (0, 0));
            } else {
                let (fences, segments, boundaries, rewrites, appends, _) =
                    blobs.packs.fence_stats();
                assert_eq!(
                    (fences, segments, boundaries, rewrites + appends),
                    (1, if rotate { 3 } else { 1 }, 1, 1)
                );
                assert_eq!(blobs.stats().unwrap(), (3, 15));
            }
            let reopened = bracket_stack_in(shutdown(stack));
            for (id, body) in ids.into_iter().zip(bodies) {
                let blob = reopened.blobs.checked_pin(id).unwrap();
                if failure == Some("fence_data") {
                    assert!(blob.is_none());
                } else {
                    let (_, mut file) = blob.unwrap();
                    assert!(stored_matches(&mut file, body.len() as u64, &id).unwrap());
                }
                let (tmp, _, len) = stage_like_put(&reopened, body);
                let created = reopened
                    .blobs
                    .install(tmp, id, len, crate::auth::Identity::legacy(0))
                    .unwrap();
                assert_eq!(created, failure == Some("fence_data"));
            }
            shutdown(reopened);
        }
    }

    // Birthday search for distinct, valid payloads in the very same aa/bb.
    fn same_leaf() -> [[u8; 4]; 2] {
        let mut seen = HashMap::new();
        for n in 0..=65536u32 {
            let body = n.to_le_bytes();
            let [a, b, ..] = *blake3::hash(&body).as_bytes();
            if let Some(other) = seen.insert((a, b), body) {
                return [other, body];
            }
        }
        unreachable!()
    }

    fn same_leaf_loose() -> [Vec<u8>; 2] {
        let mut seen = HashMap::new();
        for n in 0..=65536u32 {
            let mut body = vec![0u8; crate::packfile::MICRO_BLOB as usize];
            body[..4].copy_from_slice(&n.to_le_bytes());
            let [a, b, ..] = *blake3::hash(&body).as_bytes();
            if let Some(other) = seen.insert((a, b), body) {
                return [other, seen.get(&(a, b)).unwrap().clone()];
            }
        }
        unreachable!()
    }

    #[test]
    fn loose_root_cohort_caps_admission_without_closing_its_successor() {
        let mut fences = LooseFences {
            open: None,
            roots: std::array::from_fn(|_| None),
            shards: std::array::from_fn(|_| None),
        };
        let full = fences.admit();
        for _ in 1..LOOSE_ROOT_COHORT {
            assert!(Arc::ptr_eq(&full, &fences.admit()));
        }
        let next = fences.admit();
        assert!(!Arc::ptr_eq(&full, &next));
        fences.close(&full);
        assert!(Arc::ptr_eq(&next, &fences.admit()));
        fences.close(&next);
        assert!(!Arc::ptr_eq(&next, &fences.admit()));
    }

    #[test]
    fn loose_root_receipt_covers_only_the_unchanged_shard_entry() {
        let stack = bracket_stack();
        let bodies = same_leaf_loose();
        let id = *blake3::hash(&bodies[0]).as_bytes();
        let path = stack.blobs.path(&id);
        let leaf = path.parent().unwrap();
        let aa = leaf.parent().unwrap();
        let root = aa.parent().unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let fail_root = Arc::new(AtomicBool::new(false));
        let hook = install_sync_dir_hook(Box::new({
            let (calls, fail_root, root) = (calls.clone(), fail_root.clone(), root.to_owned());
            move |path| {
                calls.lock().unwrap().push(path.to_owned());
                if path == root && fail_root.load(Ordering::Relaxed) {
                    return Some(Err(io::ErrorKind::StorageFull.into()));
                }
                None
            }
        }));
        let put = |body: &[u8]| {
            let (tmp, id, len) = stage_like_put(&stack, body);
            stack
                .blobs
                .install(tmp, id, len, crate::auth::Identity::legacy(0))
        };
        assert!(put(&bodies[0]).unwrap());
        assert_eq!(*calls.lock().unwrap(), [aa, root, leaf]);
        calls.lock().unwrap().clear();
        assert!(put(&bodies[1]).unwrap());
        assert_eq!(
            *calls.lock().unwrap(),
            [leaf],
            "neither ancestor fence is cached for a changed entry; the leaf fence never is"
        );

        // Replace the shard with a different inode at the same path. The
        // old receipt must not cover the replacement, even on retry.
        fs::rename(aa, stack.dir.root.join("old-shard")).unwrap();
        fs::create_dir(aa).unwrap();
        calls.lock().unwrap().clear();
        fail_root.store(true, Ordering::Relaxed);
        for _ in 0..2 {
            assert!(matches!(
                put(&bodies[0]),
                Err(Error::Io(io::ErrorKind::StorageFull))
            ));
            assert!(!path.exists());
        }
        assert_eq!(*calls.lock().unwrap(), [aa, root, aa, root]);
        calls.lock().unwrap().clear();
        fail_root.store(false, Ordering::Relaxed);
        assert!(
            put(&bodies[0]).unwrap(),
            "previous failure left the blob absent"
        );
        assert_eq!(*calls.lock().unwrap(), [aa, root, leaf]);
        assert!(
            !put(&bodies[0]).unwrap(),
            "an intact retry stays idempotent"
        );
        assert_eq!(fs::read(&path).unwrap(), bodies[0]);

        drop(hook);
        let reopened = bracket_stack_in(shutdown(stack));
        calls.lock().unwrap().clear();
        let count = calls.clone();
        let _hook = install_sync_dir_hook(Box::new(move |path| {
            count.lock().unwrap().push(path.to_owned());
            None
        }));
        let (tmp, id, len) = stage_like_put(&reopened, &bodies[0]);
        assert!(
            !reopened
                .blobs
                .install(tmp, id, len, crate::auth::Identity::legacy(0))
                .unwrap()
        );
        assert_eq!(
            *calls.lock().unwrap(),
            [aa, root, leaf],
            "no receipt survives reopening"
        );
        shutdown(reopened);
    }

    #[test]
    fn loose_root_fence_only_covers_admitted_shards_and_shares_failure() {
        loose_root_cohort_with_failure(true);
        loose_root_cohort_with_failure(false);
    }

    /// A loose body whose id shares the shard byte `a` and whose leaf byte
    /// is none of `exclude`. The shard lock makes `aa/` the unit the receipt
    /// covers, so a sibling leaf is the case the root receipt never had.
    fn same_shard_other_leaf(a: u8, exclude: &[u8]) -> Vec<u8> {
        for n in 0..=65536u32 {
            let mut body = vec![0u8; crate::packfile::MICRO_BLOB as usize];
            body[..4].copy_from_slice(&n.to_le_bytes());
            let hashed = blake3::hash(&body);
            let id = hashed.as_bytes();
            if id[0] == a && !exclude.contains(&id[1]) {
                return body;
            }
        }
        unreachable!()
    }

    #[test]
    fn loose_shard_receipt_skips_the_aa_fence_only_for_an_existing_leaf() {
        let stack = bracket_stack();
        let pair = same_leaf_loose();
        let [a, b, ..] = *blake3::hash(&pair[0]).as_bytes();
        let sibling = same_shard_other_leaf(a, &[b]);
        let fourth = same_shard_other_leaf(a, &[b, blake3::hash(&sibling).as_bytes()[1]]);
        let ids =
            [&pair[0], &pair[1], &sibling, &fourth].map(|body| *blake3::hash(body).as_bytes());
        assert_eq!(ids.iter().map(|id| id[0]).collect::<HashSet<_>>().len(), 1);
        let paths: Vec<_> = ids.iter().map(|id| stack.blobs.path(id)).collect();
        let leaves: Vec<_> = paths.iter().map(|p| p.parent().unwrap()).collect();
        assert_eq!(leaves[0], leaves[1]);
        assert_ne!(leaves[0], leaves[2]);
        assert_ne!(leaves[2], leaves[3]);
        let (leaf, sibling_leaf, fourth_leaf) = (leaves[0], leaves[2], leaves[3]);
        let aa = leaves[0].parent().unwrap();
        let root = aa.parent().unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let fail_aa = Arc::new(AtomicBool::new(false));
        let hook = install_sync_dir_hook(Box::new({
            let (calls, fail_aa, aa) = (calls.clone(), fail_aa.clone(), aa.to_path_buf());
            move |path| {
                calls.lock().unwrap().push(path.to_owned());
                if path == aa && fail_aa.load(Ordering::Relaxed) {
                    return Some(Err(io::ErrorKind::StorageFull.into()));
                }
                None
            }
        }));
        let put = |body: &[u8]| {
            let (tmp, id, len) = stage_like_put(&stack, body);
            stack
                .blobs
                .install(tmp, id, len, crate::auth::Identity::legacy(0))
        };
        // A fresh leaf pays both ancestor fences.
        assert!(put(&pair[0]).unwrap());
        assert_eq!(*calls.lock().unwrap(), [aa, root, leaf]);
        // The same leaf again: the root and `aa/` entries are unchanged and
        // already durable; only the leaf fence remains.
        calls.lock().unwrap().clear();
        assert!(put(&pair[1]).unwrap());
        assert_eq!(*calls.lock().unwrap(), [leaf]);
        // A new sibling leaf under the same `aa/` changed `aa/`: fenced
        // again, while the root receipt still covers `aa`'s own entry.
        calls.lock().unwrap().clear();
        assert!(put(&sibling).unwrap());
        assert_eq!(*calls.lock().unwrap(), [aa, sibling_leaf]);
        // The refreshed receipt covers the existing sibling leaf as well.
        calls.lock().unwrap().clear();
        assert!(!put(&pair[0]).unwrap(), "intact retry stays idempotent");
        assert_eq!(*calls.lock().unwrap(), [leaf]);
        // Any other change in `aa/` invalidates the receipt, even one that
        // leaves no entry behind.
        calls.lock().unwrap().clear();
        let stray = aa.join("not-a-shard");
        fs::create_dir(&stray).unwrap();
        fs::remove_dir(&stray).unwrap();
        assert!(!put(&pair[0]).unwrap());
        assert_eq!(*calls.lock().unwrap(), [aa, leaf]);
        calls.lock().unwrap().clear();
        assert!(!put(&pair[0]).unwrap());
        assert_eq!(
            *calls.lock().unwrap(),
            [leaf],
            "the refreshed receipt is reused"
        );
        // A failed `aa/` fence leaves no receipt and the blob absent; the
        // retry fences again before installing.
        fail_aa.store(true, Ordering::Relaxed);
        for _ in 0..2 {
            calls.lock().unwrap().clear();
            assert!(matches!(
                put(&fourth),
                Err(Error::Io(io::ErrorKind::StorageFull))
            ));
            assert!(!paths[3].exists());
            // The failed `aa/` fence ends preparation before any leaf fence.
            assert_eq!(*calls.lock().unwrap(), [aa]);
        }
        fail_aa.store(false, Ordering::Relaxed);
        calls.lock().unwrap().clear();
        assert!(put(&fourth).unwrap());
        assert_eq!(*calls.lock().unwrap(), [aa, fourth_leaf]);
        assert_eq!(fs::read(&paths[3]).unwrap(), fourth);
        drop(hook);
        // Nothing survives a restart: the first PUT into the shard pays
        // both ancestor fences again.
        let reopened = bracket_stack_in(shutdown(stack));
        let count = calls.clone();
        let _hook = install_sync_dir_hook(Box::new(move |path| {
            count.lock().unwrap().push(path.to_owned());
            None
        }));
        let (aa, root, leaf) = (aa.to_path_buf(), root.to_path_buf(), leaf.to_path_buf());
        let put = |body: &[u8]| {
            let (tmp, id, len) = stage_like_put(&reopened, body);
            reopened
                .blobs
                .install(tmp, id, len, crate::auth::Identity::legacy(0))
        };
        calls.lock().unwrap().clear();
        assert!(!put(&pair[0]).unwrap());
        assert_eq!(
            *calls.lock().unwrap(),
            [aa, root, leaf],
            "no receipt survives reopening"
        );
        shutdown(reopened);
    }

    #[test]
    fn loose_shard_receipt_is_not_created_by_a_failed_root_turn() {
        let stack = bracket_stack();
        let bodies = same_leaf_loose();
        let id = *blake3::hash(&bodies[0]).as_bytes();
        let path = stack.blobs.path(&id);
        let leaf = path.parent().unwrap();
        let aa = leaf.parent().unwrap();
        let root = aa.parent().unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let fail_root = Arc::new(AtomicBool::new(false));
        let _hook = install_sync_dir_hook(Box::new({
            let (calls, fail_root, root) = (calls.clone(), fail_root.clone(), root.to_path_buf());
            move |path| {
                calls.lock().unwrap().push(path.to_owned());
                if path == root && fail_root.load(Ordering::Relaxed) {
                    return Some(Err(io::ErrorKind::StorageFull.into()));
                }
                None
            }
        }));
        let put = |body: &[u8]| {
            let (tmp, id, len) = stage_like_put(&stack, body);
            stack
                .blobs
                .install(tmp, id, len, crate::auth::Identity::legacy(0))
        };
        // The `aa/` sync succeeds, but the turn's root fence fails: the
        // preparation as a whole failed, so neither directory gets a
        // receipt and the retry fences both again.
        fail_root.store(true, Ordering::Relaxed);
        for _ in 0..2 {
            calls.lock().unwrap().clear();
            assert!(matches!(
                put(&bodies[0]),
                Err(Error::Io(io::ErrorKind::StorageFull))
            ));
            assert!(!path.exists());
            assert_eq!(*calls.lock().unwrap(), [aa, root]);
        }
        fail_root.store(false, Ordering::Relaxed);
        calls.lock().unwrap().clear();
        assert!(put(&bodies[0]).unwrap());
        assert_eq!(*calls.lock().unwrap(), [aa, root, leaf]);
        calls.lock().unwrap().clear();
        assert!(!put(&bodies[0]).unwrap(), "intact retry stays idempotent");
        assert_eq!(*calls.lock().unwrap(), [leaf]);
        assert_eq!(fs::read(&path).unwrap(), bodies[0]);
        shutdown(stack);
    }

    fn loose_root_cohort_with_failure(fail_root: bool) {
        use std::time::Duration;
        let timeout = Duration::from_secs(5);
        let stack = bracket_stack();
        let bodies = [1, 2, 3].map(|b| vec![b; 64 * 1024]);
        let ids = bodies.each_ref().map(|b| *blake3::hash(b).as_bytes());
        assert_eq!(ids.iter().map(|id| id[0]).collect::<HashSet<_>>().len(), 3);
        let root = stack.dir.root.join("blobs");
        let (at, events) = mpsc::channel();
        let (done, results) = mpsc::channel();
        let launch = |n: usize| {
            let (tmp, id, length) = stage_like_put(&stack, bodies[n].as_slice());
            let blobs = stack.blobs.clone();
            let (at, joined, done, root) = (at.clone(), at.clone(), done.clone(), root.clone());
            let (release, wait) = mpsc::channel();
            let (close, collect) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                let _writer = install_writer_hook(Box::new(move |stage| {
                    if n != 0 && stage == "loose_root_admitted" {
                        joined.send((n, stage.to_owned())).unwrap();
                        collect.recv_timeout(timeout).unwrap();
                    }
                }));
                let _sync = install_sync_dir_hook(Box::new(move |path| {
                    if path == root {
                        at.send((n, "root sync".to_owned())).unwrap();
                        wait.recv_timeout(timeout).unwrap();
                        if n == 1 && fail_root {
                            return Some(Err(io::ErrorKind::StorageFull.into()));
                        }
                    }
                    None
                }));
                let result = blobs.install(tmp, id, length, crate::auth::Identity::legacy(0));
                done.send((n, result)).unwrap();
            });
            (worker, release, close)
        };
        let expect = |n, event: &str| {
            assert_eq!(events.recv_timeout(timeout).unwrap(), (n, event.to_owned()));
        };
        let (a, release_a, _) = launch(0);
        expect(0, "root sync");
        let (b, release_b, close_b) = launch(1);
        expect(1, "loose_root_admitted");
        let (c, _release_c, close_c) = launch(2);
        expect(2, "loose_root_admitted");
        if !fail_root {
            // Failure of the leader's individual leaf must not strand its follower.
            let aa = stack.blobs.path(&ids[1]);
            fs::remove_dir(aa.parent().unwrap().parent().unwrap()).unwrap();
        }
        close_b.send(()).unwrap();
        // The new cohort can reach its sync without waiting for the old one.
        expect(1, "root sync");
        close_c.send(()).unwrap();
        assert!(results.try_recv().is_err());
        release_b.send(()).unwrap();
        for _ in 0..2 {
            let (n, result) = results.recv_timeout(timeout).unwrap();
            assert!(n == 1 || n == 2);
            if fail_root {
                assert!(matches!(result, Err(Error::Io(io::ErrorKind::StorageFull))));
                assert!(!stack.blobs.path(&ids[n]).exists());
            } else if n == 1 {
                assert!(matches!(result, Err(Error::Io(io::ErrorKind::NotFound))));
                assert!(!stack.blobs.path(&ids[n]).exists());
            } else {
                assert!(result.unwrap());
                assert_eq!(fs::read(stack.blobs.path(&ids[n])).unwrap(), bodies[n]);
            }
        }
        release_a.send(()).unwrap();
        let (n, result) = results.recv_timeout(timeout).unwrap();
        assert_eq!(n, 0);
        assert!(result.unwrap());
        for worker in [a, b, c] {
            worker.join().unwrap();
        }
        let visible = if fail_root { 1 } else { 2 };
        assert_eq!(
            stack.blobs.stats().unwrap(),
            (visible, visible as u64 * 64 * 1024)
        );
        for n in if fail_root { 1..=2 } else { 1..=1 } {
            // Retrying must sync the parent, even if the name already exists.
            let (tmp, id, len) = stage_like_put(&stack, &bodies[n]);
            let syncs = Arc::new(AtomicUsize::new(0));
            let count = syncs.clone();
            let root = root.clone();
            let _sync = install_sync_dir_hook(Box::new(move |path| {
                if path == root {
                    count.fetch_add(1, Ordering::Relaxed);
                }
                None
            }));
            assert!(
                stack
                    .blobs
                    .install(tmp, id, len, crate::auth::Identity::legacy(0))
                    .unwrap()
            );
            assert_eq!(syncs.load(Ordering::Relaxed), 1);
            assert_eq!(fs::read(stack.blobs.path(&id)).unwrap(), bodies[n]);
        }
        shutdown(stack);
    }

    #[test]
    fn same_leaf_batch_requires_one_successful_covering_sync() {
        use std::{sync::Barrier, time::Duration};
        let timeout = Duration::from_secs(10);
        for fail in [false, true] {
            let stack = bracket_stack();
            let bodies = same_leaf_loose();
            let paths = bodies
                .iter()
                .map(|b| stack.blobs.path(blake3::hash(b).as_bytes()))
                .collect::<Vec<_>>();
            let leaf = paths[0].parent().unwrap();
            let queued = Arc::new(Barrier::new(2));
            let (sync, sync_rx) = mpsc::channel();
            let (done, done_rx) = mpsc::channel();
            std::thread::scope(|scope| {
                for body in bodies.clone() {
                    let blobs = &stack.blobs;
                    let (queued, sync, done) = (queued.clone(), sync.clone(), done.clone());
                    scope.spawn(move || {
                        let _hook = install_writer_hook(Box::new(move |stage| match stage {
                            "queued" => {
                                queued.wait();
                            }
                            "covering_sync" => {
                                let (release, wait) = mpsc::channel();
                                sync.send(release).unwrap();
                                wait.recv_timeout(timeout).unwrap();
                            }
                            _ => (),
                        }));
                        let mut tmp = blobs.dir.temp_file().unwrap();
                        tmp.write_all(&body).unwrap();
                        tmp.as_file().sync_all().unwrap();
                        done.send(blobs.install(
                            tmp.into_temp_path(),
                            *blake3::hash(&body).as_bytes(),
                            body.len() as u64,
                            crate::auth::Identity::legacy(0),
                        ))
                        .unwrap();
                    });
                }
                let release = sync_rx.recv_timeout(timeout).unwrap();
                assert!(paths.iter().all(|p| p.is_file()));
                assert!(done_rx.try_recv().is_err());
                assert_eq!(stack.writers.in_flight(), 2);
                if fail {
                    fs::rename(leaf, leaf.with_extension("aside")).unwrap();
                }
                release.send(()).unwrap();
                for _ in 0..2 {
                    let result = done_rx.recv_timeout(timeout).unwrap();
                    if fail {
                        assert!(matches!(result, Err(Error::Io(io::ErrorKind::NotFound))));
                    } else {
                        assert!(result.unwrap());
                    }
                }
            });
            assert!(sync_rx.try_recv().is_err());
            if fail {
                assert_eq!(stack.blobs.stats().unwrap(), (0, 0));
                fs::rename(leaf.with_extension("aside"), leaf).unwrap();
                // Both canonical names survived but neither was published. On a
                // collision the stored inode must be hashed, even at equal length.
                fs::write(&paths[0], vec![0xff; crate::packfile::MICRO_BLOB as usize]).unwrap();
                for (body, path) in bodies.into_iter().zip(paths) {
                    let (retry, _, _) = install_on_thread(&stack, body.to_vec(), "unused");
                    assert!(!retry.join().unwrap());
                    assert_eq!(fs::read(path).unwrap(), body);
                }
            }
            assert_eq!(
                stack.blobs.stats().unwrap(),
                (2, 2 * crate::packfile::MICRO_BLOB)
            );
            shutdown(stack);
        }
    }

    /// M04, publish side: the real publication turn is held mid-flight
    /// (bracket entered, epoch not yet bumped) while GC capture, seal
    /// preflight and freeze run. The freeze is the gate-7 hole: every
    /// snapshot value still matches at both ends, and only the bracket
    /// refuses it.
    #[test]
    fn gc_bracket_refuses_capture_and_freeze_while_a_publish_is_in_flight() {
        let stack = bracket_stack();
        // Quiescent capture + preflight + real scan, then hold the writer.
        let plan = capture_plan(&stack, "ab".repeat(16).as_str()).unwrap();
        let snap = snapshot(&stack);
        let intent = match stack
            .gc
            .verify_seal(&plan, 0, 0, empty_digest(), &snap)
            .unwrap()
        {
            crate::gc::SealStage::Ready(intent) => intent,
            crate::gc::SealStage::Replayed(..) => unreachable!("collecting plan"),
        };
        let plan_dir = stack.gc.seal_plan_dir(&intent.plan).unwrap();
        let build = crate::gc::build_seal(
            &plan_dir,
            &stack.dir.root.join("blobs"),
            &intent,
            stack.gc.scratch_cap(),
            stack.gc.mem_records(),
        )
        .unwrap();
        let (writer, entered, release) =
            install_on_thread(&stack, vec![7u8; 100], "publish_entered");
        entered.recv().unwrap();
        assert_eq!(stack.writers.in_flight(), 1, "bracket held mid-flight");

        // Freeze while the publication is mid-flight: epoch, head and header
        // still match the capture, so the epoch check alone passes — the
        // bracket is what refuses, and the plan is terminal-stale.
        let err = stack.gc.commit_seal(&intent, build, &snap).unwrap_err();
        assert!(matches!(err, crate::gc::GcFault::Stale));
        let (s, _) = stack.gc.status(&plan).unwrap();
        assert_eq!(s.state, crate::gc::State::Stale);

        // Capture while the publication is mid-flight: refused (plan table
        // has only a terminal plan, so this reaches the coherence check).
        assert!(matches!(
            capture_plan(&stack, "ef".repeat(16).as_str()),
            Err(crate::gc::GcFault::SnapshotStale)
        ));

        // Release; the publication lands and completes its turn.
        release.send(()).ok();
        assert!(writer.join().unwrap(), "install published");
        assert_eq!(stack.writers.in_flight(), 0);
        assert_eq!(stack.writers.turns(), 1);

        // After quiescence a fresh capture seals cleanly against the store
        // that now contains the published blob, and its barrier includes the
        // completed turn.
        let plan2 = capture_plan(&stack, "ef".repeat(16).as_str()).unwrap();
        let (status, _) = seal_zero_marks(&stack, &plan2).unwrap();
        assert_eq!(status.state, crate::gc::State::Ready);
        shutdown(stack);
    }

    /// M04, damage side: the real damage-mark turn is held mid-flight while
    /// capture and seal preflight run; preflight refuses Busy and leaves the
    /// plan Collecting, and once the mark lands the same plan is refused
    /// terminal-stale by the epoch and turn barriers.
    #[test]
    fn gc_bracket_refuses_seal_while_a_damage_mark_is_in_flight() {
        let stack = bracket_stack();
        let plan = capture_plan(&stack, "ab".repeat(16).as_str()).unwrap();

        // A real published blob, indexed.
        let content = vec![9u8; 32];
        let id = *blake3::hash(&content).as_bytes();
        let name = hex::encode(id);
        let leaf = stack
            .dir
            .root
            .join("blobs")
            .join(&name[..2])
            .join(&name[2..4]);
        fs::create_dir_all(&leaf).unwrap();
        fs::write(leaf.join(&name), &content).unwrap();
        stack.blobs.shards[id[0] as usize]
            .index
            .write()
            .unwrap()
            .insert(id, content.len() as u64);

        // Hold a real damage turn mid-flight (bracket entered, bump pending).
        let blobs = stack.blobs.clone();
        let (entered, entered_rx) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            let _guard = install_writer_hook(Box::new(move |stage| {
                if stage == "damage_entered" {
                    entered.send(()).ok();
                    let _ = release_rx.recv();
                }
            }));
            let mut index = blobs.shards[id[0] as usize].index.write().unwrap();
            let mut finding = Finding(None);
            blobs.mark(&mut index, id, &mut finding)
        });
        entered_rx.recv().unwrap();
        assert_eq!(stack.writers.in_flight(), 1);

        // Seal preflight refuses busy and never terminalizes; capture is
        // refused while the damage turn is pending.
        assert!(matches!(
            stack
                .gc
                .verify_seal(&plan, 0, 0, empty_digest(), &snapshot(&stack)),
            Err(crate::gc::GcFault::Busy)
        ));
        assert!(matches!(
            capture_plan(&stack, "ef".repeat(16).as_str()),
            Err(crate::gc::GcFault::SnapshotStale)
        ));
        let (s, _) = stack.gc.status(&plan).unwrap();
        assert_eq!(s.state, crate::gc::State::Collecting, "busy left the plan");

        // Land the mark: the blob is renamed to its .bad mark and removed
        // from the index, the turn completes, and the previously captured
        // plan is now terminal-stale (epoch moved, turn drifted).
        release.send(()).ok();
        writer.join().unwrap().unwrap();
        assert_eq!(stack.writers.turns(), 1);
        assert!(
            stack.blobs.shards[id[0] as usize]
                .index
                .read()
                .unwrap()
                .length(&id)
                .is_none()
        );
        assert!(matches!(
            stack
                .gc
                .verify_seal(&plan, 0, 0, empty_digest(), &snapshot(&stack)),
            Err(crate::gc::GcFault::Stale)
        ));
        let (s, _) = stack.gc.status(&plan).unwrap();
        assert_eq!(s.state, crate::gc::State::Stale);

        // The strict inventory refuses while the .bad mark stands, so the
        // damaged blob is repaired through the real publication route (a
        // republish clears the mark and reindexes the content).
        let (repair, none, no_release) =
            install_on_thread(&stack, content.clone(), "no_such_stage");
        assert!(repair.join().unwrap());
        drop(none);
        drop(no_release);

        // A fresh capture after the repair seals cleanly.
        let plan2 = capture_plan(&stack, "ef".repeat(16).as_str()).unwrap();
        let (status, _) = seal_zero_marks(&stack, &plan2).unwrap();
        assert_eq!(status.state, crate::gc::State::Ready);
        shutdown(stack);
    }

    #[test]
    fn stats_waiter_on_stalled_shard_does_not_block_earlier_shard() {
        struct ReleaseOnDrop(Option<std::sync::mpsc::Sender<()>>);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }

        let stack = bracket_stack();
        let stalled_payload = vec![0x05u8; 32];
        let earlier_payload = vec![0x20u8; 32];
        let stalled_id: Id = *blake3::hash(&stalled_payload).as_bytes();
        let earlier_id: Id = *blake3::hash(&earlier_payload).as_bytes();
        assert!(earlier_id[0] < stalled_id[0]);

        let (writer, entered, release) =
            install_on_thread(&stack, stalled_payload, "covering_sync");
        let _release_guard = ReleaseOnDrop(Some(release));
        entered
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("stalled writer should reach covering_sync");

        let blobs_stats = stack.blobs.clone();
        let stalled_shard = stalled_id[0] as usize;
        let (at_stalled_tx, at_stalled_rx) = std::sync::mpsc::channel();
        let (stats_done_tx, stats_done_rx) = std::sync::mpsc::channel();
        let stats_thread = std::thread::spawn(move || {
            let _hook = install_stats_hook(Box::new(move |idx| {
                if idx == stalled_shard {
                    let _ = at_stalled_tx.send(());
                }
            }));
            let res = blobs_stats.stats();
            stats_done_tx.send(res).ok();
        });
        at_stalled_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("stats should visit earlier shard and reach stalled shard");

        // Earlier shard (already visited by stats) must still publish while stats is blocked on stalled_id[0].
        let (earlier_writer, _e2, _r2) =
            install_on_thread(&stack, earlier_payload, "no_such_stage");
        let (earlier_done_tx, earlier_done_rx) = std::sync::mpsc::channel();
        let earlier_joiner = std::thread::spawn(move || {
            let _ = earlier_done_tx.send(earlier_writer.join().unwrap());
        });
        let earlier_ok = earlier_done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("earlier shard writer should not be blocked by stats waiting on stalled shard");
        assert!(earlier_ok);
        earlier_joiner.join().unwrap();

        drop(_release_guard);
        assert!(writer.join().unwrap());
        let (count, _bytes) = stats_done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
            .unwrap();
        stats_thread.join().unwrap();
        assert!(count >= 1);
        shutdown(stack);
    }

    #[test]
    fn new_id_publication_fails_closed_if_staged_bytes_change() {
        let stack = bracket_stack();
        let payload_vec = vec![b'o'; crate::packfile::MICRO_BLOB as usize];
        let payload = payload_vec.as_slice();
        let id: Id = *blake3::hash(payload).as_bytes();
        let (mut file, tmp) = stack.blobs.dir.temp_file().unwrap().into_parts();
        std::io::Write::write_all(&mut file, payload).unwrap();
        file.sync_all().unwrap();
        drop(file);

        let _pre_tamper = stage_verify(&tmp, id, payload.len() as u64).unwrap();
        let mut f = File::options().write(true).open(&tmp).unwrap();
        std::io::Write::write_all(&mut f, b"tampered").unwrap();
        f.sync_all().unwrap();
        drop(f);
        let version = Version::from(fs::symlink_metadata(&tmp).unwrap());

        let (rx, spawn_drain) = stack
            .blobs
            .enqueue_install(
                tmp,
                version,
                id,
                payload.len() as u64,
                crate::auth::Identity::legacy(0),
                None,
            )
            .unwrap();
        if spawn_drain {
            stack.blobs.drain_shard(id[0] as usize);
        }
        let err = rx.blocking_recv().unwrap().unwrap_err();
        assert!(matches!(err, Error::Internal));
        assert!(stack.blobs.path(&id).with_extension("bad").exists());
        assert!(
            stack.blobs.shards[id[0] as usize]
                .index
                .read()
                .unwrap()
                .length(&id)
                .is_none()
        );
        shutdown(stack);
    }

    #[test]
    fn forced_queue_repeated_id_and_sibling_leaf_isolation() {
        let stack = bracket_stack();
        let mut payload_a = vec![0u8; crate::packfile::MICRO_BLOB as usize];
        payload_a[..14].copy_from_slice(b"sibling-leaf-a");
        let id_a: Id = *blake3::hash(&payload_a).as_bytes();
        let (payload_b, id_b) = (0u32..)
            .map(|i| {
                let mut p = vec![0u8; crate::packfile::MICRO_BLOB as usize];
                let tag = format!("sibling-leaf-b-{i}");
                p[..tag.len()].copy_from_slice(tag.as_bytes());
                let id: Id = *blake3::hash(&p).as_bytes();
                (p, id)
            })
            .find(|(_, id)| id[0] == id_a[0] && id[1] != id_a[1])
            .unwrap();

        let enqueue = |payload: &[u8], id: Id, stale_version: bool| {
            let (mut f, tmp) = stack.blobs.dir.temp_file().unwrap().into_parts();
            std::io::Write::write_all(&mut f, payload).unwrap();
            f.sync_all().unwrap();
            let v = Version::from(f.metadata().unwrap());
            drop(f);
            if stale_version {
                let mut f = File::options().append(true).open(&tmp).unwrap();
                std::io::Write::write_all(&mut f, b"!").unwrap();
                f.sync_all().unwrap();
            }
            stack
                .blobs
                .enqueue_install(
                    tmp,
                    v,
                    id,
                    payload.len() as u64,
                    crate::auth::Identity::legacy(0),
                    None,
                )
                .unwrap()
        };

        // Case 1: repeated ID in the same forced queue where the first installs
        // but fails its covering sync, and the second observes that settled
        // on-disk state and requires a separate successful fence.
        let leaf_a_dir = stack.blobs.path(&id_a).parent().unwrap().to_path_buf();
        let leaf_a_dir_hook = leaf_a_dir.clone();
        let a_sync_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let a_sync_calls_hook = a_sync_calls.clone();
        let _guard_a = install_sync_dir_hook(Box::new(move |path| {
            if path == leaf_a_dir_hook && a_sync_calls_hook.fetch_add(1, Ordering::AcqRel) == 0 {
                return Some(Err(io::Error::other("injected covering sync fault for a1")));
            }
            None
        }));
        let (rx_a1, spawn_a1) = enqueue(&payload_a, id_a, false);
        let (rx_a2, spawn_a2) = enqueue(&payload_a, id_a, false);
        assert!(spawn_a1 && !spawn_a2);
        stack.blobs.drain_shard(id_a[0] as usize);
        drop(_guard_a);
        assert_eq!(a_sync_calls.load(Ordering::Acquire), 2);
        assert!(matches!(
            rx_a1.blocking_recv().unwrap().unwrap_err(),
            Error::Io(io::ErrorKind::Other)
        ));
        assert!(!rx_a2.blocking_recv().unwrap().unwrap());

        // Case 2: two sibling leaves in one drained shard where one leaf's
        // covering sync fails and the sibling leaf still succeeds.
        let payload_c = b"sibling-leaf-c".to_vec();
        let id_c: Id = *blake3::hash(&payload_c).as_bytes();
        let (payload_c, id_c) = if id_c[0] == id_a[0] && id_c[1] != id_a[1] && id_c[1] != id_b[1] {
            (payload_c, id_c)
        } else {
            (0u32..)
                .map(|i| {
                    let p = format!("sibling-leaf-c-{i}").into_bytes();
                    let id: Id = *blake3::hash(&p).as_bytes();
                    (p, id)
                })
                .find(|(_, id)| id[0] == id_a[0] && id[1] != id_a[1] && id[1] != id_b[1])
                .unwrap()
        };
        let leaf_b_dir = stack.blobs.path(&id_b).parent().unwrap().to_path_buf();
        let leaf_b_dir_hook = leaf_b_dir.clone();
        let tripped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tripped_hook = tripped.clone();
        let _guard_b = install_sync_dir_hook(Box::new(move |path| {
            if path == leaf_b_dir_hook {
                tripped_hook.store(true, Ordering::Release);
                return Some(Err(io::Error::other(
                    "injected covering sync fault for leaf b",
                )));
            }
            None
        }));
        let (rx_b, spawn_b) = enqueue(&payload_b, id_b, false);
        let (rx_c, spawn_c) = enqueue(&payload_c, id_c, false);
        assert!(spawn_b && !spawn_c);
        stack.blobs.drain_shard(id_a[0] as usize);
        drop(_guard_b);
        assert!(tripped.load(Ordering::Acquire));
        assert!(matches!(
            rx_b.blocking_recv().unwrap().unwrap_err(),
            Error::Io(io::ErrorKind::Other)
        ));
        assert!(rx_c.blocking_recv().unwrap().unwrap());

        shutdown(stack);
    }

    #[test]
    fn bad_marker_cleanup_failure_returns_io_error_without_indexing() {
        let stack = bracket_stack();
        let payload = b"bad-marker-cleanup-fail";
        let id: Id = *blake3::hash(payload).as_bytes();
        let bad_path = stack.blobs.path(&id).with_extension("bad");
        fs::create_dir_all(&bad_path).unwrap();

        let (mut f, tmp) = stack.blobs.dir.temp_file().unwrap().into_parts();
        std::io::Write::write_all(&mut f, payload).unwrap();
        f.sync_all().unwrap();
        let v = Version::from(f.metadata().unwrap());
        drop(f);

        let (rx, spawn_drain) = stack
            .blobs
            .enqueue_install(
                tmp,
                v,
                id,
                payload.len() as u64,
                crate::auth::Identity::legacy(0),
                None,
            )
            .unwrap();
        if spawn_drain {
            stack.blobs.drain_shard(id[0] as usize);
        }
        assert!(matches!(
            rx.blocking_recv().unwrap().unwrap_err(),
            Error::Io(_)
        ));
        assert!(
            stack.blobs.shards[id[0] as usize]
                .index
                .read()
                .unwrap()
                .length(&id)
                .is_none()
        );
        let _ = fs::remove_dir(&bad_path);
        shutdown(stack);
    }

    #[test]
    fn acknowledged_put_no_longer_counts_as_a_draining_decision() {
        use crate::auth::{Identity, NamedPolicy, ReloadOutcome};

        let stack = bracket_stack();
        let tokens = tempfile::NamedTempFile::new().unwrap();
        let carol = "CAROL-in-process-named-bearer-qrstuvwxyz_11223344556677";
        let bob = "BOB-in-process-named-bearer-9876543210_hgfedcba-xyz";
        fs::write(
            tokens.path(),
            format!("ssync-named-tokens 1\nrevision 2\ncarol rw {carol}\n"),
        )
        .unwrap();
        let policy = NamedPolicy::load(tokens.path()).unwrap();
        let lease = Identity::named(policy.authenticate(carol.as_bytes()).unwrap());
        fs::write(
            tokens.path(),
            format!("ssync-named-tokens 1\nrevision 3\nbob ro {bob}\n"),
        )
        .unwrap();
        let reloader = policy.clone();
        // Force reload at the first point the HTTP handler can see its result,
        // before the publisher's locals go out of scope.
        let _hook = install_writer_hook(Box::new(move |stage| {
            if stage == "replied" {
                assert_eq!(
                    reloader.reload().unwrap(),
                    ReloadOutcome::Applied {
                        revision: 3,
                        draining: false
                    }
                );
            }
        }));
        let (tmp, id, length) = stage_like_put(&stack, b"photo");
        assert!(stack.blobs.install(tmp, id, length, lease.clone()).unwrap());
        assert_eq!(policy.revision(), 3);
        assert!(lease.try_enter().is_none());
        shutdown(stack);
    }

    #[test]
    fn queued_lease_revoked_before_try_enter_fails_unauthorized() {
        let stack = bracket_stack();
        let payload = b"lease-test";
        let id: Id = *blake3::hash(payload).as_bytes();
        let (mut f, tmp) = stack.blobs.dir.temp_file().unwrap().into_parts();
        std::io::Write::write_all(&mut f, payload).unwrap();
        f.sync_all().unwrap();
        let v = Version::from(f.metadata().unwrap());
        drop(f);

        let lease = crate::auth::Identity::retired_for_test();
        let (rx, spawn_drain) = stack
            .blobs
            .enqueue_install(tmp, v, id, payload.len() as u64, lease, None)
            .unwrap();
        if spawn_drain {
            stack.blobs.drain_shard(id[0] as usize);
        }
        let err = rx.blocking_recv().unwrap().unwrap_err();
        assert!(matches!(err, Error::Unauthorized));
        shutdown(stack);
    }

    /// The managed pack lifecycle, end to end through the real publication
    /// route. A PUT that supersedes a damaged packed record is the only
    /// authority that ever makes packed bytes dead; once a segment is more
    /// than 30% such bytes the fence after that PUT rewrites it. Every GC
    /// candidate in the same segment stays: a sealed plan with zero marks is
    /// "a report, never a deletion list", and v1 refuses the sweep.
    #[test]
    fn a_put_that_supersedes_packed_damage_lets_the_fence_reclaim_and_gc_candidates_never_do() {
        use std::os::unix::fs::FileExt;

        let stack = bracket_stack();
        let root = stack.dir.root.clone();
        let packs = stack.blobs.packs();
        // `true` for a new blob; a PUT that repairs a damaged copy of an
        // id the index already knows answers `false`, as an idempotent PUT.
        let publish = |bytes: Vec<u8>| {
            let (done, none, no_release) =
                install_on_thread(&stack, bytes.clone(), "no_such_stage");
            let created = done.join().unwrap();
            drop(none);
            drop(no_release);
            (created, *blake3::hash(&bytes).as_bytes())
        };
        let corrupt = |id: Id| {
            let loc = packs.location(&id).unwrap().unwrap();
            let path = root.join("packs").join(format!("{:08}.pack", loc.segment));
            let file = fs::OpenOptions::new().write(true).open(path).unwrap();
            file.write_all_at(&[0xff], loc.offset).unwrap();
            file.sync_all().unwrap();
            loc
        };
        let served = |id: Id, bytes: &[u8]| {
            let (len, mut file) = stack.blobs.checked_pin(id).unwrap().unwrap();
            assert_eq!(len as usize, bytes.len());
            let mut out = Vec::new();
            file.read_to_end(&mut out).unwrap();
            assert_eq!(out, bytes);
        };
        let framed = |n: u64| n * (40 + 1000 + 32);
        let rows = || -> Vec<(u32, u64)> {
            fs::read_to_string(root.join("packs/committed"))
                .unwrap()
                .lines()
                .skip(1)
                .take_while(|line| !line.starts_with("checksum"))
                .map(|line| {
                    let (n, end) = line.split_once(' ').unwrap();
                    (n.parse().unwrap(), end.parse().unwrap())
                })
                .collect()
        };

        // Four packed records in segment 0, each published through a fence.
        let records: Vec<Vec<u8>> = (0..4u8)
            .map(|n| {
                (0..1000u32)
                    .map(|i| (i as u8).wrapping_add(n * 7))
                    .collect()
            })
            .collect();
        let ids: Vec<Id> = records
            .iter()
            .map(|b| publish(b.clone()))
            .inspect(|(created, _)| assert!(created))
            .map(|(_, id)| id)
            .collect();
        let seg0 = root.join("packs/00000000.pack");
        let seg1 = root.join("packs/00000001.pack");
        assert_eq!(fs::metadata(&seg0).unwrap().len(), framed(4));
        assert_eq!(rows(), [(0, framed(4))]);
        assert_eq!(packs.reclaim(&stack.dir).unwrap(), None);

        // Damage A on disk, then PUT A again: the stored copy mismatches, the
        // real route marks and repairs it. One superseded among five records
        // is under the threshold: nothing moves.
        corrupt(ids[0]);
        assert_eq!(publish(records[0].clone()).1, ids[0]);
        assert_eq!(fs::metadata(&seg0).unwrap().len(), framed(5));
        let a = packs.survey().unwrap().account(0).unwrap();
        assert_eq!((a.superseded_records, a.unrepaired_records), (1, 0));
        assert!(!a.eligible());
        assert!(!seg1.exists());

        // Damage B, PUT B again: two superseded among six (33%). The fence
        // after this acknowledged PUT asks the policy, and the maintenance
        // turn retires segment 0 beside the requests that follow.
        corrupt(ids[1]);
        assert_eq!(publish(records[1].clone()).1, ids[1]);
        stack.blobs.settle();
        assert!(!seg0.exists(), "the retired file is unlinked");
        assert_eq!(fs::metadata(&seg1).unwrap().len(), framed(4));
        assert_eq!(rows(), [(0, 0), (1, framed(4))]);
        let survey = packs.survey().unwrap();
        assert!(survey.account(0).is_none());
        assert_eq!(survey.account(1).unwrap().superseded_bytes, 0);
        for (id, bytes) in ids.iter().zip(&records) {
            let loc = packs.location(id).unwrap().unwrap();
            assert_eq!(loc.segment, 1, "every live record was moved");
            served(*id, bytes);
        }
        crate::packfile::scan::verify(&root, fs::File::open(&root).unwrap(), |_| ()).unwrap();

        // Every live blob is a candidate of a plan sealed with zero marks.
        // That is a report: the next fence's policy step finds nothing
        // eligible, and v1 refuses the sweep outright.
        let plan = capture_plan(&stack, "ab".repeat(16).as_str()).unwrap();
        let (status, _) = seal_zero_marks(&stack, &plan).unwrap();
        assert_eq!(status.state, crate::gc::State::Ready);
        let (_, etag) = stack.gc.status(&plan).unwrap();
        let manifest = status.manifest_digest.unwrap();
        assert!(matches!(
            stack.gc.sweep(&plan, &etag, &manifest, &"c".repeat(32), 0),
            Err(crate::gc::GcFault::SweepDisabled)
        ));
        assert_eq!(packs.reclaim(&stack.dir).unwrap(), None);
        let (created, fifth) = publish(vec![5u8; 1000]);
        assert!(created);
        let after = fs::read(&seg1).unwrap();
        assert_eq!(after.len() as u64, framed(5), "appended, nothing rewritten");
        assert_eq!(rows(), [(0, 0), (1, framed(5))]);
        assert_eq!(packs.reclaim(&stack.dir).unwrap(), None);
        for (id, bytes) in ids.iter().zip(&records) {
            served(*id, bytes);
        }
        served(fifth, &[5u8; 1000]);
        shutdown(stack);
    }

    fn publish(stack: &BracketStack, bytes: &[u8]) -> (bool, Id) {
        let created = install_reported(stack, stage_like_put(stack, bytes))
            .recv()
            .unwrap();
        (created, *blake3::hash(bytes).as_bytes())
    }

    fn packed_records(stack: &BracketStack) -> (Vec<Id>, Vec<Vec<u8>>) {
        let records: Vec<Vec<u8>> = (0..4u8)
            .map(|n| {
                (0..1000u32)
                    .map(|i| (i as u8).wrapping_add(n * 7))
                    .collect()
            })
            .collect();
        let ids = records
            .iter()
            .map(|bytes| {
                let (created, id) = publish(stack, bytes);
                assert!(created);
                id
            })
            .collect();
        (ids, records)
    }

    fn corrupt(stack: &BracketStack, id: Id) {
        use std::os::unix::fs::FileExt;
        let loc = stack.blobs.packs().location(&id).unwrap().unwrap();
        let path = stack
            .dir
            .root
            .join("packs")
            .join(format!("{:08}.pack", loc.segment));
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.write_all_at(&[0xff], loc.offset).unwrap();
        file.sync_all().unwrap();
    }

    fn served(stack: &BracketStack, id: Id) -> Vec<u8> {
        let (_, mut file) = stack.blobs.checked_pin(id).unwrap().unwrap();
        let mut out = Vec::new();
        file.read_to_end(&mut out).unwrap();
        out
    }

    fn segment_of(stack: &BracketStack, id: Id) -> u32 {
        stack.blobs.packs().location(&id).unwrap().unwrap().segment
    }

    fn framed(n: u64) -> u64 {
        n * (40 + 1000 + 32)
    }

    fn committed_rows(root: &std::path::Path) -> Vec<(u32, u64)> {
        fs::read_to_string(root.join("packs/committed"))
            .unwrap()
            .lines()
            .skip(1)
            .take_while(|line| !line.starts_with("checksum"))
            .map(|line| {
                let (n, end) = line.split_once(' ').unwrap();
                (n.parse().unwrap(), end.parse().unwrap())
            })
            .collect()
    }

    fn pack_files(root: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(root.join("packs"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_str().unwrap().to_owned())
            .filter(|name| !name.starts_with('.'))
            .collect();
        names.sort();
        names
    }

    fn offline_verify(root: &std::path::Path) {
        crate::packfile::scan::verify(root, fs::File::open(root).unwrap(), |_| ()).unwrap();
    }

    /// Holds the maintenance thread's first copy mid-flight at its first
    /// copied record, until the test says whether to go on (`false`) or
    /// simulate the process dying there (`true`). A modelled dead process
    /// fails every further copy on the thread too: nothing a dead process
    /// would have done succeeds, so the next turn's artifacts are themselves
    /// a crash state (a second reservation) a restart must absorb.
    struct Paused {
        reached: std::sync::mpsc::Receiver<()>,
        release: std::sync::mpsc::Sender<bool>,
    }

    fn pause_first_copy(stack: &BracketStack) -> Paused {
        let (reached, reached_rx) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel::<bool>();
        let release_rx = Mutex::new(release_rx);
        let first = AtomicUsize::new(0);
        let dead = AtomicBool::new(false);
        stack.blobs.install_maintenance_hook(Box::new(move |stage| {
            if stage != "record" {
                return false;
            }
            if dead.load(Ordering::SeqCst) {
                return true;
            }
            if first.fetch_add(1, Ordering::SeqCst) != 0 {
                return false;
            }
            reached.send(()).ok();
            let crash = release_rx.lock().unwrap().recv().unwrap();
            dead.store(crash, Ordering::SeqCst);
            crash
        }));
        Paused {
            reached: reached_rx,
            release,
        }
    }

    const WAIT: std::time::Duration = std::time::Duration::from_secs(10);

    /// SF2 (Gate 11): the request whose upload trips the threshold used to
    /// pay for the whole rewrite before its reply, because the policy step
    /// ran inside its fence. Now the fence only asks, and the rewrite runs
    /// on the store's maintenance thread: the triggering PUT is acknowledged
    /// while the copy is held mid-flight, and so is an upload beside it,
    /// which rotates past the reserved segment and pays only for the fence.
    #[test]
    fn the_put_that_trips_the_threshold_replies_while_the_rewrite_is_still_copying() {
        let stack = bracket_stack();
        let root = stack.dir.root.clone();
        let (ids, records) = packed_records(&stack);
        let seg0 = root.join("packs/00000000.pack");
        let seg1 = root.join("packs/00000001.pack");
        // Under the threshold: the fence asks, the policy finds nothing.
        corrupt(&stack, ids[0]);
        assert!(!publish(&stack, &records[0]).0);
        stack.blobs.settle();
        assert!(!seg1.exists());

        let paused = pause_first_copy(&stack);
        corrupt(&stack, ids[1]);
        let trigger = install_reported(&stack, stage_like_put(&stack, &records[1]));
        paused.reached.recv_timeout(WAIT).unwrap();
        assert!(
            fs::metadata(&seg1).map(|m| m.len() > 0).unwrap_or(false),
            "the copy is streaming into the reserved segment"
        );
        assert_eq!(committed_rows(&root), [(0, framed(6)), (1, 0)]);
        assert!(
            !trigger
                .recv_timeout(WAIT)
                .expect("the triggering PUT replied"),
            "acknowledged as a repair, not delayed for the copy"
        );
        // An upload beside the copy: acknowledged at once, rotated past the
        // reserved segment, served.
        let beside = vec![9u8; 1000];
        let (created, beside_id) = publish(&stack, &beside);
        assert!(created);
        assert_eq!(segment_of(&stack, beside_id), 2);
        assert_eq!(served(&stack, beside_id), beside);
        assert_eq!(
            committed_rows(&root),
            [(0, framed(6)), (1, 0), (2, framed(1))]
        );
        for (id, bytes) in ids.iter().zip(&records) {
            assert_eq!(
                served(&stack, *id),
                *bytes,
                "served from segment 0 meanwhile"
            );
        }
        assert!(!stack.blobs.packs().has_pending().unwrap());

        paused.release.send(false).unwrap();
        stack.blobs.settle();
        assert!(!seg0.exists(), "the turn retires segment 0");
        assert_eq!(
            committed_rows(&root),
            [(0, 0), (1, framed(4)), (2, framed(1))]
        );
        for (id, bytes) in ids.iter().zip(&records) {
            assert_eq!(segment_of(&stack, *id), 1);
            assert_eq!(served(&stack, *id), *bytes);
        }
        assert_eq!(segment_of(&stack, beside_id), 2);
        assert_eq!(served(&stack, beside_id), beside);
        offline_verify(&root);
        shutdown(stack);
    }

    /// Gate 11 SHOULDFIX-2, the batch path: `commit_batch` used to run the
    /// policy inline before replying, so a batch whose fence was the first
    /// policy call after the crossing absorbed the whole copy (Gate 11,
    /// `reclaim-100m`: 477.1 ms against a 421.9 ms rewrite). The batch fence
    /// now only asks. Beside a held copy the batch replies at once, its
    /// records land past the reserved segment, and its request gets a turn
    /// of its own once the copy's turn ends.
    #[test]
    fn a_batch_beside_the_copy_replies_at_once_and_its_policy_request_gets_its_own_turn() {
        let stack = bracket_stack();
        let root = stack.dir.root.clone();
        let (ids, records) = packed_records(&stack);
        let seg0 = root.join("packs/00000000.pack");
        let seg1 = root.join("packs/00000001.pack");
        corrupt(&stack, ids[0]);
        publish(&stack, &records[0]);
        stack.blobs.settle();
        let paused = pause_first_copy(&stack);
        let (requested, completed) = stack.blobs.maintenance.turn_count();
        assert_eq!(
            requested, completed,
            "the hook is installed and the store is settled"
        );
        corrupt(&stack, ids[1]);
        publish(&stack, &records[1]);
        paused.reached.recv_timeout(WAIT).unwrap();
        assert_eq!(
            stack.blobs.maintenance.turn_count(),
            (requested + 1, completed)
        );

        // Two micro blobs on one leaf, beside the held copy.
        let bodies = same_leaf();
        let mut wire = Vec::new();
        for body in bodies {
            wire.extend_from_slice(blake3::hash(&body).as_bytes());
            wire.extend_from_slice(&4u32.to_be_bytes());
            wire.extend_from_slice(&body);
        }
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let staged = runtime
            .block_on(stack.blobs.stage_batch(wire.len() as u64, Body::from(wire)))
            .unwrap();
        let blobs = stack.blobs.clone();
        let (done, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = blobs.commit_batch(staged, crate::auth::Identity::legacy(0));
            done.send(serde_json::to_value(result.unwrap()).unwrap())
                .ok();
        });
        let result = done_rx
            .recv_timeout(WAIT)
            .expect("the batch replied while the copy is still held");
        assert_eq!(
            result,
            serde_json::json!({"created":2,"existing":0,"bytes_stored":8})
        );
        assert!(
            fs::metadata(&seg1).map(|m| m.len() > 0).unwrap_or(false),
            "the copy is still streaming"
        );
        assert_eq!(
            stack.blobs.maintenance.turn_count(),
            (requested + 2, completed),
            "the batch's fence asked the policy; its turn waits behind the copy's"
        );
        let micro = 2 * (40 + 4 + 32);
        for body in bodies {
            let id = *blake3::hash(&body).as_bytes();
            assert_eq!(segment_of(&stack, id), 2, "past the reserved segment");
            assert_eq!(served(&stack, id), body.to_vec());
        }
        assert_eq!(committed_rows(&root), [(0, framed(6)), (1, 0), (2, micro)]);

        paused.release.send(false).unwrap();
        stack.blobs.settle();
        assert_eq!(
            stack.blobs.maintenance.turn_count(),
            (requested + 2, completed + 2)
        );
        assert!(!seg0.exists(), "the copy's turn retires segment 0");
        assert_eq!(committed_rows(&root), [(0, 0), (1, framed(4)), (2, micro)]);
        for (id, bytes) in ids.iter().zip(&records) {
            assert_eq!(segment_of(&stack, *id), 1);
            assert_eq!(served(&stack, *id), *bytes);
        }
        for body in bodies {
            let id = *blake3::hash(&body).as_bytes();
            assert_eq!(segment_of(&stack, id), 2);
            assert_eq!(served(&stack, id), body.to_vec());
        }
        offline_verify(&root);
        shutdown(stack);
    }

    /// Gate 11 MUSTFIX-1 end to end: the process dies mid-copy with an
    /// upload acknowledged beside it. The reservation row names the copy's
    /// segment; the restart removes it (and the second copy the modelled
    /// dead process also failed, on its own reserved row), keeps every
    /// acknowledged byte where the boundary says, and the next fence's
    /// policy finishes the job.
    #[test]
    fn a_crash_mid_copy_beside_an_acknowledged_upload_reopens_and_the_policy_resumes() {
        let stack = bracket_stack();
        let root = stack.dir.root.clone();
        let (ids, records) = packed_records(&stack);
        corrupt(&stack, ids[0]);
        publish(&stack, &records[0]);
        let paused = pause_first_copy(&stack);
        corrupt(&stack, ids[1]);
        publish(&stack, &records[1]);
        paused.reached.recv_timeout(WAIT).unwrap();
        let beside = vec![9u8; 1000];
        let (created, beside_id) = publish(&stack, &beside);
        assert!(created, "acknowledged beside the copy");
        // The process dies with the copy mid-flight. The upload beside it had
        // already asked the policy again, so the modelled dead process fails
        // that copy too, on a reservation of its own.
        paused.release.send(true).unwrap();
        stack.blobs.settle();
        assert_eq!(
            pack_files(&root),
            [
                "00000000.pack",
                "00000001.pack",
                "00000002.pack",
                "00000003.pack",
                "committed",
                "damaged",
                "index"
            ],
            "two reserved copies, the live segment and the upload's"
        );
        assert_eq!(
            committed_rows(&root),
            [(0, framed(6)), (1, 0), (2, framed(1)), (3, 0)]
        );
        offline_verify(&root);

        let dir = shutdown(stack);
        let stack = bracket_stack_in(dir);
        for (id, bytes) in ids.iter().zip(&records) {
            assert_eq!(
                segment_of(&stack, *id),
                0,
                "the copies were never authority"
            );
            assert_eq!(served(&stack, *id), *bytes);
        }
        assert_eq!(
            segment_of(&stack, beside_id),
            2,
            "the acknowledged upload stays"
        );
        assert_eq!(served(&stack, beside_id), beside);
        assert_eq!(
            pack_files(&root),
            [
                "00000000.pack",
                "00000002.pack",
                "committed",
                "damaged",
                "index"
            ],
            "both reserved copies removed, nothing else touched"
        );
        assert_eq!(
            committed_rows(&root),
            [(0, framed(6)), (1, 0), (2, framed(1)), (3, 0)],
            "the reservation rows stay, gapless"
        );
        offline_verify(&root);
        let a = stack.blobs.packs().survey().unwrap().account(0).unwrap();
        assert_eq!((a.superseded_records, a.unrepaired_records), (2, 0));
        assert!(a.eligible(), "the ledger still names the superseded damage");

        // The next new upload's fence asks; the policy resumes into the
        // reserved number and retires segment 0.
        let (created, after) = publish(&stack, &[7u8; 1000]);
        assert!(created);
        stack.blobs.settle();
        assert!(!root.join("packs/00000000.pack").exists());
        assert_eq!(
            committed_rows(&root),
            [(0, 0), (1, 0), (2, framed(2)), (3, framed(4))]
        );
        for (id, bytes) in ids.iter().zip(&records) {
            assert_eq!(segment_of(&stack, *id), 3);
            assert_eq!(served(&stack, *id), *bytes);
        }
        assert_eq!(segment_of(&stack, beside_id), 2);
        assert_eq!(served(&stack, beside_id), beside);
        assert_eq!(served(&stack, after), [7u8; 1000]);
        offline_verify(&root);
        shutdown(stack);
    }

    /// Bounded: a store whose ledger names no damage never wakes the thread;
    /// while a turn runs, one request at most waits for it; every accepted
    /// request gets exactly one turn. And a source that changes under the
    /// copy (a repair of a record being copied) makes that turn discard its
    /// reserved segment, with the next turn rewriting the whole segment.
    #[test]
    fn maintenance_turns_are_bounded_coalesce_and_resume_after_a_changed_source() {
        let stack = bracket_stack();
        let root = stack.dir.root.clone();
        let (ids, records) = packed_records(&stack);
        let turns = || stack.blobs.maintenance.turn_count();
        assert_eq!(turns(), (0, 0), "no damage: the thread was never asked");
        assert_eq!(committed_rows(&root), [(0, framed(4))]);
        corrupt(&stack, ids[0]);
        publish(&stack, &records[0]);
        assert_eq!(turns().0, 1, "the fence asked");
        stack.blobs.settle();
        assert_eq!(turns(), (1, 1));

        let paused = pause_first_copy(&stack);
        assert_eq!(turns(), (2, 2), "installing the hook is a turn too");
        corrupt(&stack, ids[1]);
        publish(&stack, &records[1]);
        paused.reached.recv_timeout(WAIT).unwrap();
        assert_eq!(turns(), (3, 2), "the tripping fence's turn is in flight");
        // A repair of a record the copy already streamed: the source changes
        // under the copy, and this fence's request takes the free slot.
        corrupt(&stack, ids[2]);
        assert!(!publish(&stack, &records[2]).0);
        assert_eq!(turns(), (4, 2));
        paused.release.send(false).unwrap();
        stack.blobs.settle();
        assert_eq!(turns(), (4, 4), "one turn per accepted request");
        // The first turn discarded its reserved segment (row 1 at zero, no
        // file); the second rewrote segment 0 whole, into the next number:
        // three live records (C's repair landed in segment 2 meanwhile).
        assert_eq!(
            pack_files(&root),
            [
                "00000002.pack",
                "00000003.pack",
                "committed",
                "damaged",
                "index"
            ]
        );
        assert_eq!(
            committed_rows(&root),
            [(0, 0), (1, 0), (2, framed(1)), (3, framed(3))]
        );
        for (k, (id, bytes)) in ids.iter().zip(&records).enumerate() {
            assert_eq!(segment_of(&stack, *id), if k == 2 { 2 } else { 3 });
            assert_eq!(served(&stack, *id), *bytes);
        }
        let survey = stack.blobs.packs().survey().unwrap();
        assert!(survey.eligible().is_empty(), "nothing left to rewrite");
        offline_verify(&root);
        assert_eq!(stack.blobs.packs().reclaim(&stack.dir).unwrap(), None);
        shutdown(stack);
    }

    #[test]
    fn standalone_micro_put_uses_bounded_memory_and_falls_back_to_disk() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let stack = bracket_stack_in(dir);
        let lease = crate::auth::Identity::legacy(0);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        // 1. Normal standalone micro PUT uses in-memory staging and releases its lease.
        let payload = vec![0x5Au8; 4096];
        let id = *blake3::hash(&payload).as_bytes();
        let created = rt
            .block_on(stack.blobs.clone().put(
                &lease,
                id,
                payload.len() as u64,
                Body::from(payload.clone()),
            ))
            .unwrap();
        assert!(created);
        assert_eq!(stack.blobs.batch_memory.used(), 0);
        assert_eq!(served(&stack, id), payload);

        // 2. Hash mismatch and length mismatch release the memory lease cleanly.
        let bad_id = [0xEEu8; 32];
        assert!(matches!(
            rt.block_on(stack.blobs.clone().put(
                &lease,
                bad_id,
                payload.len() as u64,
                Body::from(payload.clone()),
            )),
            Err(Error::HashMismatch)
        ));
        assert_eq!(stack.blobs.batch_memory.used(), 0);
        assert!(matches!(
            rt.block_on(stack.blobs.clone().put(
                &lease,
                id,
                (payload.len() + 1) as u64,
                Body::from(payload.clone()),
            )),
            Err(Error::Bad(_))
        ));
        assert_eq!(stack.blobs.batch_memory.used(), 0);

        // 3. When batch_memory is saturated, standalone micro PUT transparently
        // falls back to disk staging and still installs and verifies cleanly.
        let held = stack
            .blobs
            .batch_memory
            .try_reserve(batch::BATCH_MEMORY_CAP)
            .expect("reserve full memory cap");
        assert_eq!(stack.blobs.batch_memory.used(), batch::BATCH_MEMORY_CAP);
        let fallback_payload = vec![0xA5u8; 4096];
        let fallback_id = *blake3::hash(&fallback_payload).as_bytes();
        let created = rt
            .block_on(stack.blobs.clone().put(
                &lease,
                fallback_id,
                fallback_payload.len() as u64,
                Body::from(fallback_payload.clone()),
            ))
            .unwrap();
        assert!(created);
        assert_eq!(served(&stack, fallback_id), fallback_payload);
        drop(held);
        assert_eq!(stack.blobs.batch_memory.used(), 0);

        drop(rt);
        let _dir = shutdown(stack);
        offline_verify(&root);
    }

    /// Single-PUT routing around the S1 loose corpus (65,536..=131,072 bytes):
    /// one byte under the format bound is packed; the bound itself and the
    /// corpus maximum stay loose, and both are served byte-exact after a
    /// reopen with an offline-verifiable pack. Packing the corpus would need a
    /// new pack record format; see the companion packfile refusal test.
    #[test]
    fn single_put_routes_the_s1_loose_corpus_loose_and_below_the_bound_packed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let stack = bracket_stack_in(dir);
        let lease = crate::auth::Identity::legacy(0);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let bound = crate::packfile::MICRO_BLOB as usize;
        assert_eq!(bound, 65_536, "pack record format bound");
        let bodies: Vec<Vec<u8>> = [bound - 1, bound, 128 * 1024]
            .into_iter()
            .enumerate()
            .map(|(k, len)| {
                let mut body = vec![0x5Cu8; len];
                body[0] = k as u8;
                body
            })
            .collect();
        let ids: Vec<Id> = bodies.iter().map(|b| *blake3::hash(b).as_bytes()).collect();
        for (id, body) in ids.iter().zip(&bodies) {
            let created = rt
                .block_on(stack.blobs.clone().put(
                    &lease,
                    *id,
                    body.len() as u64,
                    Body::from(body.clone()),
                ))
                .unwrap();
            assert!(created);
        }
        let packed = |stack: &BracketStack| {
            ids.iter()
                .map(|id| stack.blobs.packs().location(id).unwrap().is_some())
                .collect::<Vec<_>>()
        };
        assert_eq!(packed(&stack), [true, false, false]);
        assert!(!stack.blobs.path(&ids[0]).exists());
        for (id, body) in ids.iter().zip(&bodies).skip(1) {
            assert_eq!(&fs::read(stack.blobs.path(id)).unwrap(), body);
        }
        drop(rt);
        let dir = shutdown(stack);
        offline_verify(&root);
        let stack = bracket_stack_in(dir);
        assert_eq!(packed(&stack), [true, false, false]);
        for (id, body) in ids.iter().zip(&bodies) {
            assert_eq!(&served(&stack, *id), body);
        }
        shutdown(stack);
    }

    #[test]
    fn standalone_micro_put_rejects_replaced_pack_namespace_before_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let stack = bracket_stack_in(dir);
        let lease = crate::auth::Identity::legacy(0);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let p1 = vec![0x11u8; 4096];
        let id1 = *blake3::hash(&p1).as_bytes();
        assert!(
            rt.block_on(stack.blobs.clone().put(
                &lease,
                id1,
                p1.len() as u64,
                Body::from(p1.clone())
            ))
            .unwrap()
        );

        let pack_file = root.join("packs").join("00000000.pack");
        let size_before = std::fs::metadata(&pack_file).unwrap().len();

        // Replace packs/committed with a different inode before the next standalone micro PUT.
        let committed = root.join("packs").join("committed");
        let old_bytes = std::fs::read(&committed).unwrap();
        let replacement = root.join("packs").join("committed.new");
        std::fs::write(&replacement, &old_bytes).unwrap();
        std::fs::rename(&replacement, &committed).unwrap();

        let p2 = vec![0x22u8; 4096];
        let id2 = *blake3::hash(&p2).as_bytes();
        let err = rt
            .block_on(
                stack
                    .blobs
                    .clone()
                    .put(&lease, id2, p2.len() as u64, Body::from(p2.clone())),
            )
            .unwrap_err();
        assert!(matches!(err, Error::Internal));

        // Pre-write namespace validation must reject before mutating the pinned segment.
        let size_after = std::fs::metadata(&pack_file).unwrap().len();
        assert_eq!(size_after, size_before);
        assert_eq!(stack.blobs.batch_memory.used(), 0);
        assert_eq!(served(&stack, id1), p1);

        drop(rt);
    }

    #[test]
    fn standalone_micro_put_rejects_sidecar_replacement_between_append_and_fence() {
        use std::os::unix::fs::MetadataExt;

        const WAIT: Duration = Duration::from_secs(10);
        let stack = bracket_stack();
        let root = stack.root.path().to_path_buf();
        let prior = vec![0x11u8; 4096];
        let (tmp, prior_id, len) = stage_like_put(&stack, &prior);
        assert!(
            stack
                .blobs
                .install(tmp, prior_id, len, crate::auth::Identity::legacy(0))
                .unwrap()
        );
        let pack = root.join("packs/00000000.pack");
        let committed = root.join("packs/committed");
        let disk_index = root.join("packs/index");
        let authoritative_pack = fs::read(&pack).unwrap();
        let authoritative_boundary = fs::read(&committed).unwrap();
        let authoritative_index = fs::read(&disk_index).unwrap();
        let fences_before = stack.blobs.packs.fence_stats();

        // Use the same memory source and single-PUT queue as put(), but drive
        // its drain on a controlled thread so the existing thread-local hook
        // intercepts the real standalone publish_leaf path (not commit_batch).
        let payload = vec![0x22u8; 4096];
        let id = *blake3::hash(&payload).as_bytes();
        let mem_lease = stack
            .blobs
            .batch_memory
            .try_reserve(payload.len() as u64)
            .unwrap();
        let source = UploadSource::Memory(MemorySlice {
            slab: Arc::new(batch::Slab {
                bytes: payload.clone(),
                leases: vec![mem_lease],
            }),
            range: 0..payload.len(),
        });
        let (mut reply, drain) = stack
            .blobs
            .enqueue_install_source(
                source,
                id,
                payload.len() as u64,
                crate::auth::Identity::legacy(0),
                None,
            )
            .unwrap();
        assert!(drain);
        let (appended, at_fence) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        std::thread::scope(|scope| {
            let blobs = &stack.blobs;
            let worker = scope.spawn(move || {
                let _hook = install_writer_hook(Box::new(move |stage| {
                    if stage == "covering_sync" {
                        appended.send(()).unwrap();
                        resumed.recv_timeout(WAIT).unwrap();
                    }
                }));
                blobs.drain_shard(id[0] as usize);
            });
            at_fence.recv_timeout(WAIT).unwrap();
            // Prove the cutpoint is AFTER append but BEFORE any covering fence
            // or reply. No sleeps or scheduler-dependent replacement window.
            let appended_pack = fs::read(&pack).unwrap();
            assert!(appended_pack.len() > authoritative_pack.len());
            assert!(appended_pack.starts_with(&authoritative_pack));
            assert_eq!(fs::read(&committed).unwrap(), authoritative_boundary);
            assert_eq!(fs::read(&disk_index).unwrap(), authoritative_index);
            assert_eq!(stack.blobs.packs.fence_stats(), fences_before);
            assert!(matches!(
                reply.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ));

            // Identical bytes, different inode: only namespace revalidation at
            // the covering fence can detect this replacement.
            let old_inode = fs::metadata(&committed).unwrap().ino();
            let replacement = root.join("packs/committed.new");
            fs::write(&replacement, &authoritative_boundary).unwrap();
            fs::rename(&replacement, &committed).unwrap();
            assert_ne!(fs::metadata(&committed).unwrap().ino(), old_inode);
            resume.send(()).unwrap();
            worker.join().unwrap();
        });
        assert!(matches!(
            reply.blocking_recv().unwrap(),
            Err(Error::Io(io::ErrorKind::InvalidData))
        ));
        assert_eq!(stack.blobs.packs.fence_stats(), fences_before);
        assert_eq!(fs::read(&committed).unwrap(), authoritative_boundary);
        assert_eq!(fs::read(&disk_index).unwrap(), authoritative_index);
        assert_eq!(
            stack.blobs.shards[id[0] as usize]
                .index
                .read()
                .unwrap()
                .length(&id),
            None
        );
        assert_eq!(stack.blobs.stats().unwrap(), (1, prior.len() as u64));
        assert!(stack.blobs.checked_pin(id).unwrap().is_none());
        assert_eq!(served(&stack, prior_id), prior);
        assert_eq!(stack.blobs.batch_memory.used(), 0);
        assert_eq!(stack.writers.in_flight(), 0);
        assert_eq!(stack.blobs.pack_workers.load(Ordering::Relaxed), 0);
        assert!(
            stack.blobs.packs.sync_pending().is_err(),
            "store is poisoned"
        );

        // Reopen with the replacement still installed: recovery must use the
        // unchanged authoritative boundary, not promote the unacknowledged tail.
        assert!(fs::metadata(&pack).unwrap().len() > authoritative_pack.len() as u64);
        let reopened = bracket_stack_in(shutdown(stack));
        assert_eq!(fs::read(&pack).unwrap(), authoritative_pack);
        assert_eq!(fs::read(&committed).unwrap(), authoritative_boundary);
        assert_eq!(served(&reopened, prior_id), prior);
        assert!(reopened.blobs.checked_pin(id).unwrap().is_none());
        assert!(reopened.blobs.packs.location(&id).unwrap().is_none());
        assert_eq!(reopened.blobs.stats().unwrap(), (1, prior.len() as u64));
        let _dir = shutdown(reopened);
        offline_verify(&root);
    }

    #[test]
    fn standalone_micro_put_multi_chunk_body_bounds_capacity_and_releases_lease() {
        let dir = tempfile::tempdir().unwrap();
        let stack = bracket_stack_in(dir);
        let lease = crate::auth::Identity::legacy(0);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let payload = vec![0x3Cu8; 5000];
        let id = *blake3::hash(&payload).as_bytes();
        let chunks: Vec<std::result::Result<Bytes, std::io::Error>> = payload
            .chunks(1000)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();
        let body = Body::from_stream(futures_util::stream::iter(chunks));
        assert!(
            rt.block_on(
                stack
                    .blobs
                    .clone()
                    .put(&lease, id, payload.len() as u64, body)
            )
            .unwrap()
        );
        assert_eq!(stack.blobs.batch_memory.used(), 0);
        assert_eq!(served(&stack, id), payload);

        // Over-declared multi-chunk body is rejected without leaking memory lease.
        let bad_chunks: Vec<std::result::Result<Bytes, std::io::Error>> = vec![
            Ok(Bytes::from(vec![0x44u8; 600])),
            Ok(Bytes::from(vec![0x44u8; 600])),
        ];
        let bad_body = Body::from_stream(futures_util::stream::iter(bad_chunks));
        assert!(matches!(
            rt.block_on(stack.blobs.clone().put(&lease, id, 1000, bad_body)),
            Err(Error::Bad(_))
        ));
        assert_eq!(stack.blobs.batch_memory.used(), 0);

        drop(rt);
    }
}
