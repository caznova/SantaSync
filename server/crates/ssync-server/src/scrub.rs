//! Opt-in bounded, non-mutating live integrity checks (`--enable-scrub`).
//! One session at a time walks the canonical sharded blob namespace and the
//! committed journal prefix incrementally while serving, in bounded slices:
//! per slice at most 256 examined entries (blob entries or journal frames,
//! counted even when skipped or judged by shape), 64 MiB read, and 2 s
//! elapsed, with one worker and at most three pinned descriptors (the
//! journal file, the current leaf directory stream, and one in-progress
//! object whose hash state survives across slices).
//!
//! Every slice works on a pinned namespace: the data root, `blobs/` and the
//! journal file are captured by device and inode with no-follow opens and
//! revalidated before each slice; a swapped root, a replaced journal or a
//! truncation of the captured prefix stops the session as an error. Leaf
//! directories are streamed through a pinned no-follow descriptor, so a
//! later symlink swap cannot redirect the walk, and blob files are opened
//! `O_NOFOLLOW` through that descriptor and re-checked after reading: races
//! with repair or namespace churn surface as `unstable`, never as
//! corruption. The committed journal prefix is verified by a bounded
//! incremental decoder (framing, keyed checksum, journal identity, frame
//! placement, contiguous record sequences and header ETags) that is
//! resumable by byte cursor; a malformed, foreign or discontinuous frame
//! stops the walk rather than searching a damaged suffix.
//!
//! The engine never writes: no repair, no damage latching, no index change,
//! no new file, no sync of its own. `complete` means the walk reached its
//! endpoint, not that the vault is clean. Findings are operator signals
//! only — bounded counts, never IDs, names, paths or offsets — reported
//! through the local `scrub start|next|cancel|status` control commands and,
//! when a periodic interval is configured, through sanitized audit
//! summaries.
//!
//! Dormancy is preserved by default: `--enable-scrub` is off, so the engine
//! is constructed disabled, `scrub_enabled` reports `false`, the control
//! commands answer `disabled`, no periodic slice is ever scheduled, and no
//! startup scan exists.

