use crate::{
    Inner, NodeKind, Request, Result, SsyncError, Unlocked, Vault,
    browse::{parse, require},
    index::{corrupt, record_file},
};
use rusqlite::params;
use ssync_format::{self as fmt, Hash, Id, record::FileInfo};
use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Write},
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crate::blobdir::{self, Stamp};
/// `(dev, ino, nlink)` of an open file.
#[cfg(unix)]
fn inode(f: &File) -> std::io::Result<(u64, u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = f.metadata()?;
    Ok((m.dev(), m.ino(), m.nlink()))
}
#[cfg(windows)]
fn inode(f: &File) -> std::io::Result<(u64, u64, u64)> {
    let i = ssync_win32::file_info(f)?;
    Ok((i.dev, i.ino, i.nlink))
}
/// Chunk fetches in flight for one whole-file export (CLIENT_API §7.1 read-ahead).
const EXPORT_READAHEAD: usize = 4;
/// Bounded parallel shard window during cache reconciliation (1/16th of 256 shards).
const RECONCILE_SHARD_WINDOW: usize = 16;

/// Additive encrypted table recording settled shard directory stamps (`00`..`ff`)
/// for existing shards (`coarse_until.is_none()`), letting `unlock` skip unchanged
/// shards in O(256) while immediately walking any shard whose directory stamp
/// changed or whose row was invalidated before a filesystem mutation or SQL edit.
pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS local_shards(
    shard BLOB PRIMARY KEY CHECK(typeof(shard)='blob' AND length(shard)=1),
    dev INTEGER NOT NULL,
    ino INTEGER NOT NULL,
    mtime INTEGER NOT NULL,
    mns INTEGER NOT NULL,
    ctime INTEGER NOT NULL,
    nsec INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS local_shard_dirty_ins AFTER INSERT ON local BEGIN
    DELETE FROM local_shards WHERE shard = substr(new.blob, 1, 1);
END;
CREATE TRIGGER IF NOT EXISTS local_shard_dirty_del AFTER DELETE ON local BEGIN
    DELETE FROM local_shards WHERE shard = substr(old.blob, 1, 1);
END;
";

pub(super) struct InventoryState {
    walked: HashMap<u8, Walked>,
    unpersisted: Box<[bool; 256]>,
}
impl Default for InventoryState {
    fn default() -> Self {
        Self {
            walked: HashMap::new(),
            unpersisted: Box::new([false; 256]),
        }
    }
}

#[derive(Default)]
pub(super) struct Inventory(
    std::cell::RefCell<InventoryState>,
    #[cfg(test)] pub(super) usize,
);

fn load_persisted_shards(db: &rusqlite::Connection) -> Result<Box<[Option<Stamp>; 256]>> {
    let mut out: Box<[Option<Stamp>; 256]> = Box::new(std::array::from_fn(|_| None));
    let mut stmt =
        db.prepare_cached("SELECT shard, dev, ino, mtime, mns, ctime, nsec FROM local_shards")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let key: [u8; 1] = r.get(0)?;
        out[usize::from(key[0])] = Some(Stamp {
            dev: r.get::<_, i64>(1)? as u64,
            ino: r.get::<_, i64>(2)? as u64,
            mtime: r.get(3)?,
            mns: r.get(4)?,
            ctime: r.get(5)?,
            nsec: r.get(6)?,
        });
    }
    Ok(out)
}

fn write_persisted_shard(db: &rusqlite::Connection, first: u8, s: &Stamp) -> Result<()> {
    db.prepare_cached(
        "INSERT OR REPLACE INTO local_shards(shard,dev,ino,mtime,mns,ctime,nsec)
         VALUES(?1,?2,?3,?4,?5,?6,?7)",
    )?
    .execute(params![
        [first],
        s.dev as i64,
        s.ino as i64,
        s.mtime,
        s.mns,
        s.ctime,
        s.nsec
    ])?;
    Ok(())
}

fn delete_persisted_shard(db: &rusqlite::Connection, first: u8) -> Result<()> {
    db.prepare_cached("DELETE FROM local_shards WHERE shard=?")?
        .execute([[first]])?;
    Ok(())
}

struct Walked {
    stamp: Option<Stamp>,
    coarse_until: Option<Instant>,
}
impl Walked {
    fn matches(&self, stamp: &Option<Stamp>) -> bool {
        self.coarse_until.is_none() && &self.stamp == stamp
    }
    fn observe(stamp: Option<Stamp>, previous: Option<&Self>) -> Self {
        // With coarse change times, two changes can land in the same tick.
        // Require a final walk outside the ambiguity window. Measure from
        // observation, not an mtime that a restore or clock change can set.
        let coarse_until = stamp.as_ref().filter(|s| s.nsec == 0).and_then(|_| {
            let now = Instant::now();
            let until = previous
                .filter(|p| p.stamp == stamp)
                .and_then(|p| p.coarse_until)
                .unwrap_or_else(|| now + Duration::from_secs(2));
            (now < until).then_some(until)
        });
        Self {
            stamp,
            coarse_until,
        }
    }
}

type Inode = (u64, u64);
#[derive(Default)]
pub(super) struct BlobReads(Mutex<HashMap<Inode, usize>>);
struct ReadLease<'a> {
    reads: &'a BlobReads,
    inode: Inode,
}
impl Drop for ReadLease<'_> {
    fn drop(&mut self) {
        let mut held = self.reads.0.lock().expect("inode registry");
        let n = held.get_mut(&self.inode).expect("registered descriptor");
        *n -= 1;
        if *n == 0 {
            held.remove(&self.inode);
        }
    }
}
struct LocalRead<'a> {
    // Field drop order: close the descriptor before releasing its lease.
    file: File,
    lease: ReadLease<'a>,
}
#[derive(Clone, Copy)]
pub(super) enum Removal {
    Evict,
    Damaged,
}
impl BlobReads {
    /// None: a healthy candidate still has a live reader; keep its catalog row.
    /// Unusable bytes must lose their name even then, but earn no space credit.
    fn remove(&self, shard: &File, name: &str, why: Removal) -> Result<Option<u64>> {
        let Some(file) = blobdir::open(shard, name)? else {
            return Ok(Some(0));
        };
        let live = {
            let held = self.0.lock().expect("inode registry");
            let (dev, ino, _) = inode(&file)?;
            let live = held.contains_key(&(dev, ino));
            if live && matches!(why, Removal::Evict) {
                return Ok(None);
            }
            blobdir::unlink_entry(shard, name)?;
            live
        };
        blobdir::sync_dir(shard)?;
        let stat = file.metadata()?;
        Ok(Some(if !live && inode(&file)?.2 == 0 {
            stat.len()
        } else {
            0
        }))
    }
    fn open(&self, disk: &crate::Disk, id: &Hash) -> Result<Option<LocalRead<'_>>> {
        // Serialize open + registration with the eviction check + unlink.
        // Neither reading/decrypting nor directory fsync holds this guard.
        let mut held = self.0.lock().expect("inode registry");
        let Some(file) = disk.open_local(id)? else {
            return Ok(None);
        };
        let (dev, ino, _) = inode(&file)?;
        let inode = (dev, ino);
        *held.entry(inode).or_default() += 1;
        Ok(Some(LocalRead {
            file,
            lease: ReadLease { reads: self, inode },
        }))
    }
}

