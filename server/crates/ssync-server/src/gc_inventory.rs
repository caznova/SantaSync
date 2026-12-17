//! Bounded, disk-backed, strictly ordered blob inventory for GC seals
//! (storage gate M04/M05). This replaces the previous in-memory `read_dir`
//! walk with two structural guarantees:
//!
//! **Pinned no-follow traversal with mount validation.** The `blobs/` root
//! is captured by a no-follow directory descriptor and identified by device,
//! inode and (on Linux) mount id; shard and leaf directories are opened
//! `O_NOFOLLOW` through the parent descriptor and re-identified against the
//! root, and every blob is opened `O_NOFOLLOW` through the pinned leaf
//! descriptor with its metadata taken from the opened inode (never from a
//! path re-lookup). A shard, leaf or blob swapped to a symlink mid-scan
//! fails the no-follow open and refuses the whole inventory — a later symlink
//! swap can never redirect the walk, and a same-device bind mount of a
//! foreign directory (Linux) fails the mount-id comparison. The enumeration
//! remains a strict validator: only canonical 64-hex blob names of canonical
//! size are accepted, dot files are skipped, and any other entry — foreign
//! name, `.bad` damage mark, symlink, directory at a blob name, misplaced
//! blob, zero-length or oversized file, cross-device entry — refuses the
//! entire inventory instead of yielding a clean-looking partial result. Loose
//! content is not read; committed packed records are verified by the bounded
//! pack scanner. Nothing is repaired. Loose/packed copies of one logical ID
//! count once, and conflicting lengths refuse the seal.
//!
//! **Bounded enumeration and merge.** Records are 40 bytes (id || length),
//! the same encoding as the manifest. Enumeration buffers at most
//! `mem_records` records; a full chunk is sorted and spilled as a run file
//! under the plan's scratch directory, and runs are merged back with a
//! bounded-fanout external merge (FANOUT open streams plus one output),
//! deleting each consumed run as it is exhausted, so live scratch peaks at
//! roughly the inventory size rather than a multiple of it. Enumeration
//! scratch counts against the plan's scratch cap *before* the manifest is
//! written: caps that cannot hold the inventory refuse the work (Quota)
//! instead of enumerating unbounded into memory and bounding only the final
//! manifest. Live descriptors are counted against a watermark (see
//! `fd_watermark`); the merge holds at most FANOUT stream readers, one
//! output writer, and one transient mark page in the caller, so the FD bound
//! is structural, not aspirational.
//!
//! The enumeration itself is deliberately single-worker (one blocking job on
//! the bounded storage pool) — parallel enumeration would multiply descriptor
//! and memory bounds for no ordering benefit, since the output must be one
//! strictly ordered stream.
//!
//! The ordering and refusal policy means a completed enumeration is safe to
//! merge with the strictly increasing retained-union mark stream: the seal
//! (not this module) decides what a candidate means, and a candidate is
//! never a certified-reclaimable claim.

#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd as _;
use std::{
    fs::{self, File},
    io::{BufWriter, Read as _, Write as _},
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use rustix::fs::{Dir, FileType, Mode, OFlags, fstat, open, openat};

use crate::gc::{GcFault, Id};

/// Enumeration chunk bound in records (40 bytes each, 320 KiB by default).
pub(crate) const DEFAULT_MEM_RECORDS: usize = 8192;
/// External merge fanout: at most this many run streams are open at once,
/// plus one output writer (and one transient mark page in the caller).
pub(crate) const FANOUT: usize = 8;
/// Read buffer per merged stream and write buffer per spilled run.
pub(crate) const STREAM_BUF: usize = 64 * 1024;

/// Structural FD accounting: every descriptor this module opens registers
/// here, so tests can assert the bound instead of trusting the code shape.
static LIVE_FDS: AtomicUsize = AtomicUsize::new(0);
static FD_WATERMARK: AtomicUsize = AtomicUsize::new(0);

/// The high-water mark of simultaneously live descriptors opened by this
/// module since the last [`reset_fd_watermark`].
#[cfg(test)]
pub(crate) fn fd_watermark() -> usize {
    FD_WATERMARK.load(Ordering::Relaxed)
}

#[cfg(test)]
pub(crate) fn reset_fd_watermark() {
    FD_WATERMARK.store(0, Ordering::Relaxed);
}

fn register_fd() {
    let live = LIVE_FDS.fetch_add(1, Ordering::AcqRel) + 1;
    FD_WATERMARK.fetch_max(live, Ordering::AcqRel);
}

fn unregister_fd() {
    LIVE_FDS.fetch_sub(1, Ordering::AcqRel);
}

/// A descriptor tracked by the module's FD accounting.
struct Counted(Option<File>);

impl Counted {
    fn new(file: File) -> Self {
        register_fd();
        Self(Some(file))
    }

    /// A duplicated descriptor, tracked separately from the original.
    fn dup(&self) -> std::io::Result<Counted> {
        Ok(Counted::new(
            self.0.as_ref().expect("descriptor present").try_clone()?,
        ))
    }

    /// Take ownership of the descriptor. The accounting slot is released
    /// here; the caller must hand the descriptor to a new tracked owner or
    /// drop it (closing it) without re-registering.
    fn take(mut self) -> File {
        unregister_fd();
        self.0.take().expect("descriptor present")
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        if self.0.is_some() {
            unregister_fd();
        }
    }
}

impl std::ops::Deref for Counted {
    type Target = File;
    fn deref(&self) -> &File {
        self.0.as_ref().expect("descriptor present")
    }
}

/// A directory stream tracked by the module's FD accounting.
struct CountedDir(Dir);

impl CountedDir {
    fn new(file: Counted) -> std::io::Result<Self> {
        let dir = Dir::new(file.take()).map_err(std::io::Error::from)?;
        register_fd();
        Ok(Self(dir))
    }
}

impl Drop for CountedDir {
    fn drop(&mut self) {
        unregister_fd();
    }
}

/// Deterministic race hook for tests: called at named points of the
/// traversal so a test can mutate the namespace between two steps that a
/// real attacker would race. Compiled out of production builds.
///
/// The hook is thread-local, not process-global: libtest runs every test on
/// its own thread and the enumeration is deliberately single-worker, so a
/// hook is visible exactly to the enumeration the test started and can
/// never fire inside (or be cleared under) another test's walk. A shared
/// global here is what made the `mid_scan_*_swap` tests flaky under the
/// full parallel suite (a sibling test's install/clear raced the walk).
/// (Macro invocations carry no rustdoc, so the slot below is plain.)
#[cfg(test)]
type RaceHook = Box<dyn Fn(&str) + Send>;
#[cfg(test)]
thread_local! {
    static RACE_HOOK: std::cell::RefCell<Option<RaceHook>> =
        const { std::cell::RefCell::new(None) };
}

/// Installs a race hook for the current test thread; the guard restores the
/// empty slot even on panic, so a failing test cannot leak its hook.
#[cfg(test)]
struct RaceGuard;

#[cfg(test)]
impl Drop for RaceGuard {
    fn drop(&mut self) {
        RACE_HOOK.with(|slot| *slot.borrow_mut() = None);
    }
}

#[cfg(test)]
fn install_race_hook(hook: RaceHook) -> RaceGuard {
    RACE_HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
    RaceGuard
}

fn race_point(stage: &'static str) {
    #[cfg(test)]
    RACE_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow().as_ref() {
            hook(stage);
        }
    });
    #[cfg(not(test))]
    let _ = stage;
}