use std::{
    fs::{self, File},
    io,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::ensure;
use rustix::fs::{Dir, DirEntry, FileType, Mode, OFlags, fstat, lstat, open, openat};

use crate::journal::{PrefixState, check_prefix_frame, frame_whole};

/// Per-slice bounds. Entries are counted even when judged by shape alone;
/// the bounds budget work slices, not syscall preemption promises.
const MAX_ENTRIES: usize = 256;
const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ELAPSED: Duration = Duration::from_secs(2);
/// Sessions expire when the operator (or the periodic driver) stops feeding
/// them; expiry closes the pinned handles even without another command.
const IDLE_EXPIRY: Duration = Duration::from_secs(5 * 60);
/// One payload buffer for object hashing; hash state carries across slices.
const READ_CHUNK: usize = 64 * 1024;
/// Periodic pacing bounds, enforced again at construction.
const PERIODIC_MIN: u64 = 1;
const PERIODIC_MAX: u64 = 86_400;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Counts {
    pub(crate) entries_examined: u64,
    pub(crate) objects_checked: u64,
    pub(crate) bytes_read: u64,
    pub(crate) problems: u64,
    pub(crate) unstable: u64,
}

impl Counts {
    fn add(&mut self, other: &Counts) {
        self.entries_examined += other.entries_examined;
        self.objects_checked += other.objects_checked;
        self.bytes_read += other.bytes_read;
        self.problems += other.problems;
        self.unstable += other.unstable;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SliceState {
    /// Work remains; call again.
    Pending,
    /// The walk reached its endpoint (not a cleanliness verdict).
    Complete,
    /// The operator cancelled this session.
    Cancelled,
    /// Identity or parse failure; the session stops.
    Error,
}

impl SliceState {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Complete => "complete",
            Self::Cancelled => "cancelled",
            Self::Error => "error",
        }
    }
}

pub(crate) struct Slice {
    pub(crate) state: SliceState,
    pub(crate) counts: Counts,
    pub(crate) cumulative: Counts,
}

/// Namespace identity pinned at session start: device and inode of the data
/// root, of `blobs/` and of the journal file, plus the captured committed
/// prefix boundary. Revalidated before every slice.
struct Pinned {
    root_id: (u64, u64),
    blobs_id: (u64, u64),
    journal: File,
    journal_id: (u64, u64),
    /// Captured committed prefix boundary in bytes; appends after it are
    /// ignored, and any truncation below it is a problem.
    journal_bytes: u64,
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

fn open_no_follow(path: &Path, directory: bool) -> io::Result<File> {
    let flags = if directory {
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW
    } else {
        OFlags::RDONLY | OFlags::NOFOLLOW
    };
    let fd = open(path, flags, Mode::empty())?;
    Ok(fd.into())
}

fn lstat_identity(path: &Path) -> io::Result<(u64, u64)> {
    Ok(identity(&lstat(path)?))
}

/// The kind of a canonical blob entry name.
enum BlobEntry {
    /// 64 lowercase hex characters: a blob id to hash.
    Blob([u8; 32]),
    /// `<id>.bad`: canonical damage waiting to be re-uploaded.
    DamagedMark,
    /// Any other name: never a blob, never descended into.
    Foreign,
}

fn blob_entry(name: &str) -> BlobEntry {
    let bad = name.strip_suffix(".bad");
    let hex_id = bad.unwrap_or(name);
    let mut id = [0u8; 32];
    if hex_id.len() == 64
        && hex_id
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && hex::decode_to_slice(hex_id, &mut id).is_ok()
    {
        if bad.is_some() {
            BlobEntry::DamagedMark
        } else {
            BlobEntry::Blob(id)
        }
    } else {
        BlobEntry::Foreign
    }
}

/// An in-progress object hash: pinned handle plus hash state, so a large
/// object continues at the next slice instead of restarting.
struct Hashing {
    file: File,
    blob_id: [u8; 32],
    len: u64,
    offset: u64,
    hasher: blake3::Hasher,
    dev_ino: (u64, u64),
    leaf: PathBuf,
    name: String,
}

/// The walk cursor over `(shard, leaf)` positions; the leaf is streamed
/// through one pinned directory descriptor that survives across slices.
struct Walk {
    shards: Vec<(u8, u8)>,
    cursor: usize,
    leaf_dir: Option<Dir>,
}

struct Session {
    id: String,
    root: PathBuf,
    pin: Pinned,
    /// Pure prefix verification state (journal identity, seq/version
    /// continuity). No handles.
    state: PrefixState,
    /// Next journal byte offset to verify; resumable across slices.
    journal_cursor: u64,
    /// One scratch buffer for whole-frame verification, bounded by the
    /// maximum frame size.
    journal_buf: Vec<u8>,
    walk: Walk,
    hashing: Option<Hashing>,
    packs: crate::packfile::scan::Scan,
    cumulative: Counts,
    last_active: Instant,
    cancelled: bool,
    /// Identity or parse failure: the session stops and reports `error`.
    damaged: bool,
    done: bool,
}

pub(crate) struct Scrub {
    enabled: bool,
    packs: Option<std::sync::Arc<crate::packfile::PackStore>>,
    /// Periodic slice pacing; `None` (the config default 0) means no
    /// automatic work — only explicit local `scrub` commands do work.
    interval: Option<Duration>,
    session: Mutex<Option<Session>>,
    /// Last periodic-driver slice snapshot for `scrub status`.
    last_cycle: Mutex<Option<(SliceState, Counts)>>,
}

impl Scrub {
    pub(crate) fn new(enabled: bool, interval_seconds: u64) -> Self {
        let interval = (enabled && interval_seconds != 0)
            .then(|| Duration::from_secs(interval_seconds.clamp(PERIODIC_MIN, PERIODIC_MAX)));
        Self {
            enabled,
            packs: None,
            interval,
            session: Mutex::new(None),
            last_cycle: Mutex::new(None),
        }
    }

    pub(crate) fn with_packs(mut self, packs: std::sync::Arc<crate::packfile::PackStore>) -> Self {
        self.packs = Some(packs);
        self
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled
    }

    /// The configured periodic slice pacing, when the scrub is enabled.
    pub(crate) fn interval(&self) -> Option<Duration> {
        self.interval
    }

    /// One slice of the periodic driver: continue the live session or open a
    /// new cycle. A session that errored, expired or finished is retired so
    /// the next cycle starts fresh. No startup scan: the first slice runs
    /// only after one full interval.
    pub(crate) fn periodic_slice(&self, root: &Path) -> Slice {
        let existing = {
            let guard = self.session.lock().unwrap();
            match guard.as_ref() {
                Some(s) if !s.done && !s.damaged && !s.cancelled => Some(s.id.clone()),
                _ => None,
            }
        };
        let id = match existing {
            Some(id) => id,
            None => match self.start(root) {
                Ok(id) => id,
                Err(_) => {
                    return Slice {
                        state: SliceState::Error,
                        counts: Counts::default(),
                        cumulative: self.cycle_cumulative(),
                    };
                }
            },
        };
        let slice = self.next(&id, None, None).unwrap_or_else(|_| Slice {
            state: SliceState::Error,
            counts: Counts::default(),
            cumulative: self.cycle_cumulative(),
        });
        if slice.state != SliceState::Pending {
            self.retire(&id);
        }
        slice
    }

    fn cycle_cumulative(&self) -> Counts {
        self.session
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| s.cumulative)
            .unwrap_or_default()
    }

    /// Record the periodic driver's last slice for `scrub status`.
    pub(crate) fn record_cycle(&self, state: SliceState, cumulative: Counts) {
        *self.last_cycle.lock().unwrap() = Some((state, cumulative));
    }

    /// The last periodic slice snapshot, for the sanitized status reply.
    pub(crate) fn cycle_snapshot(&self) -> Option<(SliceState, Counts)> {
        *self.last_cycle.lock().unwrap()
    }

    /// Whether a session is live right now.
    pub(crate) fn session_live(&self) -> bool {
        self.session
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|s| !s.done && !s.damaged && !s.cancelled)
    }

    /// Drop any live session, closing the pinned handles (shutdown drain).
    pub(crate) fn drain(&self) {
        *self.session.lock().unwrap() = None;
    }

    fn retire(&self, id: &str) {
        let mut guard = self.session.lock().unwrap();
        if guard.as_ref().is_some_and(|s| s.id == id) {
            *guard = None;
        }
    }

    /// Open one live session: pin the namespace identity, capture the
    /// committed journal prefix boundary, and pre-list the canonical shard
    /// leaf positions. No scanning or hashing happens here (no startup
    /// scan); the first slice does the first work.
    pub(crate) fn start(&self, root: &Path) -> anyhow::Result<String> {
        ensure!(self.enabled, "scrub disabled");
        let mut guard = self.session.lock().unwrap();
        if let Some(s) = guard.as_ref() {
            ensure!(s.done || s.damaged || s.cancelled, "busy");
        }
        let root_id = lstat_identity(root).map_err(|e| io::Error::new(e.kind(), "root"))?;
        let blobs = root.join("blobs");
        let blobs_id = lstat_identity(&blobs).map_err(|e| io::Error::new(e.kind(), "blobs"))?;
        let journal_path = root.join("journal");
        let journal = open_no_follow(&journal_path, false)
            .map_err(|e| io::Error::new(e.kind(), "journal"))?;
        let meta = fstat(&journal).map_err(io::Error::other)?;
        ensure!(
            FileType::from_raw_mode(meta.st_mode) == FileType::RegularFile,
            "journal is not a regular file"
        );
        let journal_id = identity(&meta);
        let journal_bytes = meta.st_size as u64;
        let id = {
            let mut bytes = [0u8; 8];
            getrandom::fill(&mut bytes).map_err(io::Error::other)?;
            hex::encode(bytes)
        };
        let mut shards = Vec::new();
        for a in fs::read_dir(&blobs)? {
            let a = a?;
            let Some(a_byte) = shard_byte(&a) else {
                continue;
            };
            for b in fs::read_dir(a.path())? {
                let b = b?;
                let Some(b_byte) = shard_byte(&b) else {
                    continue;
                };
                shards.push((a_byte, b_byte));
            }
        }
        shards.sort_unstable();
        *guard = Some(Session {
            id: id.clone(),
            root: root.to_owned(),
            pin: Pinned {
                root_id,
                blobs_id,
                journal,
                journal_id,
                journal_bytes,
            },
            state: PrefixState::default(),
            journal_cursor: 0,
            journal_buf: Vec::new(),
            walk: Walk {
                shards,
                cursor: 0,
                leaf_dir: None,
            },
            hashing: None,
            packs: match &self.packs {
                Some(packs) => packs.scrub_scan()?,
                None => crate::packfile::scan::Scan::open(root)?,
            },
            cumulative: Counts::default(),
            last_active: Instant::now(),
            cancelled: false,
            damaged: false,
            done: false,
        });
        Ok(id)
    }

    pub(crate) fn cancel(&self, id: &str) -> anyhow::Result<()> {
        let mut guard = self.session.lock().unwrap();
        let s = guard
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("no session"))?;
        ensure!(s.id == id, "invalid session");
        s.cancelled = true;
        Ok(())
    }

    /// Perform one bounded slice. Returns aggregate counts, never IDs/paths.
    pub(crate) fn next(
        &self,
        id: &str,
        max_entries: Option<usize>,
        max_bytes: Option<u64>,
    ) -> anyhow::Result<Slice> {
        let mut guard = self.session.lock().unwrap();
        let s = guard
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("no session"))?;
        ensure!(s.id == id, "invalid session");
        if s.last_active.elapsed() > IDLE_EXPIRY {
            s.done = true;
            anyhow::bail!("expired");
        }
        s.last_active = Instant::now();
        if s.cancelled {
            return Ok(Slice {
                state: SliceState::Cancelled,
                counts: Counts::default(),
                cumulative: s.cumulative,
            });
        }
        if s.damaged || s.done {
            return Ok(Slice {
                state: if s.damaged {
                    SliceState::Error
                } else {
                    SliceState::Complete
                },
                counts: Counts::default(),
                cumulative: s.cumulative,
            });
        }
        let entry_budget = max_entries.unwrap_or(MAX_ENTRIES).min(MAX_ENTRIES) as u64;
        let byte_budget = max_bytes.unwrap_or(MAX_BYTES).min(MAX_BYTES);
        let start = Instant::now();
        let mut counts = Counts::default();
        if s.revalidate().is_err() || (!s.packs.finished() && s.packs.validate_slice().is_err()) {
            s.damaged = true;
            s.done = true;
            return Ok(Slice {
                state: SliceState::Error,
                counts,
                cumulative: s.cumulative,
            });
        }
        // Loose blobs, then committed packs, then the journal prefix; the
        // in-progress object hash (if any) continues first. All phases share
        // the slice budgets. Every arm returns true only when it made
        // progress or scheduled work, so the loop cannot spin silently: the
        // elapsed bound stops it regardless.
        let mut touched_packs = false;
        loop {
            if s.damaged
                || counts.entries_examined >= entry_budget
                || counts.bytes_read >= byte_budget
                || start.elapsed() >= MAX_ELAPSED
            {
                break;
            }
            if s.hashing.is_some() {
                s.hashing_step(&mut counts, byte_budget, &start);
            } else if !s.blob_step(&mut counts, byte_budget, &start) {
                if s.pack_step(&mut counts, byte_budget) {
                    touched_packs = true;
                } else if !s.journal_step(&mut counts, entry_budget, byte_budget) {
                    // Nothing left in any phase.
                    break;
                }
            }
        }
        if touched_packs && !s.damaged && s.packs.validate_slice().is_err() {
            counts.problems += 1;
            s.damaged = true;
        }
        s.cumulative.add(&counts);
        let walk_finished =
            s.blob_finished() && s.packs.finished() && s.journal_cursor >= s.pin.journal_bytes;
        let state = if s.damaged {
            s.done = true;
            SliceState::Error
        } else if s.cancelled {
            SliceState::Cancelled
        } else if walk_finished {
            s.done = true;
            SliceState::Complete
        } else {
            SliceState::Pending
        };
        Ok(Slice {
            state,
            counts,
            cumulative: s.cumulative,
        })
    }
}