/// Readers hold only a handle. The snapshot (including FK) and sequential hash live
/// inside the session so even a stalled remote cannot keep them alive after lock().
#[derive(Default)]
pub(super) struct Readers {
    next: u64,
    open: HashMap<u64, ReadState>,
    source: Option<(u64, Arc<fmt::LogRecord>)>,
}
#[cfg(test)]
impl Readers {
    pub(super) fn open_count(&self) -> usize {
        self.open.len()
    }
}
struct ReadState {
    version: Arc<Version>,
    offset: u64,
    hash: blake3::Hasher,
}
pub struct FileReader {
    vault: Vault,
    session: Arc<()>,
    slot: u64,
    node: Id,
    revision: u64,
}
impl Drop for FileReader {
    fn drop(&mut self) {
        if let Ok(mut g) = self.vault.matching_session(&self.session) {
            g.readers.open.remove(&self.slot);
        }
    }
}
#[derive(Clone, Copy)]
pub(super) enum Part {
    Chunk(u64),
    Thumb,
}
impl Part {
    fn id(self, f: &FileInfo) -> Result<Hash> {
        match self {
            Self::Chunk(i) => f.chunk_id(i).ok_or_else(|| corrupt("chunk id")),
            Self::Thumb => f
                .thumb
                .as_ref()
                .and_then(|t| t.blob_id.as_slice().try_into().ok())
                .ok_or_else(|| corrupt("thumbnail id")),
        }
    }
    /// Opens bytes already checked against `id` under the entry's format version. A chunk
    /// uses the key its `chunk_key_slots` entry names (slot 0 = `file_key`, k > 0 =
    /// `key_slots[k-1]`; FORMAT.md §4.1, §5.4); v1 manifests carry no slots, so every v1
    /// chunk opens under the file key.
    fn open(self, f: &FileInfo, vault: &Id, bytes: &[u8]) -> Result<Vec<u8>> {
        match self {
            Self::Chunk(i) => {
                let key = f
                    .key_for_chunk(i)
                    .ok_or_else(|| corrupt("chunk key slot"))?;
                if f.format_version == 3 {
                    if bytes.first() != Some(&fmt::blob::CHUNK_V2_VERSION) {
                        return Err(fmt::Error::Invalid("chunk format version").into());
                    }
                    return Ok(fmt::blob::open_chunk_v2(
                        &key,
                        vault,
                        f.chunk_len(i)?,
                        f.chunk_size,
                        bytes,
                    )?);
                }
                Ok(fmt::blob::open_chunk_for_version(
                    &key,
                    vault,
                    f.format_version,
                    i,
                    f.size,
                    f.chunk_size,
                    bytes,
                )?)
            }
            // Thumbnails are sealed under the file key (slot 0) in every format version.
            Self::Thumb => {
                let key = f.file_key().ok_or_else(|| corrupt("file key length"))?;
                Ok(fmt::open_thumb(&key, bytes)?)
            }
        }
    }
    /// Most stored ciphertext this part can have. A chunk follows its entry's
    /// format; a thumbnail has no recorded size and uses the format ceiling.
    fn stored_len(self, f: &FileInfo) -> Result<u64> {
        match self {
            Self::Chunk(i) => Ok(f.max_chunk_blob_len(i)?),
            Self::Thumb => Ok(crate::focus::THUMB_STORED),
        }
    }
}
pub(super) struct Version {
    pub seq: u64,
    pub op: usize,
    pub file: FileInfo,
}
#[allow(deprecated)] // fetch_update is also available on our Rust 1.90 MSRV.
fn next_use(clock: &std::sync::atomic::AtomicI64) -> Result<i64> {
    clock
        .fetch_update(
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
            |v| v.checked_add(1),
        )
        .map(|v| v + 1)
        .map_err(|_| corrupt("invalid usage clock"))
}
// The local insert triggers classify the blob from current references and
// publish its contribution to pin/storage totals in the same transaction.
fn adopt(db: &rusqlite::Connection, id: &Hash, bytes: u64, used: i64) -> Result<()> {
    db.prepare_cached("INSERT INTO local(blob,bytes,thumb,used) VALUES(?,?,0,?)")?
        .execute(params![id, bytes, used])?;
    Ok(())
}
pub(super) fn record_use(
    db: &rusqlite::Connection,
    root: &File,
    id: &Hash,
    time: i64,
) -> Result<()> {
    if db
        .prepare_cached("UPDATE local SET used=max(used,?2) WHERE blob=?1")?
        .execute(params![id, time])?
        == 0
    {
        // A verified restore can be read before its shard is walked. A
        // deferred receipt may instead outlive the file: never resurrect it.
        let name = hex::encode(id);
        if let Some(base) = blobdir::dir(root, "blobs", false)?
            && let Some(shard) = blobdir::dir(&base, &name[..2], false)?
            && let Some(bytes) = blobdir::size(&shard, &name)?
        {
            adopt(db, id, bytes, time)?;
        }
    }
    Ok(())
}
impl crate::Disk {
    /// Reconcile cache changes on `unlock`: skips settled shards whose directory
    /// stamp matches `local_shards` in O(256), while immediately reconciling any
    /// shard whose directory changed while locked or across an interrupted write.
    /// Unwalked shards remain unpopulated in session `inventory` so the first
    /// `storage_stats`, `pin_download_step`, or `evict_cache` call in the session
    /// still verifies individual file lengths on disk.
    pub(super) fn reconcile_on_unlock(
        &mut self,
        reads: &BlobReads,
        stop: &std::sync::atomic::AtomicBool,
    ) -> Result<u64> {
        self.reconcile(reads, stop, true)
    }

    /// Reconcile cache purges and both catalog/rename crash windows by enumerating
    /// shard names without hashing the cache, using bounded 16-shard windows.
    pub(super) fn reconcile_local(
        &mut self,
        reads: &BlobReads,
        stop: &std::sync::atomic::AtomicBool,
    ) -> Result<u64> {
        self.reconcile(reads, stop, false)
    }

    fn reconcile(
        &mut self,
        reads: &BlobReads,
        stop: &std::sync::atomic::AtomicBool,
        trust_persisted: bool,
    ) -> Result<u64> {
        let base = blobdir::ensure(&self.cache_fd, "blobs")?;
        let persisted = load_persisted_shards(&self.db)?;
        let has_any_local: bool = if trust_persisted {
            self.db
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM local)")?
                .query_row([], |r| r.get(0))?
        } else {
            false
        };

        // Take stamps before enumeration; publish them only after SQL commit.
        let mut dirty: Vec<(u8, String)> = Vec::new();
        let mut updates: Vec<(u8, Walked)> = Vec::new();
        let mut settled_stamp_ops: Vec<(u8, Option<Stamp>)> = Vec::new();
        {
            let state = self.inventory.0.get_mut();
            for first in 0..=u8::MAX {
                crate::work::check(stop)?;
                let prefix = format!("{first:02x}");
                let stamp = Stamp::read(&base, &prefix)?;
                let previous = state.walked.get(&first);
                if previous.is_some_and(|p| p.matches(&stamp)) {
                    if persisted[usize::from(first)] != stamp {
                        settled_stamp_ops.push((first, stamp));
                    }
                    continue;
                }
                if trust_persisted {
                    match &stamp {
                        Some(s) if persisted[usize::from(first)].as_ref() == Some(s) => {
                            continue;
                        }
                        None if persisted[usize::from(first)].is_none() => {
                            let has_rows = if has_any_local {
                                let mut low = [0u8; 32];
                                low[0] = first;
                                let mut high = [255u8; 32];
                                high[0] = first;
                                self.db
                                    .prepare_cached(
                                        "SELECT EXISTS(SELECT 1 FROM local WHERE blob BETWEEN ?1 AND ?2)",
                                    )?
                                    .query_row(params![low, high], |r| r.get::<_, bool>(0))?
                            } else {
                                false
                            };
                            if !has_rows {
                                continue;
                            }
                        }
                        _ => (),
                    }
                }
                updates.push((first, Walked::observe(stamp, previous)));
                dirty.push((first, prefix));
            }
        }

        if dirty.is_empty() && settled_stamp_ops.is_empty() {
            return Ok(0);
        }

        let max_workers = std::thread::available_parallelism()
            .map_or(4, usize::from)
            .clamp(1, RECONCILE_SHARD_WINDOW);
        let mut damaged: Vec<(u8, Hash)> = Vec::new();
        let mut missing: Vec<Hash> = Vec::new();
        let mut orphans: Vec<(Hash, u64)> = Vec::new();