fn identity(meta: &rustix::fs::Stat) -> (u64, u64) {
    #[cfg(target_os = "macos")]
    let dev = i64::from(meta.st_dev) as u64;
    #[cfg(target_os = "linux")]
    let dev = meta.st_dev;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let dev = meta.st_dev as u64;
    (dev, meta.st_ino)
}

/// Linux mount id of an open descriptor: same device is not enough, a
/// same-device bind mount is a different mount and must be refused.
#[cfg(target_os = "linux")]
fn fd_mount_id(file: &File) -> anyhow::Result<u64> {
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))
        .map_err(|e| anyhow::anyhow!("cannot read fdinfo: {e}"))?;
    info.lines()
        .find_map(|l| l.strip_prefix("mnt_id:"))
        .ok_or_else(|| anyhow::anyhow!("missing mount ID"))?
        .trim()
        .parse::<u64>()
        .map_err(|e| anyhow::anyhow!("invalid mount ID: {e}"))
}

/// The pinned namespace root: a no-follow directory descriptor for `blobs/`
/// plus its identity, so every later open can be anchored to it.
struct RootPin {
    dir: Counted,
    dev: u64,
    #[cfg(target_os = "linux")]
    mount: u64,
}

fn errno(e: rustix::io::Errno) -> std::io::Error {
    std::io::Error::from(e)
}

impl RootPin {
    fn open(blobs_root: &Path) -> anyhow::Result<Self> {
        let fd = open(
            blobs_root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(errno)
        .map_err(|e| anyhow::anyhow!("cannot pin blobs root: {e}"))?;
        let file = Counted::new(File::from(fd));
        let meta = fstat(&*file).map_err(errno)?;
        anyhow::ensure!(
            FileType::from_raw_mode(meta.st_mode) == FileType::Directory,
            "blobs root is not a directory"
        );
        Ok(Self {
            dev: identity(&meta).0,
            #[cfg(target_os = "linux")]
            mount: fd_mount_id(&file)?,
            dir: file,
        })
    }

    /// Open a child directory no-follow through the pinned root and require
    /// the pinned identity: a regular directory on the pinned device and
    /// mount. A symlink swap fails the no-follow open; a bind mount of a
    /// foreign directory (Linux) fails the mount comparison.
    fn open_dir(&self, name: &str) -> anyhow::Result<Counted> {
        self.open_dir_at(&self.dir, name)
    }

    /// Same, relative to any pinned descriptor (the shard when opening a
    /// leaf), so shard placement is enforced by construction.
    fn open_dir_at(&self, parent: &Counted, name: &str) -> anyhow::Result<Counted> {
        let fd = openat(
            &**parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(errno)
        .map_err(|e| anyhow::anyhow!("cannot pin directory {name:?}: {e}"))?;
        let file = Counted::new(File::from(fd));
        let meta = fstat(&*file).map_err(errno)?;
        anyhow::ensure!(
            FileType::from_raw_mode(meta.st_mode) == FileType::Directory,
            "pinned entry is not a directory"
        );
        anyhow::ensure!(
            identity(&meta).0 == self.dev,
            "pinned directory is on another filesystem"
        );
        #[cfg(target_os = "linux")]
        anyhow::ensure!(
            fd_mount_id(&file)? == self.mount,
            "pinned directory is on another mount"
        );
        Ok(file)
    }

    /// Open a blob entry no-follow through a pinned leaf descriptor and
    /// return its opened-inode size. The metadata is never taken from a path
    /// lookup, so a swap cannot change what is inspected.
    fn open_blob(&self, leaf: &Counted, name: &str) -> anyhow::Result<u64> {
        let fd = openat(
            &**leaf,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(errno)
        .map_err(|e| anyhow::anyhow!("cannot pin blob entry {name:?}: {e}"))?;
        let file = Counted::new(File::from(fd));
        let meta = fstat(&*file).map_err(errno)?;
        anyhow::ensure!(
            FileType::from_raw_mode(meta.st_mode) == FileType::RegularFile,
            "blob entry is not a regular file"
        );
        anyhow::ensure!(
            identity(&meta).0 == self.dev,
            "blob is on another filesystem"
        );
        Ok(meta.st_size as u64)
    }
}

/// One canonical 2-lowercase-hex shard or leaf name -> its byte.
fn parse_hex_byte(name: &str) -> Option<u8> {
    if name.len() != 2 || !name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut out = [0u8; 1];
    hex::decode_to_slice(name, &mut out).ok()?;
    Some(out[0])
}

/// One canonical blob id from an exactly-64-lowercase-hex name.
fn parse_blob_name(name: &str) -> Option<Id> {
    if name.len() != 64 || !name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut out = [0u8; 32];
    hex::decode_to_slice(name, &mut out).ok()?;
    Some(out)
}

/// List the canonical names of width `width` from a pinned directory
/// descriptor, skipping dot files. Any other entry refuses the walk.
fn list_canonical(dir: &mut CountedDir, width: usize) -> Result<Vec<String>, GcFault> {
    let mut names = Vec::new();
    loop {
        match dir.0.next() {
            None => break,
            Some(Err(e)) => return Err(scan_fault(anyhow::anyhow!("directory read failed: {e}"))),
            Some(Ok(entry)) => {
                let raw = entry.file_name();
                let Ok(name) = raw.to_str() else {
                    return Err(scan_fault(anyhow::anyhow!("entry name is not UTF-8")));
                };
                if name.starts_with('.') {
                    continue;
                }
                let canonical = name.len() == width
                    && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
                if !canonical {
                    return Err(scan_fault(anyhow::anyhow!(
                        "unexpected namespace entry {name:?}"
                    )));
                }
                names.push(name.to_owned());
            }
        }
    }
    names.sort();
    Ok(names)
}

/// A sorted run of 40-byte records (id || length) on disk.
struct Run {
    path: PathBuf,
    bytes: u64,
}

struct RunReader {
    file: Counted,
    buf: Vec<u8>,
    pos: usize,
    read_bytes: u64,
    total: u64,
}

impl RunReader {
    fn open(run: &Run) -> Result<Self, GcFault> {
        let file =
            File::open(&run.path).map_err(|_| GcFault::Internal("cannot open inventory run"))?;
        Ok(Self {
            file: Counted::new(file),
            buf: Vec::new(),
            pos: 0,
            read_bytes: 0,
            total: run.bytes,
        })
    }

    fn next(&mut self) -> Result<Option<(Id, u64)>, GcFault> {
        if self.read_bytes == self.total {
            return Ok(None);
        }
        if self.pos + 40 > self.buf.len() {
            let remaining = self.total - self.read_bytes;
            if remaining < 40 || !remaining.is_multiple_of(40) {
                return Err(GcFault::Internal("corrupt inventory run"));
            }
            // Read whole records so no buffered tail is lost on refill.
            let want = remaining.min((STREAM_BUF / 40 * 40) as u64) as usize;
            self.buf.resize(want, 0);
            self.file
                .0
                .as_mut()
                .expect("descriptor present")
                .read_exact(&mut self.buf)
                .map_err(|_| GcFault::Internal("corrupt inventory run"))?;
            self.pos = 0;
        }
        let mut id = [0u8; 32];
        id.copy_from_slice(&self.buf[self.pos..self.pos + 32]);
        let len = u64::from_be_bytes(self.buf[self.pos + 32..self.pos + 40].try_into().unwrap());
        self.pos += 40;
        self.read_bytes += 40;
        Ok(Some((id, len)))
    }
}

/// Min-heap entry: ascending by record id. Physical copies may repeat across
/// runs; the source index breaks ties deterministically.
#[derive(PartialEq, Eq)]
struct HeapHead {
    id: Id,
    len: u64,
    src: usize,
}

impl Ord for HeapHead {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.id, self.src).cmp(&(other.id, other.src))
    }
}

impl PartialOrd for HeapHead {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// The open readers of a merge stage, deleting each run when its reader is
/// exhausted so live scratch peaks at roughly the inventory size.
struct RunSet {
    runs: Vec<Option<Run>>,
    readers: Vec<RunReader>,
    live_bytes: u64,
}

impl RunSet {
    /// Open readers for every given run (at most FANOUT by the caller).
    fn open(runs: Vec<Run>) -> Result<Self, GcFault> {
        let live_bytes = runs.iter().map(|r| r.bytes).sum();
        let mut readers = Vec::with_capacity(runs.len());
        for run in &runs {
            readers.push(RunReader::open(run)?);
        }
        Ok(Self {
            runs: runs.into_iter().map(Some).collect(),
            readers,
            live_bytes,
        })
    }