#[cfg(test)]
impl Scrub {
    /// Backdate the session so the next `next` observes idle expiry.
    fn expire_for_test(&self) {
        if let Some(s) = self.session.lock().unwrap().as_mut() {
            s.last_active -= IDLE_EXPIRY + Duration::from_secs(1);
        }
    }
}

impl Session {
    fn pack_step(&mut self, counts: &mut Counts, byte_budget: u64) -> bool {
        if self.packs.finished() {
            return false;
        }
        match self
            .packs
            .step_in_slice(byte_budget.saturating_sub(counts.bytes_read))
        {
            Ok(step) => {
                counts.bytes_read += step.bytes;
                if step.blob.is_some() {
                    counts.entries_examined += 1;
                    counts.objects_checked += 1;
                }
                // Recorded packed damage not superseded by a repair is a
                // finding, like a loose `<id>.bad` mark.
                if self.packs.finished() {
                    counts.problems += self.packs.unrepaired().len() as u64;
                }
            }
            Err(_) => {
                counts.problems += 1;
                self.damaged = true;
            }
        }
        true
    }

    /// Revalidate the pinned namespace before work: root and `blobs/` must
    /// still be the captured inodes, the journal name must still point at
    /// the pinned file, and the captured prefix must not be truncated.
    fn revalidate(&self) -> anyhow::Result<()> {
        let pin = &self.pin;
        ensure!(
            lstat_identity(&self.root).is_ok_and(|id| id == pin.root_id),
            "data root identity changed"
        );
        ensure!(
            lstat_identity(&self.root.join("blobs")).is_ok_and(|id| id == pin.blobs_id),
            "blob namespace identity changed"
        );
        let journal_meta = fstat(&pin.journal).map_err(io::Error::other)?;
        ensure!(
            identity(&journal_meta) == pin.journal_id,
            "pinned journal handle identity changed"
        );
        ensure!(
            lstat_identity(&self.root.join("journal")).is_ok_and(|id| id == pin.journal_id),
            "journal name no longer points at the pinned file"
        );
        ensure!(
            journal_meta.st_size as u64 >= pin.journal_bytes,
            "captured journal prefix was truncated"
        );
        Ok(())
    }