        // Process dirty shards in bounded 16-shard windows so peak memory remains
        // O(RECONCILE_SHARD_WINDOW) while keeping 16-way parallel directory + stat I/O.
        for chunk in dirty.chunks(RECONCILE_SHARD_WINDOW) {
            crate::work::check(stop)?;
            let workers = max_workers.min(chunk.len());
            let mut present_by_slot: Vec<HashMap<Hash, u64>> = if workers <= 1 {
                let mut out = Vec::with_capacity(chunk.len());
                for (_, prefix) in chunk {
                    crate::work::check(stop)?;
                    let shard = blobdir::dir(&base, prefix, false)?;
                    out.push(match &shard {
                        Some(s) => blobdir::inventory(s, prefix, false, stop)?,
                        None => HashMap::new(),
                    });
                }
                out
            } else {
                use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
                let next = AtomicUsize::new(0);
                let abort = AtomicBool::new(false);
                let slots: Vec<Mutex<Option<Result<HashMap<Hash, u64>>>>> =
                    (0..chunk.len()).map(|_| Mutex::new(None)).collect();
                std::thread::scope(|scope| {
                    for _ in 0..workers {
                        scope.spawn(|| {
                            while !abort.load(Ordering::Relaxed) {
                                let idx = next.fetch_add(1, Ordering::Relaxed);
                                if idx >= chunk.len() {
                                    break;
                                }
                                let (_, prefix) = &chunk[idx];
                                let res = (|| -> Result<HashMap<Hash, u64>> {
                                    crate::work::check(stop)?;
                                    let shard = blobdir::dir(&base, prefix, false)?;
                                    match &shard {
                                        Some(s) => blobdir::inventory(s, prefix, false, stop),
                                        None => Ok(HashMap::new()),
                                    }
                                })();
                                if res.is_err() {
                                    abort.store(true, Ordering::Relaxed);
                                }
                                *slots[idx].lock().expect("inventory slot") = Some(res);
                            }
                        });
                    }
                });
                let mut out = Vec::with_capacity(chunk.len());
                for slot in slots {
                    match slot.into_inner().expect("inventory slot") {
                        Some(Ok(map)) => out.push(map),
                        Some(Err(e)) => return Err(e),
                        None => {
                            crate::work::check(stop)?;
                            return Err(SsyncError::Cancelled);
                        }
                    }
                }
                out
            };

            #[cfg(test)]
            {
                self.inventory.1 += chunk.len();
            }

            let first_shard = chunk.first().expect("non-empty chunk").0;
            let last_shard = chunk.last().expect("non-empty chunk").0;
            let contiguous =
                usize::from(last_shard) - usize::from(first_shard) + 1 == chunk.len();
            let mut query = self
                .db
                .prepare_cached("SELECT blob,bytes FROM local WHERE blob BETWEEN ?1 AND ?2")?;
            if contiguous {
                let mut low = [0u8; 32];
                low[0] = first_shard;
                let mut high = [255u8; 32];
                high[0] = last_shard;
                let mut rows = query.query(params![low, high])?;
                while let Some(r) = rows.next()? {
                    crate::work::check(stop)?;
                    let id: Hash = r.get(0)?;
                    let expected: u64 = r.get(1)?;
                    let slot = usize::from(id[0]) - usize::from(first_shard);
                    match present_by_slot[slot].remove(&id) {
                        None => missing.push(id),
                        Some(len) if len != expected => {
                            damaged.push((id[0], id));
                            missing.push(id);
                        }
                        _ => (),
                    }
                }
            } else {
                for (slot, &(first, _)) in chunk.iter().enumerate() {
                    let mut low = [0u8; 32];
                    low[0] = first;
                    let mut high = [255u8; 32];
                    high[0] = first;
                    let mut rows = query.query(params![low, high])?;
                    while let Some(r) = rows.next()? {
                        crate::work::check(stop)?;
                        let id: Hash = r.get(0)?;
                        let expected: u64 = r.get(1)?;
                        match present_by_slot[slot].remove(&id) {
                            None => missing.push(id),
                            Some(len) if len != expected => {
                                damaged.push((first, id));
                                missing.push(id);
                            }
                            _ => (),
                        }
                    }
                }
            }

            for present in present_by_slot {
                for (id, bytes) in present {
                    orphans.push((id, bytes));
                }
            }
        }

        // Compute which `local_shards` rows actually need updating when no damaged
        // files were unlinked.
        let mut need_tx = !damaged.is_empty()
            || !missing.is_empty()
            || !orphans.is_empty()
            || !settled_stamp_ops.is_empty();
        if !need_tx {
            for (first, walked) in &updates {
                let desired = walked.stamp.as_ref().filter(|_| walked.coarse_until.is_none());
                if desired != persisted[usize::from(*first)].as_ref() {
                    need_tx = true;
                    break;
                }
            }
        }
        if !need_tx {
            crate::work::check(stop)?;
            self.inventory.0.get_mut().walked.extend(updates);
            return Ok(0);
        }