    fn next_from(&mut self, src: usize) -> Result<Option<(Id, u64)>, GcFault> {
        let next = self.readers[src].next()?;
        if next.is_none()
            && let Some(run) = self.runs[src].take()
        {
            // Exhausted: drop the descriptor and delete the run now.
            let _ = fs::remove_file(&run.path);
            self.live_bytes -= run.bytes;
        }
        Ok(next)
    }
}

impl Drop for RunSet {
    fn drop(&mut self) {
        for src in 0..self.runs.len() {
            self.runs[src] = None;
        }
        self.readers.clear();
    }
}

/// The ordered inventory source handed to the seal: either one sorted
/// in-memory chunk (no spill ever happened) or a bounded-fanout merge over
/// spilled runs.
pub(crate) struct InventorySource {
    mem: Option<std::vec::IntoIter<(Id, u64)>>,
    set: Option<RunSet>,
    heap: std::collections::BinaryHeap<std::cmp::Reverse<HeapHead>>,
    scratch_dir: Option<PathBuf>,
    /// Scratch already committed elsewhere (mark pages); part of the cap.
    committed: u64,
    scratch_cap: u64,
    /// Logical IDs can occur in both loose and packed storage. Count them once;
    /// conflicting lengths refuse the seal rather than choosing a copy.
    previous: Option<(Id, u64)>,
}

impl InventorySource {
    /// Enumerate the canonical blob namespace under `blobs_root` into a
    /// strictly ordered, bounded source. Spilled runs live under `scratch`,
    /// counted against `scratch_cap` together with `committed` bytes; a cap
    /// that cannot hold the inventory refuses the whole seal.
    pub(crate) fn enumerate(
        blobs_root: &Path,
        scratch: &Path,
        mem_records: usize,
        scratch_cap: u64,
        committed: u64,
    ) -> Result<Self, GcFault> {
        let fault = |e: GcFault| -> GcFault {
            let _ = fs::remove_dir_all(scratch);
            e
        };
        let mem_records = mem_records.max(1);
        let mut chunk: Vec<(Id, u64)> = Vec::new();
        let mut runs: Vec<Run> = Vec::new();
        let mut spill_bytes = 0u64;

        // ---- pinned no-follow traversal (strict validator) ----
        let scan = |chunk: &mut Vec<(Id, u64)>,
                    runs: &mut Vec<Run>,
                    spill_bytes: &mut u64|
         -> Result<(), GcFault> {
            // A missing loose namespace must not hide committed packs. Use
            // no-follow metadata so a dangling symlink still refuses the seal.
            match fs::symlink_metadata(blobs_root) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(scan_fault_io(e)),
                Ok(_) => {}
            }
            let root = RootPin::open(blobs_root).map_err(scan_fault)?;
            let shard_names = {
                let listing = root.dir.dup().map_err(scan_fault_io)?;
                CountedDir::new(listing)
                    .map_err(scan_fault_io)
                    .and_then(|mut d| list_canonical(&mut d, 2))?
            };
            race_point("shards_listed");
            for shard_name in shard_names {
                let shard = root.open_dir(&shard_name).map_err(scan_fault)?;
                let a = parse_hex_byte(&shard_name).expect("canonical shape checked");
                let leaf_names = {
                    let listing = shard.dup().map_err(scan_fault_io)?;
                    CountedDir::new(listing)
                        .map_err(scan_fault_io)
                        .and_then(|mut d| list_canonical(&mut d, 2))?
                };
                race_point("shard_listed");
                for leaf_name in leaf_names {
                    let leaf = root.open_dir_at(&shard, &leaf_name).map_err(scan_fault)?;
                    let b = parse_hex_byte(&leaf_name).expect("canonical shape checked");
                    let listing = leaf.dup().map_err(scan_fault_io)?;
                    let mut listing = CountedDir::new(listing).map_err(scan_fault_io)?;
                    race_point("leaf_listed");
                    for entry in listing.0.by_ref() {
                        let entry = entry.map_err(|e| {
                            scan_fault(anyhow::anyhow!("directory read failed: {e}"))
                        })?;
                        let blob_name = entry
                            .file_name()
                            .to_str()
                            .map_err(|_| GcFault::InventoryUnsafe)?;
                        if blob_name.starts_with('.') {
                            continue;
                        }
                        race_point("blob_open");
                        let Some(id) = parse_blob_name(blob_name) else {
                            return Err(GcFault::InventoryUnsafe);
                        };
                        if id[..2] != [a, b] {
                            return Err(GcFault::InventoryUnsafe);
                        }
                        let len = root.open_blob(&leaf, blob_name).map_err(scan_fault)?;
                        if len == 0 || len > crate::blobs::MAX {
                            return Err(GcFault::InventoryUnsafe);
                        }
                        chunk.push((id, len));
                        if chunk.len() >= mem_records {
                            spill(chunk, runs, spill_bytes, scratch, committed, scratch_cap)?;
                        }
                    }
                }
            }
            Ok(())
        };
        scan(&mut chunk, &mut runs, &mut spill_bytes).map_err(fault)?;
        // Packed v1 objects belong in estimates, never in deletion authority.
        // Feed the same bounded spill/merge path rather than materializing the
        // packed ID set. The caller's writer/epoch fence still applies.
        if let Some(root) = blobs_root.parent() {
            let mut packed = crate::packfile::scan::Scan::open(root)
                .map_err(|_| fault(GcFault::InventoryUnsafe))?;
            packed
                .validate_slice()
                .map_err(|_| fault(GcFault::InventoryUnsafe))?;
            while !packed.finished() {
                let step = packed
                    .step_in_slice(64 * 1024)
                    .map_err(|_| fault(GcFault::InventoryUnsafe))?;
                if let Some(record) = step.blob {
                    chunk.push(record);
                    if chunk.len() >= mem_records {
                        spill(
                            &mut chunk,
                            &mut runs,
                            &mut spill_bytes,
                            scratch,
                            committed,
                            scratch_cap,
                        )
                        .map_err(fault)?;
                    }
                }
            }
            packed
                .validate_slice()
                .map_err(|_| fault(GcFault::InventoryUnsafe))?;
            // Unrepaired packed damage refuses the inventory, exactly as a
            // loose `.bad` damage mark does.
            if !packed.unrepaired().is_empty() {
                return Err(fault(GcFault::InventoryUnsafe));
            }
        }