    fn leaf_path(&self, shard: (u8, u8)) -> PathBuf {
        self.root
            .join("blobs")
            .join(format!("{:02x}", shard.0))
            .join(format!("{:02x}", shard.1))
    }

    fn blob_finished(&self) -> bool {
        self.hashing.is_none()
            && self.walk.leaf_dir.is_none()
            && self.walk.cursor >= self.walk.shards.len()
    }

    /// Advance the blob-namespace walk by one unit of work. Returns false
    /// when the blob phase has nothing left (the journal phase may follow).
    fn blob_step(&mut self, counts: &mut Counts, byte_budget: u64, start: &Instant) -> bool {
        if self.hashing.is_some() || self.damaged {
            return false;
        }
        if self.walk.leaf_dir.is_some() {
            let entry = self.walk.leaf_dir.as_mut().and_then(Dir::next);
            match entry {
                // Leaf exhausted: close the pinned stream, advance.
                None => {
                    self.walk.leaf_dir = None;
                    self.walk.cursor += 1;
                }
                // A directory read error mid-walk is namespace churn.
                Some(Err(_)) => {
                    counts.unstable += 1;
                    self.walk.leaf_dir = None;
                    self.walk.cursor += 1;
                }
                Some(Ok(entry)) => self.check_entry(entry, counts, byte_budget, start),
            }
            return true;
        }
        if self.walk.cursor < self.walk.shards.len() {
            let shard = self.walk.shards[self.walk.cursor];
            let path = self.leaf_path(shard);
            // Only canonical directories are streamed; churn between the
            // start listing and this open counts as instability.
            match open_no_follow(&path, true) {
                Ok(file) => match Dir::new(file) {
                    Ok(dir) => self.walk.leaf_dir = Some(dir),
                    Err(_) => {
                        counts.unstable += 1;
                        self.walk.cursor += 1;
                    }
                },
                Err(_) => {
                    counts.unstable += 1;
                    self.walk.cursor += 1;
                }
            }
            return true;
        }
        false
    }

    /// Check one canonical blob entry: shape, no-follow identity, full
    /// content hash against its name (continuable across slices), then a
    /// post-read identity check. Pure reads; races surface as `unstable`.
    fn check_entry(
        &mut self,
        entry: DirEntry,
        counts: &mut Counts,
        byte_budget: u64,
        start: &Instant,
    ) {
        let name = entry.file_name().to_string_lossy().into_owned();
        // Dot files are never canonical and never counted (the server skips
        // them at startup as well).
        if name.starts_with('.') {
            return;
        }
        counts.entries_examined += 1;
        counts.objects_checked += 1;
        let blob_id = match blob_entry(&name) {
            BlobEntry::Blob(id) => id,
            // Canonical damage markers and foreign shapes are findings by
            // name alone; the bytes are never needed and never touched, and
            // nothing below is ever descended into.
            BlobEntry::DamagedMark | BlobEntry::Foreign => {
                counts.problems += 1;
                return;
            }
        };
        let shard = self.walk.shards[self.walk.cursor];
        let leaf = self.leaf_path(shard);
        let path = leaf.join(&name);
        let before = match lstat(&path) {
            Ok(meta) => meta,
            Err(_) => {
                // Published or removed during the walk: the walk is live,
                // not a frozen list; missing entries are instability, not
                // corruption verdicts.
                counts.unstable += 1;
                return;
            }
        };
        if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile {
            counts.problems += 1;
            return;
        }
        if before.st_size == 0 {
            counts.problems += 1;
            return;
        }
        let file = {
            let dir = self.walk.leaf_dir.as_ref().unwrap();
            match dir.fd().ok().and_then(|fd| {
                openat(
                    fd,
                    name.as_str(),
                    OFlags::RDONLY | OFlags::NOFOLLOW,
                    Mode::empty(),
                )
                .ok()
            }) {
                Some(fd) => File::from(fd),
                None => {
                    counts.unstable += 1;
                    return;
                }
            }
        };
        let after_open = match fstat(&file) {
            Ok(m) => m,
            Err(_) => {
                counts.unstable += 1;
                return;
            }
        };
        if FileType::from_raw_mode(after_open.st_mode) != FileType::RegularFile
            || identity(&after_open) != identity(&before)
        {
            counts.unstable += 1;
            return;
        }
        // Hash the exact bytes with one buffer, keeping the pinned handle
        // and hash state if the slice budget runs out mid-object.
        let hashing = Hashing {
            file,
            blob_id,
            len: before.st_size as u64,
            offset: 0,
            hasher: blake3::Hasher::new(),
            dev_ino: identity(&before),
            leaf,
            name,
        };
        self.hashing = Some(hashing);
        self.hashing_step(counts, byte_budget, start);
    }