        let mut freed = 0;
        let mut damaged_shards = [false; 256];
        let tx = self.db.transaction()?;
        for (first, id) in damaged {
            crate::work::check(stop)?;
            let prefix = format!("{first:02x}");
            if let Some(shard) = blobdir::dir(&base, &prefix, false)? {
                freed += reads
                    .remove(&shard, &hex::encode(id), Removal::Damaged)?
                    .unwrap_or(0);
            }
            damaged_shards[usize::from(first)] = true;
        }
        // Refresh pre-walk stamps for any shard from which a damaged entry was unlinked.
        for (first, walked) in &mut updates {
            if damaged_shards[usize::from(*first)] {
                let prefix = format!("{first:02x}");
                *walked = Walked::observe(Stamp::read(&base, &prefix)?, None);
            }
        }
        // A complete file without its catalog row must still count toward disk usage
        // (and a visible pin must protect it). Authenticate its bytes on actual read.
        for (id, bytes) in orphans {
            crate::work::check(stop)?;
            adopt(&tx, &id, bytes, 0)?; // discovery is not a read
        }
        for id in missing {
            crate::work::check(stop)?;
            tx.prepare_cached("DELETE FROM local WHERE blob=?")?
                .execute([id])?;
        }
        // Apply `local_shards` updates strictly AFTER all `local` inserts/deletes
        // so `local_shard_dirty_*` triggers do not erase newly settled stamps.
        for (first, stamp) in &settled_stamp_ops {
            crate::work::check(stop)?;
            match stamp {
                Some(s) => write_persisted_shard(&tx, *first, s)?,
                None => delete_persisted_shard(&tx, *first)?,
            }
        }
        for (first, walked) in &updates {
            crate::work::check(stop)?;
            match walked.stamp.as_ref().filter(|_| walked.coarse_until.is_none()) {
                Some(s) => write_persisted_shard(&tx, *first, s)?,
                None => delete_persisted_shard(&tx, *first)?,
            }
        }
        crate::work::check(stop)?;
        tx.commit()?;
        let state = self.inventory.0.get_mut();
        for (first, _) in &settled_stamp_ops {
            state.unpersisted[usize::from(*first)] = false;
        }
        for (first, walked) in updates {
            if walked.coarse_until.is_none() {
                state.unpersisted[usize::from(first)] = false;
            }
            state.walked.insert(first, walked);
        }
        Ok(freed)
    }

    pub(super) fn flush_settled_shards(&mut self) -> Result<()> {
        let has_dirty = {
            let state = self.inventory.0.borrow();
            state.unpersisted.iter().enumerate().any(|(i, &dirty)| {
                dirty
                    && state
                        .walked
                        .get(&(i as u8))
                        .is_some_and(|w| w.coarse_until.is_none())
            })
        };
        if !has_dirty {
            return Ok(());
        }
        let base = blobdir::dir(&self.cache_fd, "blobs", false)?;
        let mut ready: Vec<(u8, Option<Stamp>)> = Vec::new();
        {
            let state = self.inventory.0.borrow();
            for first in 0..=u8::MAX {
                if !state.unpersisted[usize::from(first)] {
                    continue;
                }
                let Some(w) = state.walked.get(&first) else {
                    continue;
                };
                if w.coarse_until.is_none() {
                    let prefix = format!("{first:02x}");
                    let now = match &base {
                        Some(b) => Stamp::read(b, &prefix)?,
                        None => None,
                    };
                    if w.matches(&now) {
                        ready.push((first, now));
                    }
                }
            }
        }
        if ready.is_empty() {
            return Ok(());
        }
        let tx = self.db.transaction()?;
        for (first, stamp) in &ready {
            match stamp {
                Some(s) => write_persisted_shard(&tx, *first, s)?,
                None => delete_persisted_shard(&tx, *first)?,
            }
        }
        tx.commit()?;
        let mut state = self.inventory.0.borrow_mut();
        for (first, _) in ready {
            state.unpersisted[usize::from(first)] = false;
        }
        Ok(())
    }

    fn invalidate_persisted_shard(&self, first: u8) -> Result<()> {
        if !self.inventory.0.borrow().unpersisted[usize::from(first)] {
            delete_persisted_shard(&self.db, first)?;
            self.inventory.0.borrow_mut().unpersisted[usize::from(first)] = true;
        }
        Ok(())
    }
    pub(super) fn reset_blobs(root: &File, _path: &Path) -> Result<()> {
        #[cfg(test)]
        crate::tests::reset_walk_started(_path);
        let Some(base) = blobdir::dir(root, "blobs", false)? else {
            return Ok(());
        };
        for first in 0..=u8::MAX {
            let prefix = format!("{first:02x}");
            if let Some(shard) = blobdir::dir(&base, &prefix, false)? {
                blobdir::inventory(&shard, &prefix, true, &false.into())?;
                blobdir::sync_dir(&shard)?;
                blobdir::remove_dir(&base, &prefix)?;
            }
        }
        blobdir::sync_dir(&base)?;
        blobdir::remove_dir(root, "blobs")?;
        blobdir::sync_dir(root)?;
        Ok(())
    }
    fn known_shard(&self, first: u8, base: &File, prefix: &str) -> Result<bool> {
        let stamp = Stamp::read(base, prefix)?;
        Ok(self
            .inventory
            .0
            .borrow()
            .walked
            .get(&first)
            .is_some_and(|p| p.matches(&stamp)))
    }
    fn settled_mutation(&self, first: u8, base: &File, prefix: &str, known: bool) -> Result<()> {
        if known {
            let stamp = Stamp::read(base, prefix)?;
            self.inventory
                .0
                .borrow_mut()
                .walked
                .insert(first, Walked::observe(stamp, None));
        } else {
            self.inventory.0.borrow_mut().walked.remove(&first);
        }
        Ok(())
    }
    fn publish(&self, id: &Hash, bytes: &[u8], thumb: bool, current: bool) -> Result<bool> {
        #[cfg(test)]
        crate::tests::local_io(&self.index_path);
        let base = blobdir::ensure(&self.cache_fd, "blobs")?;
        let name = hex::encode(id);
        let prefix = &name[..2];
        let known = self.known_shard(id[0], &base, prefix)?;
        let shard = blobdir::ensure(&base, prefix)?;
        if blobdir::size(&shard, &name)?.is_none() {
            self.invalidate_persisted_shard(id[0])?;
            blobdir::install(&self.cache_fd, &shard, &name, bytes)?;
            if let Err(e) =
                blobdir::sync_dir(&shard).and_then(|()| self.touch(id, bytes.len(), thumb, current))
            {
                blobdir::unlink(&shard, &name)?;
                return Err(e);
            }
            self.settled_mutation(id[0], &base, prefix, known)?;
            return Ok(true);
        }
        if !known {
            self.inventory.0.borrow_mut().unpersisted[usize::from(id[0])] = true;
        }
        self.touch(id, bytes.len(), thumb, current)?;
        Ok(false)
    }
    fn touch(&self, id: &Hash, bytes: usize, thumb: bool, current: bool) -> Result<()> {
        self.db
            .prepare_cached(
                "INSERT INTO local(blob,bytes,thumb,used) VALUES(?1,?2,?3,?4)
            ON CONFLICT(blob) DO UPDATE SET used=excluded.used WHERE ?5",
            )?
            .execute(params![id, bytes, thumb, next_use(&self.clock)?, current])?;
        Ok(())
    }
    pub(super) fn unlink(&self, id: &Hash, reads: &BlobReads, why: Removal) -> Result<u64> {
        let base = blobdir::ensure(&self.cache_fd, "blobs")?;
        let name = hex::encode(id);
        let prefix = &name[..2];
        let known = self.known_shard(id[0], &base, prefix)?;
        self.invalidate_persisted_shard(id[0])?;
        let bytes = if let Some(shard) = blobdir::dir(&base, prefix, false)? {
            let Some(bytes) = reads.remove(&shard, &name, why)? else {
                return Ok(0);
            };
            bytes
        } else {
            0
        };
        self.db
            .prepare_cached("DELETE FROM local WHERE blob=?")?
            .execute([id])?;
        self.settled_mutation(id[0], &base, prefix, known)?;
        Ok(bytes)
    }
    fn open_local(&self, id: &Hash) -> Result<Option<File>> {
        let name = hex::encode(id);
        let Some(base) = blobdir::dir(&self.cache_fd, "blobs", false)? else {
            return Ok(None);
        };
        let Some(shard) = blobdir::dir(&base, &name[..2], false)? else {
            return Ok(None);
        };
        blobdir::open(&shard, &name)
    }
}
/// Only failures at a blob/whole-file integrity boundary are skippable by a
/// pin step. All database, session and publication errors keep their origin.
pub(super) enum FetchError {
    File(SsyncError),
    Call(SsyncError),
}
/// Bounds of one `fetch_blobs_batch` request.
#[derive(Clone, Copy)]
pub(super) struct Batch {
    /// Most parts, one per file, in the request.
    pub width: usize,
    /// Most claimed payload.
    pub max_bytes: u64,
    /// Claimed bytes per thumbnail: its worst case, or a projection that the
    /// reply settles.
    pub thumb_unit: u64,
}
/// How many same-tier files one thumbnail window dispatches.
enum Window {
    /// A fixed file count claiming worst-case thumbnails.
    Files(usize),
    /// As many as a payload budget admits at the observed thumbnail size.
    Bytes(u64),
}
pub(super) type FetchResult<T> = std::result::Result<T, FetchError>;
impl From<FetchError> for SsyncError {
    fn from(e: FetchError) -> Self {
        match e {
            FetchError::File(e) | FetchError::Call(e) => e,
        }
    }
}
impl From<SsyncError> for FetchError {
    fn from(e: SsyncError) -> Self {
        Self::Call(e)
    }
}
impl From<rusqlite::Error> for FetchError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Call(e.into())
    }
}
impl From<fmt::Error> for FetchError {
    fn from(e: fmt::Error) -> Self {
        Self::Call(e.into())
    }
}
impl From<std::io::Error> for FetchError {
    fn from(e: std::io::Error) -> Self {
        Self::Call(e.into())
    }
}
impl Version {
    fn verified(&self, hash: &Hash) -> FetchResult<crate::work::Credit> {
        let expected = self
            .file
            .content_hash
            .as_slice()
            .try_into()
            .map_err(|_| corrupt("content hash length"))?;
        fmt::verify_content_hash(hash, expected).map_err(|e| FetchError::File(e.into()))?;
        Ok(crate::work::Credit::Verified(self.seq, self.op))
    }
}
impl FileReader {
    fn guard(&self) -> Result<Unlocked<'_>> {
        self.vault.checked_session(&self.session)
    }
    fn state<'g>(&self, g: &'g Inner) -> Result<&'g ReadState> {
        g.readers.open.get(&self.slot).ok_or(SsyncError::Locked)
    }
    pub(super) fn snapshot<'g>(&self, g: &'g Inner) -> Result<&'g Version> {
        Ok(&self.state(g)?.version)
    }
    fn counts_as_use(&self, g: &Inner, request: &Request) -> Result<bool> {
        if !matches!(request.scope, crate::RequestScope::FixedReader)
            || self.revision == g.cursor()?
        {
            return Ok(true);
        }
        let v = self.snapshot(g)?;
        Ok(g.db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM nodes WHERE id=? AND visible=1 AND src=? AND op=?)",
            )?
            .query_row(params![self.node, v.seq, v.op], |r| r.get(0))?)
    }
    pub fn size(&self) -> Result<u64> {
        Ok(self.snapshot(&*self.guard()?)?.file.size)
    }
    pub fn mime(&self) -> Result<String> {
        Ok(self
            .snapshot(&*self.guard()?)?
            .file
            .media
            .as_ref()
            .map_or_else(String::new, |m| m.mime.clone()))
    }
    pub(super) fn blob(
        &self,
        request: &Request,
        part: Part,
        fetched: &mut u64,
    ) -> FetchResult<Vec<u8>> {
        self.blob_with_cancel(request, part, fetched, None)
    }
    pub(super) fn blob_with_cancel(
        &self,
        request: &Request,
        part: Part,
        fetched: &mut u64,
        cancel: Option<&crate::CancelToken>,
    ) -> FetchResult<Vec<u8>> {
        let thumb = matches!(part, Part::Thumb);
        loop {
            let g = self.vault.resume(request)?;
            let f = &self.snapshot(&g)?.file;
            let id = part.id(f)?;
            let vault = *g.header()?.vault_id();
            match self.vault.blob_reads.open(&g, &id)? {
                Some(local) => {
                    let version = g.queries.track(self.state(&g)?.version.clone());
                    #[cfg(test)]
                    let path = g.index_path.clone();
                    drop(g);
                    #[cfg(test)]
                    crate::tests::local_io(&path);
                    let mut bytes = Vec::new();
                    (&local.file)
                        .take(ssync_net::MAX_FRAMED_BLOB_BYTES as u64 + 1)
                        .read_to_end(&mut bytes)?;
                    let integrity = if bytes.len() > ssync_net::MAX_FRAMED_BLOB_BYTES {
                        Err(corrupt("oversized cached blob"))
                    } else {
                        fmt::verify_blob_id(&bytes, &id).map_err(Into::into)
                    };
                    if let Err(e) = integrity {
                        drop(version);
                        self.vault.work(
                            request,
                            |_| Ok(()),
                            |disk, (), _| {
                                if let Some(now) = disk.open_local(&id)? {
                                    let (dev, ino, _) = inode(&now)?;
                                    if local.lease.inode == (dev, ino) {
                                        disk.unlink(&id, &self.vault.blob_reads, Removal::Damaged)?;
                                    }
                                }
                                Ok(())
                            },
                            |_, ()| Ok(()),
                        )?;
                        return Err(FetchError::File(e));
                    }
                    // The ciphertext belongs to its digest, not to this manifest's slot.
                    let plain = part
                        .open(&version.file, &vault, &bytes)
                        .map_err(FetchError::File)?;
                    drop(version);
                    drop(local);
                    let g = self.vault.resume(request)?;
                    // An obsolete reader still uses its local blob, but must not
                    // promote a chunk or thumbnail reused by a visible file.
                    if !self.counts_as_use(&g, request)?
                        && g.db
                            .prepare_cached(
                                "SELECT EXISTS(SELECT 1 FROM chunks c JOIN nodes n ON n.id=c.node
                             WHERE c.blob=?1 AND n.visible=1) OR
                             EXISTS(SELECT 1 FROM nodes WHERE thumb=?1 AND visible=1)",
                            )?
                            .query_row([id], |r| r.get::<_, bool>(0))?
                    {
                        return Ok(plain);
                    }
                    let time = next_use(&g.clock)?;
                    self.vault
                        .credit(g, crate::work::Credit::Used(id), time, false)?;
                    return Ok(plain);
                }
                None => {
                    let stale: bool =
                        g.db.prepare_cached("SELECT EXISTS(SELECT 1 FROM local WHERE blob=?)")?
                            .query_row([id], |r| r.get(0))?;
                    if stale {
                        drop(g);
                        self.vault.work(
                            request,
                            |_| Ok(()),
                            |disk, (), _| {
                                if disk.open_local(&id)?.is_none() {
                                    disk.db
                                        .prepare_cached("DELETE FROM local WHERE blob=?")?
                                        .execute([id])?;
                                    let mut state = disk.inventory.0.borrow_mut();
                                    state.unpersisted[usize::from(id[0])] = true;
                                    state.walked.remove(&id[0]);
                                }
                                Ok(())
                            },
                            |_, ()| Ok(()),
                        )?;
                        continue;
                    }
                }
            }
            let size = part.stored_len(f)?;
            let _claim = crate::space::Claim::acquire(
                &self.vault.space,
                g.blobs.parent().ok_or_else(|| corrupt("cache path"))?,
                size,
            )?;
            // Every endpoint change bumps the epoch, so within the request's epoch its
            // (possibly disposable) remote is that endpoint; a fixed reader past a
            // reconfiguration follows the new one.
            let epoch = g.0.epoch;
            let remote = if epoch == request.epoch {
                request.remote.clone()
            } else {
                g.endpoint()?
            };
            drop(g);
            let mut received = 0u64;
            let check = || {
                if let Some(c) = cancel {
                    c.check()?;
                }
                if self.vault.resume(request)?.0.epoch != epoch {
                    return Err(SsyncError::Cancelled);
                }
                Ok(())
            };
            let sleep = |delay| match cancel {
                Some(c) => c.sleep(delay),
                None => {
                    std::thread::sleep(delay);
                    Ok(())
                }
            };
            let bytes = self.vault.remote_read_backoff(check, sleep, || {
                // Neither thumb lengths nor compressed frame lengths are known before
                // the reply, so every body is paced by the wire bytes actually received
                // rather than by the part's worst-case stored length. The space claim
                // above still reserves that worst case on disk.
                check()?;
                self.vault.admit_transfer(request)?;
                let (reply, n) = ssync_net::get_blob_counted(&*remote, &id);
                received = received.saturating_add(n);
                self.vault.limits.download.charge(n, check)?;
                Ok(reply)
            });
            let bytes = match bytes {
                Err(SsyncError::Cancelled)
                    if matches!(request.scope, crate::RequestScope::FixedReader) =>
                {
                    continue;
                }
                result => result?,
            };
            let stored = bytes.as_ref().ok().map(|b| b.len() as u64);
            let verified = bytes
                .as_ref()
                .map_or(Ok(()), |b| fmt::verify_blob_id(b, &id));
            let result = self.vault.work(
                request,
                |g| {
                    // A fixed reader survives reconfiguration, its previous reply doesn't.
                    Ok(if epoch == g.0.epoch {
                        Some((
                            self.state(g)?.version.clone(),
                            self.counts_as_use(g, request)?,
                        ))
                    } else {
                        None
                    })
                },
                |disk, version, stop| {
                    let Some((version, current)) = version else {
                        return Ok(None);
                    };
                    let opened = (|| -> FetchResult<_> {
                        *fetched = fetched.saturating_add(received);
                        let bytes = bytes.map_err(|e| match e {
                            ssync_net::RemoteError::NotFound
                            | ssync_net::RemoteError::HashMismatch => FetchError::File(e.into()),
                            _ => FetchError::Call(e.into()),
                        })?;
                        verified.map_err(|e| FetchError::File(e.into()))?;
                        let plain = part
                            .open(&version.file, &vault, &bytes)
                            .map_err(FetchError::File)?;
                        crate::work::check(stop)?;
                        if disk.publish(&id, &bytes, thumb, current)? {
                            request.stored(bytes.len());
                        }
                        Ok(plain)
                    })();
                    Ok(Some(opened))
                },
                |g, r| {
                    // Thumbnails have no recorded length; the largest seen sizes later windows.
                    if let (true, Some(stored), Some(Ok(_))) = (thumb, stored, &r) {
                        g.focus.observe(stored);
                    }
                    Ok(r)
                },
            )?;
            if let Some(result) = result {
                return result;
            }
        }
    }
    /// Fetches every chunk and writes the plaintext in file order, verifying the
    /// whole-file hash at the end. `width > 1` runs a bounded read-ahead window of
    /// chunk fetches (CLIENT_API §7.1): fetches may complete out of order, but each
    /// chunk is written as soon as it and every earlier chunk have arrived, so an
    /// interrupted export leaves exactly the verified prefix on disk.
    pub(super) fn whole(
        &self,
        request: &Request,
        mut write: impl Write,
        fetched: &mut u64,
        width: usize,
    ) -> FetchResult<()> {
        let count = {
            let g = self.vault.resume(request)?;
            self.snapshot(&g)?.file.chunk_count()?
        };
        let width = width.max(1);
        let mut hash = blake3::Hasher::new();
        let mut start = 0u64;
        while start < count {
            if width == 1 {
                let plain = self.blob(request, Part::Chunk(start), fetched)?;
                hash.update(&plain);
                write.write_all(&plain)?;
                start += 1;
                continue;
            }
            let end = (start + width as u64).min(count);
            let mut received = vec![0u64; (end - start) as usize];
            let result = std::thread::scope(|scope| -> FetchResult<()> {
                let handles: Vec<_> = (start..end)
                    .zip(received.iter_mut())
                    .map(|(i, got)| scope.spawn(move || self.blob(request, Part::Chunk(i), got)))
                    .collect();
                for handle in handles {
                    let plain = handle
                        .join()
                        .unwrap_or_else(|e| std::panic::resume_unwind(e))?;
                    hash.update(&plain);
                    write.write_all(&plain)?;
                }
                Ok(())
            });
            *fetched = fetched.saturating_add(received.iter().sum::<u64>());
            result?;
            start = end;
        }
        let g = self.vault.resume(request)?;
        let credit = self.snapshot(&g)?.verified(hash.finalize().as_bytes())?;
        self.vault.credit(
            g,
            credit,
            0,
            matches!(request.scope, crate::RequestScope::PinWork(_)),
        )?;
        Ok(())
    }
    pub fn read_interruptible(
        &self,
        offset: u64,
        len: u32,
        stop: Arc<ssync_net::TransportInterrupt>,
    ) -> Result<Vec<u8>> {
        let mut request = self.guard()?.request()?;
        if let Some(remote) = request.remote.disposable(stop.clone()) {
            request.remote = remote;
        }
        request.scope = crate::RequestScope::FixedReader;
        if stop.is_interrupted() {
            return Err(SsyncError::Cancelled);
        }
        let result = self.range(&request, offset, len, true);
        self.vault.finish(&request, result)
    }
    pub fn read(&self, offset: u64, len: u32) -> Result<Vec<u8>> {
        let mut request = self.guard()?.request()?;
        request.scope = crate::RequestScope::FixedReader;
        let result = self.range(&request, offset, len, true);
        self.vault.finish(&request, result)
    }
    fn range(
        &self,
        request: &Request,
        offset: u64,
        len: u32,
        verify_whole: bool,
    ) -> Result<Vec<u8>> {
        check_len(len)?;
        let len = u64::from(len);
        let (size, ranges) = {
            let g = self.vault.resume(request)?;
            let f = &self.snapshot(&g)?.file;
            (f.size, f.chunks_with_ranges(offset, len)?)
        };
        let end = offset.saturating_add(len).min(size);
        let mut out = Vec::new();
        out.try_reserve_exact(end.saturating_sub(offset) as usize)
            .map_err(|_| SsyncError::Io("cannot allocate read buffer".into()))?;
        for (i, r) in ranges {
            let plain = self.blob(request, Part::Chunk(i), &mut 0)?;
            out.extend_from_slice(
                &plain
                    [offset.saturating_sub(r.start) as usize..(end.min(r.end) - r.start) as usize],
            );
        }
        if verify_whole && ((offset == 0 && end == size) || size == 0) {
            let hash = fmt::content_hash(&out);
            let g = self.vault.resume(request)?;
            let credit = self.snapshot(&g)?.verified(&hash)?;
            self.vault.credit(g, credit, 0, false)?;
        }
        Ok(out)
    }
    pub fn read_next(&self, len: u32) -> Result<Vec<u8>> {
        let mut request = self.guard()?.request()?;
        request.scope = crate::RequestScope::FixedReader;
        loop {
            let offset = self.state(&*self.vault.resume(&request)?)?.offset;
            let result = self.range(&request, offset, len, false);
            let out = self.vault.finish(&request, result)?;
            let mut hash = {
                let g = self.vault.resume(&request)?;
                let st = self.state(&g)?;
                if st.offset != offset {
                    continue;
                }
                st.hash.clone()
            };
            hash.update(&out);
            let mut g = self.vault.resume(&request)?;
            let state = self.state(&g)?;
            if offset != state.offset {
                continue;
            }
            let next = offset + out.len() as u64;
            if next == state.version.file.size {
                let credit = state.version.verified(hash.finalize().as_bytes())?;
                self.vault.credit(g, credit, 0, false)?;
                g = self.vault.resume(&request)?;
                if self.state(&g)?.offset != offset {
                    continue;
                }
            }
            let state = g
                .readers
                .open
                .get_mut(&self.slot)
                .ok_or(SsyncError::Locked)?;
            state.offset = next;
            state.hash = hash;
            return Ok(out);
        }
    }
}
fn check_len(len: u32) -> Result<()> {
    if len > 16 * 1024 * 1024 {
        Err(SsyncError::InvalidArgument("read exceeds 16 MiB".into()))
    } else {
        Ok(())
    }
}
impl Vault {
    fn finish<T>(&self, request: &Request, result: Result<T>) -> Result<T> {
        let _session = self.resume(request)?;
        result
    }
    pub(super) fn reader(&self, request: &Request, id: &Id) -> Result<FileReader> {
        let g = self.resume(request)?;
        let revision = g.cursor()?;
        // Cache immutable authenticated frames. Track all key-bearing temporaries
        // through installation of the handle (and through failure cleanup).
        let keys = g.queries.track((
            g.master()?.log_key(),
            *g.header()?.vault_id(),
            g.readers.source.clone(),
        ));
        #[cfg(test)]
        let path = g.index_path.clone();
        drop(g);
        let (version, frame) = self.point_query(|db, _| {
            #[cfg(test)]
            crate::tests::source_io(&path);
            require(db, id, NodeKind::File)?;
            let (seq, op) = db
                .prepare_cached("SELECT src,op FROM nodes WHERE id=?")?
                .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            let frame = match &keys.2 {
                Some((cached, frame)) if *cached == seq => frame.clone(),
                _ => {
                    let (rid, bytes): (Id, Vec<u8>) = db
                        .prepare_cached("SELECT rid,payload FROM seen WHERE seq=?")?
                        .query_row([seq], |r| Ok((r.get(0)?, r.get(1)?)))?;
                    Arc::new(fmt::open_record(&keys.0, &keys.1, &rid, &bytes)?)
                }
            };
            Ok((
                Version {
                    seq,
                    op,
                    file: record_file(&frame, op)?.clone(),
                },
                frame,
            ))
        })?;
        let mut g = self.resume(request)?;
        g.readers.source = Some((version.seq, frame));
        let slot = g.readers.next;
        g.readers.next += 1;
        g.readers.open.insert(
            slot,
            ReadState {
                version: Arc::new(version),
                offset: 0,
                hash: blake3::Hasher::new(),
            },
        );
        Ok(FileReader {
            vault: self.clone(),
            session: g.session_id.clone(),
            node: *id,
            revision,
            slot,
        })
    }
    pub fn open_file(&self, id: String) -> Result<FileReader> {
        let mut request = self.unlocked()?.request()?;
        request.scope = crate::RequestScope::FixedReader;
        self.reader(&request, &parse(&id)?)
    }