        // ---- hand-off: one sorted chunk, or spilled runs to merge ----
        if runs.is_empty() {
            if chunk.is_empty() {
                return Ok(Self {
                    mem: Some(Vec::new().into_iter()),
                    set: None,
                    heap: Default::default(),
                    scratch_dir: None,
                    committed,
                    scratch_cap,
                    previous: None,
                });
            }
            chunk.sort_by_key(|(id, _)| *id);
            return Ok(Self {
                mem: Some(chunk.into_iter()),
                set: None,
                heap: Default::default(),
                scratch_dir: None,
                committed,
                scratch_cap,
                previous: None,
            });
        }
        // A partial tail chunk joins the runs so the source stays uniform.
        if !chunk.is_empty() {
            spill(
                &mut chunk,
                &mut runs,
                &mut spill_bytes,
                scratch,
                committed,
                scratch_cap,
            )
            .map_err(fault)?;
        }
        let scratch_dir = scratch.to_owned();
        let mut carry: Vec<Run> = runs;
        let mut pass = 0u64;
        while carry.len() > FANOUT {
            let batch: Vec<Run> = carry.drain(..FANOUT).collect();
            let batch_bytes: u64 = batch.iter().map(|r| r.bytes).sum();
            let mut set = RunSet::open(batch).map_err(fault)?;
            let out_path = scratch_dir.join(format!("merge.{pass}"));
            // Other runs outside this batch stay live on disk while the
            // pass writes its output; they are part of the cap check.
            let outside_bytes = committed + (spill_bytes - batch_bytes);
            let bytes =
                merge_to_run(&mut set, &out_path, outside_bytes, scratch_cap).map_err(fault)?;
            carry.push(Run {
                path: out_path,
                bytes,
            });
            // Consumed inputs were deleted by the RunSet; the output run
            // replaces their bytes one-for-one in the accounting.
            spill_bytes = spill_bytes - batch_bytes + bytes;
            pass += 1;
            drop(set);
        }
        let mut set = RunSet::open(carry).map_err(fault)?;
        let mut heap = std::collections::BinaryHeap::new();
        for src in 0..set.readers.len() {
            if let Some((id, len)) = set.next_from(src)? {
                heap.push(std::cmp::Reverse(HeapHead { id, len, src }));
            }
        }
        Ok(Self {
            mem: None,
            set: Some(set),
            heap,
            scratch_dir: Some(scratch_dir),
            committed,
            scratch_cap,
            previous: None,
        })
    }

    /// Next logical object in strictly ascending id order, not one record per
    /// physical copy. In particular, a retained mark must exclude *all* copies.
    pub(crate) fn next(&mut self) -> Result<Option<(Id, u64)>, GcFault> {
        while let Some(record) = self.next_physical()? {
            if let Some(previous) = self.previous {
                if record.0 < previous.0 || (record.0 == previous.0 && record.1 != previous.1) {
                    return Err(GcFault::InventoryUnsafe);
                }
                if record.0 == previous.0 {
                    continue;
                }
            }
            self.previous = Some(record);
            return Ok(Some(record));
        }
        Ok(None)
    }

    fn next_physical(&mut self) -> Result<Option<(Id, u64)>, GcFault> {
        if let Some(mem) = &mut self.mem {
            return Ok(mem.next());
        }
        let Some(set) = &mut self.set else {
            return Ok(None);
        };
        let Some(std::cmp::Reverse(head)) = self.heap.pop() else {
            return Ok(None);
        };
        if let Some((id, len)) = set.next_from(head.src)? {
            self.heap.push(std::cmp::Reverse(HeapHead {
                id,
                len,
                src: head.src,
            }));
        }
        Ok(Some((head.id, head.len)))
    }