    /// Continue the in-progress object hash within the remaining budget.
    fn hashing_step(&mut self, counts: &mut Counts, byte_budget: u64, start: &Instant) {
        let mut hashing = match self.hashing.take() {
            Some(h) => h,
            None => return,
        };
        loop {
            if counts.bytes_read >= byte_budget || start.elapsed() >= MAX_ELAPSED {
                // Keep the pinned handle and hash state for the next slice.
                self.hashing = Some(hashing);
                return;
            }
            let left = hashing.len - hashing.offset;
            let n = left.min(READ_CHUNK as u64) as usize;
            let mut buf = vec![0u8; n];
            if hashing
                .file
                .read_exact_at(&mut buf, hashing.offset)
                .is_err()
            {
                // The file shrank or became unreadable mid-read: a race with
                // repair or namespace churn, not a corruption verdict.
                counts.unstable += 1;
                return;
            }
            hashing.offset += n as u64;
            hashing.hasher.update(&buf);
            counts.bytes_read += n as u64;
            if hashing.offset == hashing.len {
                break;
            }
        }
        // Post-read identity check: the entry we hashed must still be the
        // entry under that name.
        let path = hashing.leaf.join(&hashing.name);
        match lstat(&path) {
            Ok(after)
                if identity(&after) == hashing.dev_ino && after.st_size as u64 == hashing.len => {}
            _ => {
                counts.unstable += 1;
                return;
            }
        }
        if *hashing.hasher.finalize().as_bytes() != hashing.blob_id {
            counts.problems += 1;
        }
    }

    /// Advance the committed journal prefix verification by one bounded
    /// step. A malformed, foreign, displaced or discontinuous frame latches
    /// `damaged` (the walk stops and reports `error`); it never searches a
    /// damaged suffix and never repairs. Returns false when the captured
    /// boundary is reached.
    fn journal_step(&mut self, counts: &mut Counts, entry_budget: u64, byte_budget: u64) -> bool {
        let boundary = self.pin.journal_bytes;
        if self.journal_cursor >= boundary || self.damaged {
            return false;
        }
        if counts.entries_examined >= entry_budget || counts.bytes_read >= byte_budget {
            return false;
        }
        if self.journal_cursor + (crate::journal::PREFIX as u64) > boundary {
            // The captured boundary is not frame-aligned (cannot happen for a
            // serving journal; defensive): count it and end the phase.
            counts.problems += 1;
            self.journal_cursor = boundary;
            return true;
        }
        let mut pre = [0u8; crate::journal::PREFIX];
        if self
            .pin
            .journal
            .read_exact_at(&mut pre, self.journal_cursor)
            .is_err()
        {
            counts.problems += 1;
            self.damaged = true;
            return true;
        }
        let Some(whole) = frame_whole(&pre) else {
            counts.problems += 1;
            self.damaged = true;
            return true;
        };
        if self.journal_cursor + whole > boundary {
            counts.problems += 1;
            self.journal_cursor = boundary;
            return true;
        }
        self.journal_buf.resize(whole as usize, 0);
        let buf = &mut self.journal_buf;
        buf[..pre.len()].copy_from_slice(&pre);
        if self
            .pin
            .journal
            .read_exact_at(
                &mut buf[pre.len()..],
                self.journal_cursor + pre.len() as u64,
            )
            .is_err()
        {
            counts.problems += 1;
            self.damaged = true;
            return true;
        }
        match check_prefix_frame(buf, self.journal_cursor, &mut self.state) {
            Ok(frame) => {
                debug_assert!(
                    frame.typ == crate::journal::HEADER || frame.seq >= 1,
                    "verified frames carry sequence numbers"
                );
                self.journal_cursor += frame.whole;
                counts.entries_examined += 1;
                counts.bytes_read += frame.whole;
                true
            }
            Err(_reason) => {
                counts.problems += 1;
                self.damaged = true;
                true
            }
        }
    }
}