    /// Batch-read and authenticate up to 256 small single-chunk files (`< 64 KiB`
    /// stored ciphertext or empty) in memory using `POST /v1/blobs/fetch-batch`
    /// (with local blob-cache short-circuiting and zero SQLCipher write-lock churn).
    /// Entries that are larger, multi-chunk, or require single-blob fallback (e.g.
    /// when the server lacks `fetch_batch` or truncates a batch reply) return `None`
    /// at their corresponding index so the caller can stream them via `open_file`.
    pub fn read_small_files_batch(
        &self,
        ids: &[String],
    ) -> Result<Vec<Option<zeroize::Zeroizing<Vec<u8>>>>> {
        const MICRO_CAP: u64 = 64 * 1024;
        const BATCH_BYTE_CAP: u64 = 4 * 1024 * 1024;

        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut request = self.unlocked()?.request()?;
        request.scope = crate::RequestScope::FixedReader;

        let (keys, cache_fd, batch_supported) = {
            let g = self.resume(&request)?;
            let supported = g.focus.fetch_batch != Some(false);
            let cache_fd = g.cache_fd.try_clone()?;
            let keys = g.queries.track((g.master()?.log_key(), *g.header()?.vault_id()));
            (keys, cache_fd, supported)
        };
        let vault_id = keys.1;

        let parsed_ids: Vec<Id> = ids.iter().map(|s| parse(s)).collect::<Result<_>>()?;
        let metas: Vec<Option<(FileInfo, Hash, u64)>> = self.point_query(|db, _| {
            let mut frames: HashMap<u64, Arc<fmt::LogRecord>> = HashMap::new();
            let mut out = Vec::with_capacity(parsed_ids.len());
            for node_id in &parsed_ids {
                require(db, node_id, NodeKind::File)?;
                let (seq, op): (u64, usize) = db
                    .prepare_cached("SELECT src,op FROM nodes WHERE id=?")?
                    .query_row([node_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
                let frame = match frames.get(&seq) {
                    Some(f) => f.clone(),
                    None => {
                        let (rid, bytes): (Id, Vec<u8>) = db
                            .prepare_cached("SELECT rid,payload FROM seen WHERE seq=?")?
                            .query_row([seq], |r| Ok((r.get(0)?, r.get(1)?)))?;
                        let opened = Arc::new(fmt::open_record(&keys.0, &keys.1, &rid, &bytes)?);
                        frames.insert(seq, opened.clone());
                        opened
                    }
                };
                let file = record_file(&frame, op)?.clone();
                if file.size == 0 {
                    out.push(Some((file, [0u8; 32], 0)));
                    continue;
                }
                let chunks = file.chunk_count().unwrap_or(2);
                if chunks != 1 {
                    out.push(None);
                    continue;
                }
                let stored_max = Part::Chunk(0).stored_len(&file)?;
                if stored_max >= MICRO_CAP {
                    out.push(None);
                    continue;
                }
                let blob_id = Part::Chunk(0).id(&file)?;
                out.push(Some((file, blob_id, stored_max)));
            }
            Ok(out)
        })?;
        drop(keys);

        let mut results: Vec<Option<zeroize::Zeroizing<Vec<u8>>>> =
            (0..ids.len()).map(|_| None).collect();
        let mut need_remote: Vec<(usize, FileInfo, Hash, u64)> = Vec::new();

        let local_blobs_dir = blobdir::dir(&cache_fd, "blobs", false)?;
        for (idx, meta) in metas.into_iter().enumerate() {
            let Some((file, blob_id, stored_max)) = meta else {
                continue;
            };
            if file.size == 0 {
                if blake3::hash(&[]).as_bytes().as_slice() != file.content_hash.as_slice() {
                    return Err(corrupt("whole-file hash mismatch"));
                }
                results[idx] = Some(zeroize::Zeroizing::new(Vec::new()));
                continue;
            }
            // Check local encrypted cache directly without taking SQLite write locks.
            let mut opened_cached = None;
            if let Some(base) = &local_blobs_dir {
                let hex_name = hex::encode(blob_id);
                if let Some(shard) = blobdir::dir(base, &hex_name[..2], false)?
                    && let Some(mut f) = blobdir::open(&shard, &hex_name)?
                {
                    let mut raw = Vec::new();
                    if f.read_to_end(&mut raw).is_ok()
                        && (raw.len() as u64) <= stored_max
                        && fmt::verify_blob_id(&raw, &blob_id).is_ok()
                        && let Ok(plain) = Part::Chunk(0).open(&file, &vault_id, &raw)
                        && plain.len() as u64 == file.size
                        && blake3::hash(&plain).as_bytes().as_slice()
                            == file.content_hash.as_slice()
                    {
                        opened_cached = Some(zeroize::Zeroizing::new(plain));
                    }
                }
            }
            if let Some(plain) = opened_cached {
                results[idx] = Some(plain);
            } else if batch_supported {
                need_remote.push((idx, file, blob_id, stored_max));
            }
        }

        if need_remote.is_empty() {
            return Ok(results);
        }

        let mut cursor = 0usize;
        while cursor < need_remote.len() {
            let mut unique_ids: Vec<Hash> = Vec::new();
            let mut unique_set: std::collections::HashSet<Hash> = std::collections::HashSet::new();
            let mut claimed_bytes = 0u64;
            let batch_start = cursor;
            while cursor < need_remote.len() {
                let (_, _, blob_id, stored_max) = &need_remote[cursor];
                let is_new = !unique_set.contains(blob_id);
                if is_new {
                    if unique_ids.len() >= ssync_net::MAX_BATCH_FETCH_IDS {
                        break;
                    }
                    if !unique_ids.is_empty() && claimed_bytes + *stored_max > BATCH_BYTE_CAP {
                        break;
                    }
                    unique_set.insert(*blob_id);
                    unique_ids.push(*blob_id);
                    claimed_bytes += *stored_max;
                }
                cursor += 1;
            }
            let slice = &need_remote[batch_start..cursor];
            let reply = self.remote_read_checked(
                || self.resume(&request).map(|_| ()),
                || {
                    self.admit_transfer(&request)?;
                    let (reply, bytes) =
                        ssync_net::fetch_blobs_batch_counted(&*request.remote, &unique_ids);
                    self.limits
                        .download
                        .charge(bytes, || self.resume(&request).map(|_| ()))?;
                    Ok(reply)
                },
            )?;
            let reply = match reply {
                Ok(r) => r,
                Err(ssync_net::RemoteError::NotFound) => {
                    self.resume(&request)?.focus.fetch_batch = Some(false);
                    return Ok(results);
                }
                Err(e) => return Err(e.into()),
            };
            self.resume(&request)?.focus.fetch_batch = Some(true);

            let mut wire_map: HashMap<Hash, Vec<u8>> = HashMap::with_capacity(reply.items.len());
            for item in reply.items {
                if !unique_set.contains(&item.id) {
                    return Err(corrupt("unsolicited batch item"));
                }
                if let Some(bytes) = item.bytes {
                    fmt::verify_blob_id(&bytes, &item.id)?;
                    wire_map.insert(item.id, bytes);
                }
            }

            for (idx, file, blob_id, stored_max) in slice {
                let Some(cipher) = wire_map.get(blob_id) else {
                    // Missing or truncated by server response ceiling: leave `None`
                    // so the caller's single-file path handles or reports it cleanly.
                    continue;
                };
                if cipher.len() as u64 > *stored_max {
                    return Err(corrupt("oversized batch chunk"));
                }
                let plain = Part::Chunk(0).open(file, &vault_id, cipher)?;
                if plain.len() as u64 != file.size
                    || blake3::hash(&plain).as_bytes().as_slice() != file.content_hash.as_slice()
                {
                    return Err(corrupt("whole-file hash mismatch"));
                }
                results[*idx] = Some(zeroize::Zeroizing::new(plain));
            }
        }

        Ok(results)
    }
    pub(super) fn reader_from_version(
        &self,
        request: &Request,
        id: Id,
        seq: u64,
        op: usize,
        file: FileInfo,
    ) -> Result<FileReader> {
        let mut g = self.resume(request)?;
        let revision = g.cursor()?;
        let slot = g.readers.next;
        g.readers.next += 1;
        g.readers.open.insert(
            slot,
            ReadState {
                version: Arc::new(Version { seq, op, file }),
                offset: 0,
                hash: blake3::Hasher::new(),
            },
        );
        Ok(FileReader {
            vault: self.clone(),
            session: g.session_id.clone(),
            node: id,
            revision,
            slot,
        })
    }
    pub(super) fn read_reader_thumb(&self, reader: &FileReader) -> Result<Option<Vec<u8>>> {
        let mut request = reader.guard()?.request()?;
        request.scope = crate::RequestScope::FixedReader;
        if reader
            .snapshot(&*self.resume(&request)?)?
            .file
            .thumb
            .is_none()
        {
            return Ok(None);
        }
        let result = reader
            .blob(&request, Part::Thumb, &mut 0)
            .map(Some)
            .map_err(Into::into);
        self.finish(&request, result)
    }
    pub(super) fn export_reader(
        &self,
        reader: FileReader,
        dest_path: String,
        width: usize,
    ) -> Result<()> {
        let g = reader.guard()?;
        let roots = [
            crate::export::identity(&g.0.locks[0].dir)?,
            crate::export::identity(&g.cache_fd)?,
        ];
        let mut request = g.request()?;
        request.scope = crate::RequestScope::FixedReader;
        let mut dest = crate::export::Destination::create(Path::new(&dest_path), roots)?;
        drop(g);
        let result = reader
            .whole(&request, dest.file(), &mut 0, width)
            .map_err(Into::into);
        let result = self.finish(&request, result);
        dest.finish(result)
    }
    fn current_reader(&self, id: &str, len: u32) -> Result<(FileReader, Request)> {
        let request = self.unlocked()?.request()?;
        check_len(len)?;
        self.current_reader_for(request, parse(id)?)
    }
    fn current_reader_for(&self, mut request: Request, id: Id) -> Result<(FileReader, Request)> {
        let reader = self.reader(&request, &id)?;
        let g = self.resume(&request)?;
        let v = &g.readers.open[&reader.slot].version;
        request.scope = crate::RequestScope::CurrentFile {
            revision: reader.revision,
            id,
            seq: v.seq,
            op: v.op,
        };
        Ok((reader, request))
    }
    pub fn read_file(&self, id: String, offset: u64, len: u32) -> Result<Vec<u8>> {
        let (r, request) = self.current_reader(&id, len)?;
        let result = r.range(&request, offset, len, true);
        self.finish(&request, result)
    }
    /// Prefetch one independently authenticated part per file. Never groups two
    /// parts of a file (traffic-analysis boundary). Missing/truncated/unsupported
    /// replies fall back through the ordinary verified reader, not raw cache bytes.
    pub(super) fn prefetch_parts(
        &self,
        request: &Request,
        parts: &[(&FileReader, Part, &Request)],
        fetched: &mut u64,
        batch: Batch,
    ) -> Result<Vec<Id>> {
        let g = self.resume(request)?;
        let cache = g
            .blobs
            .parent()
            .ok_or_else(|| corrupt("cache path"))?
            .to_path_buf();
        let mut wanted = Vec::new();
        let mut reserve = 0;
        for &(reader, part, part_request) in parts.iter().take(batch.width) {
            let f = &reader.snapshot(&g)?.file;
            let id = part.id(f)?;
            if g.open_local(&id)?.is_some() || wanted.iter().any(|(_, _, other, _)| *other == id) {
                continue;
            }
            let size = match part {
                Part::Thumb => batch.thumb_unit,
                Part::Chunk(_) => part.stored_len(f)?,
            };
            if reserve + size > batch.max_bytes {
                continue;
            }
            reserve += size;
            wanted.push((reader, part, id, part_request));
        }
        if wanted.len() < 2 {
            return Ok(Vec::new());
        }
        let mut claim = crate::space::Claim::acquire(&self.space, &cache, reserve)?;
        let vault = *g.header()?.vault_id();
        drop(g);
        let ids: Vec<_> = wanted.iter().map(|(_, _, id, _)| *id).collect();
        let reply = self.remote_read_checked(
            || self.resume(request).map(|_| ()),
            || {
                for &(_, _, _, part_request) in &wanted {
                    self.resume(part_request)?;
                }
                self.admit_transfer(request)?;
                let (reply, bytes) = ssync_net::fetch_blobs_batch_counted(&*request.remote, &ids);
                *fetched = fetched.saturating_add(bytes);
                self.limits
                    .download
                    .charge(bytes, || self.resume(request).map(|_| ()))?;
                Ok(reply)
            },
        )?;
        let reply = match reply {
            Ok(reply) => reply,
            Err(ssync_net::RemoteError::NotFound) => {
                // A plain v1 server: later thumbnail windows stay at `WINDOW`.
                self.resume(request)?.focus.fetch_batch = Some(false);
                return Ok(Vec::new());
            }
            Err(e) => return Err(e.into()),
        };
        if reply.items.len() > wanted.len() {
            return Err(corrupt("batch item count"));
        }
        let mut seen = std::collections::HashSet::new();
        let mut verified = Vec::new();
        let mut actual = 0;
        let mut largest_thumb = 0;
        for item in reply.items {
            let Some(&(reader, part, id, part_request)) =
                wanted.iter().find(|(_, _, id, _)| *id == item.id)
            else {
                return Err(corrupt("unsolicited batch item"));
            };
            if !seen.insert(item.id) {
                return Err(corrupt("duplicate batch item"));
            }
            let Some(bytes) = item.bytes else { continue };
            let version = {
                let g = self.resume(part_request)?;
                g.queries.track(reader.state(&g)?.version.clone())
            };
            let len = bytes.len() as u64;
            if len > part.stored_len(&version.file)?
                || fmt::verify_blob_id(&bytes, &id).is_err()
                || part.open(&version.file, &vault, &bytes).is_err()
            {
                continue;
            }
            actual += len;
            let thumb = matches!(part, Part::Thumb);
            if thumb {
                largest_thumb = largest_thumb.max(len);
            }
            verified.push((reader.node, part_request, id, thumb, bytes));
        }
        {
            let mut g = self.resume(request)?;
            g.focus.fetch_batch = Some(true);
            g.focus.observe(largest_thumb);
        }
        claim.resize(&cache, actual)?;
        let mut completed = Vec::new();
        for (node, part_request, id, thumb, bytes) in verified {
            self.work(
                part_request,
                |_| Ok(()),
                |disk, (), stop| {
                    crate::work::check(stop)?;
                    if disk.publish(&id, &bytes, thumb, true)? {
                        part_request.stored(bytes.len());
                    }
                    Ok(())
                },
                |_, ()| Ok(()),
            )?;
            completed.push(node);
        }
        Ok(completed)
    }

    /// Drain one bounded thumbnail dispatch window, reselecting tiers on every call.
    /// In-flight bytes may be cached after navigation; results carry the dispatch
    /// revision, so the host must discard stale UI results (never undo cache work).
    /// One call dispatches at most four same-tier files.
    pub fn thumbnail_step(&self, owner: String) -> Result<Vec<crate::focus::ThumbnailResult>> {
        self.thumbnail_window(&owner, Window::Files(crate::focus::WINDOW))
    }

    /// `thumbnail_step` sized by payload rather than file count. One call
    /// dispatches as many same-tier files as `max_bytes` admits at the largest
    /// authenticated thumbnail ciphertext seen this session (1 MiB + 41 bytes
    /// initially) plus its reply frame, capped at one batch reply (32 MiB) and
    /// request (256 IDs), with the estimate also limited by cache headroom.
    /// Unknown sizes and per-file fallback can exceed the dispatch estimate;
    /// publication requires space for the actual accepted ciphertext. Until a batch reply confirms the route the
    /// window stays at four files, so a plain v1 server's per-file fallback is
    /// bounded as before. A budget below one thumbnail still dispatches one; the
    /// space claim decides. Tier fairness, preemption and fallback are those of
    /// `thumbnail_step`.
    pub fn thumbnail_step_budgeted(
        &self,
        owner: String,
        max_bytes: u64,
    ) -> Result<Vec<crate::focus::ThumbnailResult>> {
        self.thumbnail_window(&owner, Window::Bytes(max_bytes))
    }

    fn thumbnail_window(
        &self,
        owner: &str,
        window: Window,
    ) -> Result<Vec<crate::focus::ThumbnailResult>> {
        let lane = self.unlocked()?.focus.thumb_lane.clone();
        let _lane = lane.try_lock().map_err(|_| SsyncError::Cancelled)?;
        let (request, revision, ids, foreground_tier, batch) = {
            let mut g = self.unlocked()?;
            if g.focus.owner.as_deref() != Some(owner) {
                return Err(SsyncError::Cancelled);
            }
            let mut foreground = Vec::new();
            let mut background = Vec::new();
            let mut vanished = Vec::new();
            for demand in &g.focus.thumbnails {
                let id = demand.id;
                // A sync can remove a pending node without a navigation update.
                match require(&g.db, &id, NodeKind::File) {
                    Ok(()) => (),
                    Err(SsyncError::NotFound | SsyncError::InvalidArgument(_)) => {
                        vanished.push(id);
                        continue;
                    }
                    Err(e) => return Err(e),
                }
                if demand.displayed && crate::focus::foreground(&g.db, id, g.focus.folder)? {
                    foreground.push(id);
                } else {
                    background.push(id);
                }
            }
            g.focus.thumbnails.retain(|d| !vanished.contains(&d.id));
            let fg = !foreground.is_empty()
                && (!g.focus.thumb_fair.background_due() || background.is_empty());
            let batch = match window {
                Window::Files(width) => Batch {
                    width,
                    max_bytes: crate::focus::WINDOW_BYTES,
                    thumb_unit: crate::focus::THUMB_STORED,
                },
                Window::Bytes(budget) => {
                    let unit = g.focus.thumb_unit();
                    // A thumbnail has no recorded length, so the window also shrinks
                    // to the space above in-flight claims and the reserve.
                    let headroom = g
                        .blobs
                        .parent()
                        .ok_or_else(|| corrupt("cache path"))
                        .and_then(|cache| crate::space::headroom(&self.space, cache))
                        .unwrap_or(u64::MAX);
                    Batch {
                        width: crate::focus::window(budget, headroom, unit, g.focus.fetch_batch),
                        max_bytes: crate::focus::window_bytes(budget),
                        thumb_unit: unit,
                    }
                }
            };
            let ids: Vec<_> = if fg { foreground } else { background }
                .into_iter()
                .take(batch.width)
                .collect();
            (g.request()?, g.focus.revision, ids, fg, batch)
        };
        let readers = ids
            .iter()
            .map(|&id| self.current_reader_for(request.clone(), id))
            .collect::<Result<Vec<_>>>()?;
        let mut parts = Vec::new();
        for (reader, current) in &readers {
            if reader
                .snapshot(&*self.resume(&request)?)?
                .file
                .thumb
                .is_some()
            {
                parts.push((reader, Part::Thumb, current));
            }
        }
        if self.resume(&request)?.focus.owner.as_deref() != Some(owner) {
            return Err(SsyncError::Cancelled);
        }
        self.prefetch_parts(&request, &parts, &mut 0, batch)?;
        let mut out = Vec::new();
        for (id, (reader, current)) in ids.iter().zip(&readers) {
            let has_thumb = {
                let g = self.resume(current)?;
                if g.focus.owner.as_deref() != Some(owner) {
                    return Err(SsyncError::Cancelled);
                }
                reader.snapshot(&g)?.file.thumb.is_some()
            };
            let (bytes, failed) = if has_thumb {
                match reader.blob(current, Part::Thumb, &mut 0) {
                    Ok(bytes) => (Some(bytes), false),
                    Err(FetchError::File(_)) => (None, true),
                    Err(FetchError::Call(e)) => return Err(e),
                }
            } else {
                (None, false)
            };
            self.resume(current)?;
            out.push(crate::focus::ThumbnailResult {
                id: hex::encode(id),
                revision,
                bytes,
                failed,
            });
        }
        if !ids.is_empty() {
            let _ = self.work(
                &request,
                |_| Ok(()),
                |disk, (), _| disk.flush_settled_shards(),
                |_, ()| Ok(()),
            );
        }
        let mut g = self.resume(&request)?;
        if !ids.is_empty() {
            g.focus.thumb_fair.served(foreground_tier);
        }
        if g.focus.owner.as_deref() != Some(owner) {
            return Err(SsyncError::Cancelled);
        }
        for (_, current) in &readers {
            g.check_scope(&current.scope)?;
        }
        if g.focus.revision == revision {
            g.focus.thumbnails.retain(|d| !ids.contains(&d.id));
        }
        Ok(out)
    }

    pub fn thumbnail(&self, id: String) -> Result<Option<Vec<u8>>> {
        let (reader, request) = self.current_reader(&id, 0)?;
        if reader
            .snapshot(&*self.resume(&request)?)?
            .file
            .thumb
            .is_none()
        {
            return Ok(None);
        }
        let result = reader
            .blob(&request, Part::Thumb, &mut 0)
            .map(Some)
            .map_err(Into::into);
        self.finish(&request, result)
    }
    pub fn export_file(&self, id: String, dest_path: String) -> Result<()> {
        self.export_with_width(id, dest_path, 1)
    }

    /// Like `export_file`, with bounded concurrent fetches and ordered writes.
    pub fn export_file_parallel(&self, id: String, dest_path: String) -> Result<()> {
        self.export_with_width(id, dest_path, EXPORT_READAHEAD)
    }

    pub fn export_file_interruptible(
        &self,
        id: String,
        dest_path: String,
        stop: Arc<ssync_net::TransportInterrupt>,
    ) -> Result<()> {
        self.export_with_stop(id, dest_path, 1, Some(stop))
    }
    fn export_with_width(&self, id: String, dest_path: String, width: usize) -> Result<()> {
        self.export_with_stop(id, dest_path, width, None)
    }
    fn export_with_stop(
        &self,
        id: String,
        dest_path: String,
        width: usize,
        stop: Option<Arc<ssync_net::TransportInterrupt>>,
    ) -> Result<()> {
        let reader = self.open_file(id)?;
        let g = reader.guard()?;
        let roots = [
            crate::export::identity(&g.0.locks[0].dir)?,
            crate::export::identity(&g.cache_fd)?,
        ];
        let mut request = g.request()?;
        request.scope = crate::RequestScope::FixedReader;
        if let Some(stop) = &stop {
            if stop.is_interrupted() {
                return Err(SsyncError::Cancelled);
            }
            if let Some(remote) = request.remote.disposable(stop.clone()) {
                request.remote = remote;
            }
        }
        let mut dest = crate::export::Destination::create(Path::new(&dest_path), roots)?;
        drop(g);
        let result = reader
            .whole(&request, dest.file(), &mut 0, width)
            .map_err(Into::into);
        let result = self.finish(&request, result);
        dest.finish(result)
    }
}