    /// Live enumeration scratch (spilled runs not yet consumed). The caller
    /// adds its own output bytes when enforcing the cap.
    pub(crate) fn scratch_bytes(&self) -> u64 {
        self.set.as_ref().map_or(0, |s| s.live_bytes)
    }

    /// Whether a manifest record of `incoming` bytes still fits the cap
    /// together with the committed mark pages and live enumeration scratch.
    pub(crate) fn admits(&self, incoming: u64) -> bool {
        self.committed + self.scratch_bytes() + incoming <= self.scratch_cap
    }
}

impl std::fmt::Debug for InventorySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InventorySource")
            .field("mem", &self.mem.is_some())
            .field("runs", &self.set.as_ref().map_or(0, |s| s.readers.len()))
            .field("scratch_bytes", &self.scratch_bytes())
            .finish()
    }
}

impl Drop for InventorySource {
    fn drop(&mut self) {
        // Readers first, then the scratch tree (runs are deletable while
        // open on both supported platforms).
        self.set = None;
        self.heap = Default::default();
        if let Some(dir) = self.scratch_dir.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

/// Merge the open runs of `set` into one new run file, deleting consumed
/// inputs as they are exhausted; returns the output size. `outside_bytes`
/// is the scratch live elsewhere (committed pages and runs outside this
/// batch); the live footprint (outside + remaining inputs + output so far)
/// must stay inside the cap for every written record.
fn merge_to_run(
    set: &mut RunSet,
    out_path: &Path,
    outside_bytes: u64,
    scratch_cap: u64,
) -> Result<u64, GcFault> {
    let file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(out_path)
        .map_err(|_| GcFault::Internal("cannot create merge output"))?;
    let mut out = BufWriter::with_capacity(STREAM_BUF, file);
    let mut heap: std::collections::BinaryHeap<std::cmp::Reverse<HeapHead>> = Default::default();
    for src in 0..set.readers.len() {
        if let Some((id, len)) = set.next_from(src)? {
            heap.push(std::cmp::Reverse(HeapHead { id, len, src }));
        }
    }
    let mut written: u64 = 0;
    let mut record = [0u8; 40];
    while let Some(std::cmp::Reverse(head)) = heap.pop() {
        record[..32].copy_from_slice(&head.id);
        record[32..].copy_from_slice(&head.len.to_be_bytes());
        if out.write_all(&record).is_err() {
            return Err(GcFault::Internal("cannot write merge output"));
        }
        written += 40;
        // Inputs are deleted as they are exhausted, so the live footprint is
        // outside + remaining inputs + output written so far.
        if outside_bytes + set.live_bytes + written > scratch_cap {
            return Err(GcFault::Quota);
        }
        if let Some((id, len)) = set.next_from(head.src)? {
            heap.push(std::cmp::Reverse(HeapHead {
                id,
                len,
                src: head.src,
            }));
        }
    }
    if out.flush().is_err() {
        return Err(GcFault::Internal("cannot write merge output"));
    }
    Ok(written)
}

/// Map any traversal refusal to the seal's typed inventory fault, keeping
/// the diagnostic detail server-side only (context carries no request data).
fn scan_fault(e: anyhow::Error) -> GcFault {
    diagnostic!("blob inventory refused: {e:#}");
    GcFault::InventoryUnsafe
}

fn scan_fault_io(e: std::io::Error) -> GcFault {
    scan_fault(anyhow::anyhow!("traversal failed: {e}"))
}

/// Spill one sorted chunk as a run file, enforcing the scratch cap.
fn spill(
    chunk: &mut Vec<(Id, u64)>,
    runs: &mut Vec<Run>,
    spill_bytes: &mut u64,
    scratch: &Path,
    committed: u64,
    scratch_cap: u64,
) -> Result<(), GcFault> {
    chunk.sort_by_key(|(id, _)| *id);
    let bytes = (chunk.len() * 40) as u64;
    if committed + *spill_bytes + bytes > scratch_cap {
        return Err(GcFault::Quota);
    }
    if fs::create_dir_all(scratch).is_err() {
        return Err(GcFault::Internal("cannot create inventory scratch"));
    }
    let path = scratch.join(format!("run.{}", runs.len()));
    let file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)
        .map_err(|_| GcFault::Internal("cannot create inventory run"))?;
    let mut out = BufWriter::with_capacity(STREAM_BUF, file);
    for (id, len) in chunk.iter() {
        let mut record = [0u8; 40];
        record[..32].copy_from_slice(id);
        record[32..].copy_from_slice(&len.to_be_bytes());
        if out.write_all(&record).is_err() {
            return Err(GcFault::Internal("cannot write inventory run"));
        }
    }
    if out.flush().is_err() {
        return Err(GcFault::Internal("cannot write inventory run"));
    }
    drop(out);
    *spill_bytes += bytes;
    runs.push(Run { path, bytes });
    chunk.clear();
    Ok(())
}

/// A convenience collector used by tests: a bounded in-memory inventory of a
/// synthetic store, with the same strict traversal policy.
#[cfg(test)]
pub(crate) fn collect_inventory(blobs_root: &Path) -> anyhow::Result<Vec<(Id, u64)>> {
    let scratch = tempfile::tempdir()?;
    let mut source =
        InventorySource::enumerate(blobs_root, scratch.path(), DEFAULT_MEM_RECORDS, u64::MAX, 0)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut out = Vec::new();
    while let Some(record) = source.next().map_err(|e| anyhow::anyhow!("{e}"))? {
        out.push(record);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_blob(root: &Path, id: Id, len: usize) -> PathBuf {
        let name = hex::encode(id);
        let leaf = root.join(&name[..2]).join(&name[2..4]);
        fs::create_dir_all(&leaf).unwrap();
        let path = leaf.join(&name);
        fs::write(&path, vec![0u8; len]).unwrap();
        path
    }

    fn put_packed(root: &Path, bodies: &[Vec<u8>]) -> Vec<(Id, u64)> {
        use std::os::unix::fs::FileExt as _;
        let (store, _) = crate::packfile::PackStore::open(root).unwrap();
        let mut records = Vec::new();
        for body in bodies {
            let id = *blake3::hash(body).as_bytes();
            let stage = tempfile::tempfile().unwrap();
            stage.write_all_at(body, 0).unwrap();
            store.append(id, body.len() as u64, stage).unwrap();
            records.push((id, body.len() as u64));
        }
        store.sync_pending().unwrap();
        records.sort();
        records
    }

    #[test]
    fn packed_inventory_without_loose_root_is_not_empty() {
        let dir = tempfile::tempdir().unwrap();
        let expected = put_packed(dir.path(), &[b"packed only".to_vec()]);
        assert!(!dir.path().join("blobs").exists());
        assert_eq!(
            collect_inventory(&dir.path().join("blobs")).unwrap(),
            expected
        );
    }

    #[test]
    fn mixed_inventory_deduplicates_across_memory_spills_and_merge_passes() {
        for mem_records in [1, 5, 128] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("blobs");
            let bodies: Vec<_> = (0..40)
                .map(|i| format!("packed {i}").into_bytes())
                .collect();
            let mut expected = put_packed(dir.path(), &bodies);
            for (id, len) in &expected {
                // Inventory validates loose shape, not payload. Equal logical
                // IDs and lengths must not become two manifest entries.
                put_blob(&root, *id, *len as usize);
            }
            put_blob(&root, [0; 32], 7);
            expected.insert(0, ([0; 32], 7));
            let scratch = dir.path().join("inv");
            let mut source =
                InventorySource::enumerate(&root, &scratch, mem_records, u64::MAX, 0).unwrap();
            let mut actual = Vec::new();
            while let Some(record) = source.next().unwrap() {
                actual.push(record);
            }
            assert_eq!(actual, expected, "chunk bound {mem_records}");
            drop(source);
            assert!(!scratch.exists());
        }
    }

    #[test]
    fn mixed_inventory_conflicting_lengths_refuse() {
        for mem_records in [1, 128] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("blobs");
            let records = put_packed(dir.path(), &[b"packed conflict".to_vec()]);
            put_blob(&root, records[0].0, records[0].1 as usize + 1);
            let mut source = InventorySource::enumerate(
                &root,
                &dir.path().join("inv"),
                mem_records,
                u64::MAX,
                0,
            )
            .unwrap();
            assert!(source.next().unwrap().is_some());
            assert!(matches!(source.next(), Err(GcFault::InventoryUnsafe)));
        }
    }