/// Canonical shard leaf positions only: two-level hex directories, dot
/// files skipped, symlinks and other shapes never descended into.
fn shard_byte(entry: &fs::DirEntry) -> Option<u8> {
    if entry.file_name().as_encoded_bytes().starts_with(b".") {
        return None;
    }
    if !entry.file_type().ok()?.is_dir() {
        return None;
    }
    u8::from_str_radix(entry.file_name().to_str()?, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal;

    #[test]
    fn packed_scrub_reports_recorded_unrepaired_damage_once_without_writing() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir(root.join("blobs")).unwrap();
        write_journal(root, 0);
        let (packs, _) = crate::packfile::PackStore::open(root).unwrap();
        for bytes in [&b"recorded damage"[..], b"healthy neighbour"] {
            let source = tempfile::tempfile().unwrap();
            source.write_all_at(bytes, 0).unwrap();
            packs
                .append(*blake3::hash(bytes).as_bytes(), bytes.len() as u64, source)
                .unwrap();
        }
        packs.sync_pending().unwrap();
        assert!(
            packs
                .mark_damaged(blake3::hash(b"recorded damage").as_bytes())
                .unwrap()
        );
        drop(packs);
        let before = fs::read(root.join("packs/00000000.pack")).unwrap();
        let scrub = Scrub::new(true, 0);
        let session = scrub.start(root).unwrap();
        loop {
            let slice = scrub.next(&session, Some(1), Some(1024)).unwrap();
            if slice.state == SliceState::Complete {
                assert_eq!(slice.cumulative.objects_checked, 1);
                assert_eq!(slice.cumulative.problems, 1);
                break;
            }
            assert_eq!(slice.state, SliceState::Pending);
        }
        assert_eq!(fs::read(root.join("packs/00000000.pack")).unwrap(), before);
    }

    #[test]
    fn packed_scrub_counts_records_and_reports_corruption_in_bounded_slices() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir(root.join("blobs")).unwrap();
        write_journal(root, 0);
        let (packs, _) = crate::packfile::PackStore::open(root).unwrap();
        let bytes = b"packed scrub payload";
        let id = *blake3::hash(bytes).as_bytes();
        let source = tempfile::tempfile().unwrap();
        source.write_all_at(bytes, 0).unwrap();
        packs.append(id, bytes.len() as u64, source).unwrap();
        packs.sync_pending().unwrap();
        let scrub = Scrub::new(true, 0).with_packs(packs);
        let session = scrub.start(root).unwrap();
        loop {
            let slice = scrub.next(&session, Some(1), Some(1024)).unwrap();
            assert!(slice.counts.bytes_read <= 1024);
            assert!(slice.counts.entries_examined <= 1);
            if slice.state == SliceState::Complete {
                assert_eq!(slice.cumulative.objects_checked, 1);
                assert_eq!(slice.cumulative.problems, 0);
                break;
            }
            assert_eq!(slice.state, SliceState::Pending);
        }
        let file = fs::OpenOptions::new()
            .write(true)
            .open(root.join("packs/00000000.pack"))
            .unwrap();
        file.write_all_at(b"X", 40).unwrap();
        let session = scrub.start(root).unwrap();
        loop {
            let slice = scrub.next(&session, Some(1), Some(1024)).unwrap();
            if slice.state == SliceState::Error {
                assert_eq!(slice.cumulative.problems, 1);
                break;
            }
            assert_eq!(slice.state, SliceState::Pending);
        }
        let retry = scrub.next(&session, Some(1), Some(1024)).unwrap();
        assert_eq!(retry.state, SliceState::Error);
        assert_eq!(retry.cumulative.problems, 1);
    }

    fn leaf(root: &Path, a: u8, b: u8, files: &[(&str, &[u8])]) -> PathBuf {
        let dir = root
            .join("blobs")
            .join(format!("{a:02x}"))
            .join(format!("{b:02x}"));
        fs::create_dir_all(&dir).unwrap();
        for (name, bytes) in files {
            fs::write(dir.join(name), bytes).unwrap();
        }
        dir
    }

    /// A minimal but real journal: header frame (fixed test identity), one
    /// vault header whose ETag is the real digest of its payload, and a few
    /// contiguous records.
    fn write_journal(root: &Path, records: usize) -> u64 {
        let id: journal::Id = [7u8; 16];
        let mut off = 0u64;
        let header = journal::encode(&id, 0, journal::HEADER, &[&3u32.to_be_bytes()]);
        fs::write(root.join("journal"), &header).unwrap();
        off += header.len() as u64;
        let payload = *b"the-vault-json-payload";
        let etag = *blake3::hash(&payload).as_bytes();
        let vault = journal::encode(
            &id,
            off,
            journal::VAULT,
            &[&1u64.to_be_bytes(), &etag, &payload],
        );
        append(root, &vault);
        off += vault.len() as u64;
        for seq in 1..=records {
            let mut fields = Vec::new();
            fields.extend_from_slice(&(seq as u64).to_be_bytes());
            fields.push(0u8); // device_len: empty device
            fields.extend_from_slice(&[seq as u8; 16]); // record id
            fields.extend_from_slice(b"payload-bytes");
            let frame = journal::encode(&id, off, journal::LOG, &[&fields]);
            append(root, &frame);
            off += frame.len() as u64;
        }
        off
    }

    fn append(root: &Path, bytes: &[u8]) {
        use std::io::Write;
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(root.join("journal"))
            .unwrap();
        f.write_all(bytes).unwrap();
    }

    fn run_all(scrub: &Scrub, root: &Path) -> Counts {
        let id = scrub.start(root).unwrap();
        let mut total = Counts::default();
        loop {
            let s = scrub.next(&id, Some(256), None).unwrap();
            total.add(&s.counts);
            if s.state == SliceState::Complete {
                break;
            }
            assert_ne!(s.state, SliceState::Error, "unexpected error slice");
        }
        total
    }

    #[test]
    fn detects_hash_mismatch_bad_and_zero_length_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let good = b"hello";
        leaf(
            root,
            1,
            2,
            &[(&hex::encode(blake3::hash(good).as_bytes()), good)],
        );
        // A corrupted object: filename hash does not match content.
        let bad_name = hex::encode([2u8; 32]);
        leaf(root, 3, 4, &[(&bad_name, b"wrong")]);
        // A .bad marker and a zero-length file count as damage by shape.
        leaf(
            root,
            5,
            6,
            &[(&format!("{}.bad", hex::encode([3u8; 32])), b"x")],
        );
        leaf(root, 7, 8, &[(&hex::encode([4u8; 32]), b"")]);
        fs::create_dir_all(root.join("blobs")).unwrap();
        write_journal(root, 0);

        let scrub = Scrub::new(true, 0);
        let total = run_all(&scrub, root);
        assert_eq!(total.objects_checked, 4, "{total:?}");
        assert_eq!(total.problems, 3, "{total:?}");
        assert_eq!(total.unstable, 0, "{total:?}");
        // Non-mutating: no .bad was created or removed anywhere.
        assert!(root.join("blobs/03/04").join(&bad_name).exists());
    }

    #[test]
    fn journal_prefix_is_verified_frame_by_frame() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("blobs")).unwrap();
        write_journal(root, 3);
        let scrub = Scrub::new(true, 0);
        let total = run_all(&scrub, root);
        // Header + vault header + 3 records = 5 verified frames.
        assert!(total.entries_examined >= 5, "{total:?}");
        assert_eq!(total.problems, 0, "{total:?}");
        // A flipped byte inside the journal stops the walk with one problem
        // and never searches a damaged suffix.
        let path = root.join("journal");
        let mut bytes = fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        fs::write(&path, &bytes).unwrap();
        let scrub = Scrub::new(true, 0);
        let id = scrub.start(root).unwrap();
        let mut total = Counts::default();
        loop {
            let s = scrub.next(&id, Some(256), None).unwrap();
            total.add(&s.counts);
            if matches!(s.state, SliceState::Error | SliceState::Complete) {
                assert_eq!(s.state, SliceState::Error);
                break;
            }
        }
        assert_eq!(total.problems, 1, "{total:?}");
    }

    #[test]
    fn journal_scrub_verifies_guard_bytes_on_large_frames() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("blobs")).unwrap();

        let id: journal::Id = [0xA5u8; 16];
        let mut off = 0u64;
        let header = journal::encode(&id, 0, journal::HEADER, &[&3u32.to_be_bytes()]);
        fs::write(root.join("journal"), &header).unwrap();
        off += header.len() as u64;

        // Payloads >= 256 bytes produce non-zero guard padding (`pad >= 2`),
        // exercising the guard-byte slice check in `check_prefix_frame`.
        let vault_payload = vec![0x42u8; 512];
        let etag = *blake3::hash(&vault_payload).as_bytes();
        let vault = journal::encode(
            &id,
            off,
            journal::VAULT,
            &[&1u64.to_be_bytes(), &etag, &vault_payload],
        );
        let vault_off = off;
        append(root, &vault);
        off += vault.len() as u64;

        let mut fields = Vec::new();
        fields.extend_from_slice(&1u64.to_be_bytes());
        fields.push(0u8);
        fields.extend_from_slice(&[0x11u8; 16]);
        fields.extend_from_slice(&vec![0x5Au8; 600]);
        let record = journal::encode(&id, off, journal::LOG, &[&fields]);
        let record_off = off;
        append(root, &record);

        // Valid large frames must pass live scrub with zero problems.
        let scrub = Scrub::new(true, 0);
        let total = run_all(&scrub, root);
        assert_eq!(total.entries_examined, 3, "{total:?}");
        assert_eq!(total.problems, 0, "{total:?}");

        // Direct check: corrupting a guard byte in `buf[PREFIX..PREFIX + pad]`
        // must fail with "valid frame after damaged guard".
        let mut state = PrefixState::default();
        check_prefix_frame(&header, 0, &mut state).unwrap();
        check_prefix_frame(&vault, vault_off, &mut state).unwrap();
        let mut bad_record = record.clone();
        // `journal::PREFIX` is 9 bytes; `pad` is >= 2 for a 600+ byte body.
        assert_eq!(bad_record[journal::PREFIX], 0);
        bad_record[journal::PREFIX] = 0xFF;
        assert_eq!(
            check_prefix_frame(&bad_record, record_off, &mut state)
                .err()
                .expect("corrupted guard must fail"),
            "valid frame after damaged guard"
        );

        // Corrupting the guard byte on disk must fail live scrub with 1 problem.
        let path = root.join("journal");
        let mut bytes = fs::read(&path).unwrap();
        bytes[record_off as usize + journal::PREFIX] = 0xFF;
        fs::write(&path, &bytes).unwrap();
        let scrub = Scrub::new(true, 0);
        let id = scrub.start(root).unwrap();
        let mut total = Counts::default();
        loop {
            let s = scrub.next(&id, Some(256), None).unwrap();
            total.add(&s.counts);
            if matches!(s.state, SliceState::Error | SliceState::Complete) {
                assert_eq!(s.state, SliceState::Error);
                break;
            }
        }
        assert_eq!(total.problems, 1, "{total:?}");
    }

    #[test]
    fn truncated_captured_prefix_is_an_identity_error() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("blobs")).unwrap();
        write_journal(root, 4);
        let scrub = Scrub::new(true, 0);
        let id = scrub.start(root).unwrap();
        let s = scrub.next(&id, Some(256), None).unwrap();
        assert_eq!(s.state, SliceState::Complete);
        scrub.drain();
        // A fresh session captures a new boundary, then the journal is
        // truncated below it (a lost write after the fact): refuse.
        let id = scrub.start(root).unwrap();
        let mut bytes = fs::read(root.join("journal")).unwrap();
        let n = bytes.len();
        bytes.truncate(n - 10);
        fs::write(root.join("journal"), &bytes).unwrap();
        let s = scrub.next(&id, Some(256), None).unwrap();
        assert_eq!(s.state, SliceState::Error);
    }

    #[test]
    fn pinned_namespace_never_descends_or_follows_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("blobs")).unwrap();
        write_journal(root, 1);
        // A symlinked shard directory was not listed at start and is never
        // descended into.
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret"), b"no").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("blobs/0a")).unwrap();
        // A symlink at a canonical blob name is a finding (a stable shape),
        // counted without following it. The linked-to blob itself is valid.
        let payload = [5u8; 32];
        let real = leaf(
            root,
            1,
            2,
            &[(&hex::encode(blake3::hash(&payload).as_bytes()), &payload)],
        );
        let target_leaf = leaf(root, 3, 4, &[]);
        std::os::unix::fs::symlink(
            real.join(hex::encode([5u8; 32])),
            target_leaf.join(hex::encode([6u8; 32])),
        )
        .unwrap();
        let scrub = Scrub::new(true, 0);
        let total = run_all(&scrub, root);
        // Two entries examined as objects: the valid blob and the symlink.
        assert_eq!(total.objects_checked, 2, "{total:?}");
        assert_eq!(
            total.problems, 1,
            "only the symlink is a finding: {total:?}"
        );
        assert_eq!(total.unstable, 0, "{total:?}");
        // The linked target was never read through the link.
        assert!(outside.path().join("secret").exists());

        // Swapping the journal name to a symlink stops the session.
        let scrub = Scrub::new(true, 0);
        let id = scrub.start(root).unwrap();
        let tmp = root.join("journal.copy");
        fs::copy(root.join("journal"), &tmp).unwrap();
        fs::remove_file(root.join("journal")).unwrap();
        std::os::unix::fs::symlink(&tmp, root.join("journal")).unwrap();
        let s = scrub.next(&id, Some(256), None).unwrap();
        assert_eq!(s.state, SliceState::Error);
    }

    #[test]
    fn large_object_continues_across_slices_with_hash_state() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let payload = vec![0xa5u8; 300 * 1024]; // > READ_CHUNK, < MAX_BYTES
        let name = hex::encode(blake3::hash(&payload).as_bytes());
        leaf(root, 1, 2, &[(&name, &payload)]);
        fs::create_dir_all(root.join("blobs")).unwrap();
        let journal_bytes = write_journal(root, 0);
        let scrub = Scrub::new(true, 0);
        let id = scrub.start(root).unwrap();
        let mut slices = 0;
        let mut total = Counts::default();
        loop {
            // Tiny byte budget forces continuation with pinned hash state.
            let s = scrub.next(&id, Some(256), Some(96 * 1024)).unwrap();
            total.add(&s.counts);
            slices += 1;
            assert!(slices < 50, "walk did not converge");
            if s.state == SliceState::Complete {
                break;
            }
        }
        assert!(slices >= 2, "object must span slices: {slices}");
        assert_eq!(total.problems, 0, "{total:?}");
        assert_eq!(total.unstable, 0, "{total:?}");
        assert_eq!(total.bytes_read, payload.len() as u64 + journal_bytes);
    }

    #[test]
    fn cancel_busy_expiry_and_dormancy_are_distinct() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("blobs")).unwrap();
        write_journal(root, 1);
        // Dormant by default: no session, no work, disabled everywhere.
        let off = Scrub::new(false, 0);
        assert!(!off.enabled());
        assert!(off.interval().is_none());
        assert!(off.start(root).is_err());
        // Enabled without a periodic interval: explicit slices only.
        let scrub = Scrub::new(true, 0);
        assert!(scrub.interval().is_none());
        let id = scrub.start(root).unwrap();
        // A second start while busy is refused.
        assert!(scrub.start(root).is_err());
        assert!(scrub.session_live());
        scrub.cancel(&id).unwrap();
        let s = scrub.next(&id, None, None).unwrap();
        assert_eq!(s.state, SliceState::Cancelled);
        // An invalid session id is distinct from expiry.
        assert!(scrub.next("0000000000000000", None, None).is_err());
        // Idle expiry closes the session.
        let scrub2 = Scrub::new(true, 0);
        let id2 = scrub2.start(root).unwrap();
        scrub2.expire_for_test();
        assert!(scrub2.next(&id2, None, None).is_err());
        // A periodic interval is honored and recorded; the periodic driver
        // retires finished sessions.
        let periodic = Scrub::new(true, 1);
        assert_eq!(periodic.interval(), Some(Duration::from_secs(1)));
        let s = periodic.periodic_slice(root);
        assert!(matches!(s.state, SliceState::Complete | SliceState::Error));
        periodic.record_cycle(s.state, s.cumulative);
        assert!(periodic.cycle_snapshot().is_some());
        assert!(!periodic.session_live(), "finished session retired");
        // Drain closes a live session.
        let scrub3 = Scrub::new(true, 0);
        let _ = scrub3.start(root).unwrap();
        assert!(scrub3.session_live());
        scrub3.drain();
        assert!(!scrub3.session_live());
    }

    #[test]
    fn tiny_entry_budgets_still_make_progress_and_stay_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let leaf_dir = root.join("blobs/09/09");
        fs::create_dir_all(&leaf_dir).unwrap();
        for i in 0..40u8 {
            let payload = [i; 100];
            fs::write(
                leaf_dir.join(hex::encode(blake3::hash(&payload).as_bytes())),
                payload,
            )
            .unwrap();
        }
        fs::create_dir_all(root.join("blobs")).unwrap();
        write_journal(root, 2);
        let scrub = Scrub::new(true, 0);
        let id = scrub.start(root).unwrap();
        let mut total = Counts::default();
        let mut slices = 0;
        loop {
            let s = scrub.next(&id, Some(4), Some(64 * 1024)).unwrap();
            total.add(&s.counts);
            slices += 1;
            assert!(slices < 200, "walk did not converge");
            assert!(s.counts.entries_examined <= 4, "slice budget exceeded");
            if s.state == SliceState::Complete {
                break;
            }
        }
        assert_eq!(total.problems, 0, "{total:?}");
    }
}