    #[test]
    fn packed_inventory_refuses_damage_missing_authority_and_quota() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("blobs");
        put_packed(dir.path(), &[b"packed safety".to_vec()]);
        let scratch = dir.path().join("inv");
        assert!(matches!(
            InventorySource::enumerate(&root, &scratch, 1, 39, 0),
            Err(GcFault::Quota)
        ));
        assert!(!scratch.exists());
        let segment = dir.path().join("packs/00000000.pack");
        let original = fs::read(&segment).unwrap();
        let mut damaged = original.clone();
        damaged[40] ^= 1;
        fs::write(&segment, &damaged).unwrap();
        assert!(matches!(
            InventorySource::enumerate(&root, &scratch, 1, u64::MAX, 0),
            Err(GcFault::InventoryUnsafe)
        ));
        assert_eq!(fs::read(&segment).unwrap(), damaged, "scan never repairs");
        fs::write(&segment, &original).unwrap();
        fs::remove_file(dir.path().join("packs/committed")).unwrap();
        assert!(matches!(
            InventorySource::enumerate(&root, &scratch, 1, u64::MAX, 0),
            Err(GcFault::InventoryUnsafe)
        ));
        assert_eq!(fs::read(&segment).unwrap(), original);
        assert!(!scratch.exists());
    }

    #[test]
    fn dangling_loose_root_refuses_even_with_valid_packs() {
        let dir = tempfile::tempdir().unwrap();
        put_packed(dir.path(), &[b"packed safety".to_vec()]);
        let root = dir.path().join("blobs");
        std::os::unix::fs::symlink(dir.path().join("absent"), &root).unwrap();
        assert!(matches!(
            InventorySource::enumerate(&root, &dir.path().join("inv"), 8, u64::MAX, 0),
            Err(GcFault::InventoryUnsafe)
        ));
    }

    #[test]
    fn run_reader_preserves_records_across_refills() {
        let dir = tempfile::tempdir().unwrap();
        for count in [1638u32, 1639, 5000] {
            let path = dir.path().join(format!("run-{count}"));
            let expected: Vec<_> = (0..count)
                .map(|n| {
                    let mut id = [0u8; 32];
                    id[28..].copy_from_slice(&n.to_be_bytes());
                    (id, u64::from(n) + 1)
                })
                .collect();
            let mut file = File::create(&path).unwrap();
            for (id, len) in &expected {
                file.write_all(id).unwrap();
                file.write_all(&len.to_be_bytes()).unwrap();
            }
            drop(file);
            let run = Run {
                path,
                bytes: u64::from(count) * 40,
            };
            let mut reader = RunReader::open(&run).unwrap();
            for record in expected {
                assert_eq!(reader.next().unwrap(), Some(record), "count={count}");
            }
            assert_eq!(reader.next().unwrap(), None);
        }
    }

    #[test]
    fn run_reader_rejects_short_and_partial_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("short");
        fs::write(&path, vec![0u8; 1638 * 40 + 10]).unwrap();
        let run = Run {
            path: path.clone(),
            bytes: 1639 * 40,
        };
        let mut reader = RunReader::open(&run).unwrap();
        for _ in 0..1638 {
            assert!(reader.next().unwrap().is_some());
        }
        assert!(matches!(reader.next(), Err(GcFault::Internal(_))));
        let run = Run {
            path,
            bytes: 1638 * 40 + 10,
        };
        let mut reader = RunReader::open(&run).unwrap();
        assert!(matches!(reader.next(), Err(GcFault::Internal(_))));
    }

    #[test]
    fn strictly_ordered_across_spills_and_merge_passes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("blobs");
        let mut ids: Vec<Id> = (0u8..40).map(|i| [i; 32]).collect();
        // Insert in reverse so sorting actually has to work.
        ids.reverse();
        for (n, id) in ids.iter().enumerate() {
            put_blob(&root, *id, n + 1);
        }
        let mut source =
            InventorySource::enumerate(&root, &dir.path().join("inv"), 5, u64::MAX, 0).unwrap();
        assert!(source.scratch_bytes() > 0, "small chunks forced spills");
        let mut seen = Vec::new();
        while let Some((id, len)) = source.next().unwrap() {
            seen.push((id, len));
        }
        assert_eq!(seen.len(), 40);
        assert!(seen.windows(2).all(|w| w[0].0 < w[1].0), "strictly ordered");
        // Insertion was reversed, so id i carries length 40 - i; lengths
        // travel with their ids through every spill and merge pass.
        let mut expected: Vec<(Id, u64)> =
            (0u8..40).map(|i| ([i; 32], u64::from(40 - i))).collect();
        expected.sort_by_key(|(id, _)| *id);
        assert_eq!(seen, expected);
    }

    #[test]
    fn concentrated_leaf_spills_and_preserves_order() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("blobs");
        for n in (0u32..512).rev() {
            let mut id = [0u8; 32];
            id[28..].copy_from_slice(&n.to_be_bytes());
            put_blob(&root, id, 1);
        }
        let mut source =
            InventorySource::enumerate(&root, &dir.path().join("inv"), 16, u64::MAX, 0).unwrap();
        assert!(source.scratch_bytes() > 0);
        for n in 0u32..512 {
            let mut id = [0u8; 32];
            id[28..].copy_from_slice(&n.to_be_bytes());
            assert_eq!(source.next().unwrap(), Some((id, 1)));
        }
        assert_eq!(source.next().unwrap(), None);
    }

    #[test]
    fn small_stores_never_touch_disk() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("blobs");
        put_blob(&root, [1u8; 32], 3);
        put_blob(&root, [2u8; 32], 4);
        let mut source =
            InventorySource::enumerate(&root, &dir.path().join("inv"), 8, u64::MAX, 0).unwrap();
        assert_eq!(source.scratch_bytes(), 0);
        let mut seen = Vec::new();
        while let Some(record) = source.next().unwrap() {
            seen.push(record);
        }
        assert_eq!(seen, vec![([1u8; 32], 3), ([2u8; 32], 4)]);
        assert!(!dir.path().join("inv").exists(), "no scratch was created");
    }

    #[test]
    fn empty_and_missing_roots_are_empty_inventories() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("blobs");
        fs::create_dir_all(&root).unwrap();
        let mut source =
            InventorySource::enumerate(&root, &dir.path().join("inv"), 8, u64::MAX, 0).unwrap();
        assert!(source.next().unwrap().is_none());
        assert_eq!(source.scratch_bytes(), 0);
        let mut missing = InventorySource::enumerate(
            &dir.path().join("nope"),
            &dir.path().join("i2"),
            8,
            u64::MAX,
            0,
        )
        .unwrap();
        assert!(missing.next().unwrap().is_none());
    }

    #[test]
    fn root_that_is_a_file_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("blobs");
        fs::write(&root, b"not a directory").unwrap();
        let err =
            InventorySource::enumerate(&root, &dir.path().join("inv"), 8, u64::MAX, 0).unwrap_err();
        assert!(matches!(err, GcFault::InventoryUnsafe));
    }

    #[test]
    fn symlinked_root_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let actual = dir.path().join("actual");
        fs::create_dir(&actual).unwrap();
        let root = dir.path().join("blobs");
        std::os::unix::fs::symlink(&actual, &root).unwrap();
        let err =
            InventorySource::enumerate(&root, &dir.path().join("inv"), 8, u64::MAX, 0).unwrap_err();
        assert!(matches!(err, GcFault::InventoryUnsafe));
        assert!(actual.is_dir(), "nothing inside was touched");
    }

    #[test]
    fn malformed_layouts_refuse_the_whole_inventory() {
        let dir = tempfile::tempdir().unwrap();
        let inv = dir.path().join("inv");
        let refuse = || -> GcFault {
            InventorySource::enumerate(&dir.path().join("blobs"), &inv, 8, u64::MAX, 0)
                .expect_err("must refuse")
        };

        // Non-hex shard.
        let root = dir.path().join("blobs");
        fs::create_dir_all(root.join("zz")).unwrap();
        assert!(matches!(refuse(), GcFault::InventoryUnsafe));
        fs::remove_dir_all(&root).unwrap();

        // Symlinked shard.
        let outside = dir.path().join("outside");
        fs::create_dir_all(outside.join("00")).unwrap();
        fs::create_dir_all(root.join("01")).unwrap();
        std::os::unix::fs::symlink(outside.join("00"), root.join("00")).unwrap();
        assert!(matches!(refuse(), GcFault::InventoryUnsafe));
        fs::remove_file(root.join("00")).unwrap();

        // Symlinked leaf.
        std::os::unix::fs::symlink(outside.join("00"), root.join("01/02")).unwrap();
        assert!(matches!(refuse(), GcFault::InventoryUnsafe));
        fs::remove_file(root.join("01/02")).unwrap();

        // Foreign entry in a leaf (including a .bad damage mark).
        let leaf = root.join("aa").join("bb");
        fs::create_dir_all(&leaf).unwrap();
        fs::write(leaf.join("not-a-blob"), b"").unwrap();
        assert!(matches!(refuse(), GcFault::InventoryUnsafe));
        fs::remove_file(leaf.join("not-a-blob")).unwrap();
        fs::write(leaf.join(format!("{}.bad", hex::encode([3u8; 32]))), b"").unwrap();
        assert!(matches!(refuse(), GcFault::InventoryUnsafe));
        fs::remove_file(leaf.join(format!("{}.bad", hex::encode([3u8; 32])))).unwrap();

        // Misplaced blob.
        fs::write(leaf.join(hex::encode([2u8; 32])), b"xyz").unwrap();
        assert!(matches!(refuse(), GcFault::InventoryUnsafe));
        fs::remove_file(leaf.join(hex::encode([2u8; 32]))).unwrap();

        // Symlink at a blob name is never followed.
        std::os::unix::fs::symlink(outside.join("00"), leaf.join(hex::encode([4u8; 32]))).unwrap();
        assert!(matches!(refuse(), GcFault::InventoryUnsafe));
        fs::remove_file(leaf.join(hex::encode([4u8; 32]))).unwrap();

        // A directory where a file belongs.
        fs::create_dir_all(leaf.join(hex::encode([5u8; 32]))).unwrap();
        assert!(matches!(refuse(), GcFault::InventoryUnsafe));
        fs::remove_dir(leaf.join(hex::encode([5u8; 32]))).unwrap();

        // Zero-length and oversized blobs.
        fs::write(leaf.join(hex::encode([6u8; 32])), b"").unwrap();
        assert!(matches!(refuse(), GcFault::InventoryUnsafe));
        fs::remove_file(leaf.join(hex::encode([6u8; 32]))).unwrap();
        fs::write(
            leaf.join(hex::encode([7u8; 32])),
            vec![0u8; (crate::blobs::MAX + 1) as usize],
        )
        .unwrap();
        assert!(matches!(refuse(), GcFault::InventoryUnsafe));
        fs::remove_file(leaf.join(hex::encode([7u8; 32]))).unwrap();

        // A canonical store is accepted, and dot files are skipped.
        put_blob(&root, [8u8; 32], 4);
        fs::write(root.join(".ssync-hidden"), b"").unwrap();
        fs::write(leaf.join(".tmp"), b"").unwrap();
        let mut source = InventorySource::enumerate(&root, &inv, 8, u64::MAX, 0).unwrap();
        let mut seen = Vec::new();
        while let Some(record) = source.next().unwrap() {
            seen.push(record);
        }
        assert_eq!(seen, vec![([8u8; 32], 4)]);
    }

    #[test]
    fn mid_scan_shard_swap_is_refused_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("blobs");
        let outside = dir.path().join("outside");
        fs::create_dir_all(root.join("00").join("00")).unwrap();
        fs::create_dir_all(outside.join("00").join("00")).unwrap();
        let inside = [0u8; 32];
        put_blob(&root, inside, 5);
        let mut foreign = [0u8; 32];
        foreign[4] = 0xab;
        put_blob(&outside, foreign, 6);
        let inv = dir.path().join("inv");
        let swapped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _hook = {
            let swapped = swapped.clone();
            let root_path = root.clone();
            let outside_path = outside.clone();
            install_race_hook(Box::new(move |stage| {
                if stage == "shards_listed"
                    && !swapped.swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    // Exactly the race the path-based walker loses.
                    fs::rename(root_path.join("00"), root_path.join("00.real")).unwrap();
                    std::os::unix::fs::symlink(outside_path.join("00"), root_path.join("00"))
                        .unwrap();
                }
            }))
        };
        let err = InventorySource::enumerate(&root, &inv, 8, u64::MAX, 0).unwrap_err();
        assert!(
            swapped.load(std::sync::atomic::Ordering::SeqCst),
            "hook fired"
        );
        assert!(matches!(err, GcFault::InventoryUnsafe));
        // Restore the canonical namespace: only the real blob remains, and a
        // fresh scan inventories exactly that (never the foreign tree).
        fs::remove_file(root.join("00")).unwrap();
        fs::rename(root.join("00.real"), root.join("00")).unwrap();
        let mut source = InventorySource::enumerate(&root, &inv, 8, u64::MAX, 0).unwrap();
        let mut seen = Vec::new();
        while let Some(record) = source.next().unwrap() {
            seen.push(record);
        }
        assert_eq!(seen, vec![(inside, 5)]);
    }

    #[test]
    fn mid_scan_blob_swap_is_refused_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("blobs");
        let victim = [0u8; 32];
        let other = [1u8; 32];
        put_blob(&root, victim, 5);
        put_blob(&root, other, 7);
        let inv = dir.path().join("inv");
        let fired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _hook = {
            let fired = fired.clone();
            let root_path = root.clone();
            install_race_hook(Box::new(move |stage| {
                if stage == "blob_open" && !fired.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    // Swap the first blob to a symlink while the walk is
                    // between listing the leaf and opening the entry.
                    let name = hex::encode(victim);
                    let path = root_path.join("00/00").join(&name);
                    fs::rename(&path, path.with_extension("real")).unwrap();
                    std::os::unix::fs::symlink(path.with_extension("real"), &path).unwrap();
                }
            }))
        };
        let err = InventorySource::enumerate(&root, &inv, 8, u64::MAX, 0).unwrap_err();
        assert!(
            fired.load(std::sync::atomic::Ordering::SeqCst),
            "hook fired"
        );
        assert!(matches!(err, GcFault::InventoryUnsafe));
    }

    #[test]
    fn enumeration_spill_refuses_when_the_cap_cannot_hold_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("blobs");
        let ids: Vec<Id> = (0u8..50).map(|i| [i; 32]).collect();
        for id in &ids {
            put_blob(&root, *id, 8);
        }
        // 50 records with 8-per-chunk = 7 runs = 2000 bytes; the committed
        // mark pages alone saturate the cap.
        let err =
            InventorySource::enumerate(&root, &dir.path().join("inv"), 8, 1600, 1600).unwrap_err();
        assert!(matches!(err, GcFault::Quota));
        // No scratch was left behind by the refusal.
        assert!(!dir.path().join("inv").exists());
        // A cap with headroom carries the same inventory.
        let mut source =
            InventorySource::enumerate(&root, &dir.path().join("inv2"), 8, 10_000, 1600).unwrap();
        let mut seen = Vec::new();
        while let Some(record) = source.next().unwrap() {
            seen.push(record);
        }
        assert_eq!(seen.len(), 50);
    }

    #[test]
    fn descriptor_watermark_stays_bounded_across_a_multipass_merge() {
        // Accounting is process-global (including inventories in other modules).
        // A mutex here would not isolate those callers. Re-exec only this test
        // so the default parallel suite keeps running without contaminating the
        // measurement; the child still exercises the real descriptor wrappers.
        const CHILD: &str = "SSYNC_FD_WATERMARK_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "gc_inventory::tests::descriptor_watermark_stays_bounded_across_a_multipass_merge",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "isolated FD fixture failed: {}\n{}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }
        assert_eq!(LIVE_FDS.load(Ordering::Relaxed), 0);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("blobs");
        // Enough records for several merge passes at FANOUT=8.
        let count = 400usize;
        let mut ids: Vec<Id> = Vec::new();
        for i in 0..count {
            let mut id = [0u8; 32];
            id[..4].copy_from_slice(&(i as u32).to_be_bytes());
            ids.push(id);
        }
        for id in &ids {
            put_blob(&root, *id, 3);
        }
        reset_fd_watermark();
        let mut source =
            InventorySource::enumerate(&root, &dir.path().join("inv"), 10, u64::MAX, 0).unwrap();
        // 400 records / 10 per chunk = 40 runs; 40 > FANOUT, so reduction
        // passes ran (40 -> 5 -> 1). Walk the whole merge.
        let mut seen = Vec::new();
        while let Some(record) = source.next().unwrap() {
            seen.push(record);
        }
        let watermark = fd_watermark();
        drop(source);
        assert_eq!(LIVE_FDS.load(Ordering::Relaxed), 0, "descriptor leak");
        assert!(watermark >= FANOUT, "merge accounting must be exercised");
        assert_eq!(seen.len(), count);
        assert!(seen.windows(2).all(|w| w[0].0 < w[1].0));
        // Structural FD bound: FANOUT readers + 1 writer + enumeration
        // descriptors; never a stream per run.
        assert!(
            watermark <= FANOUT + 5,
            "descriptor watermark {watermark} exceeds FANOUT+5"
        );
    }
}
