//! All source opens are read-only and relative to an open directory handle. Never follow a
//! replaced symlink, including in an ancestor between the scan and the second stability check.
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{Connection, OptionalExtension, params};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, Stat, fstat, open, openat, statat};
use ssync_format::{LocalKey, normalize_name};

use crate::state::{SCAN_NAME, Stamp, State, open_scratch, scratch_write, unlink_scratch};
use crate::{Error, ImportReport, PathIssue, Result};

const DIR: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

pub(crate) struct Source {
    pub root: PathBuf,
    pub(super) named: PathBuf,
    pub(super) dir: File,
    identity: [u8; 16],
}

/// A failed open alone cannot tell a file at the root from a broken ancestor.
/// Carry only a separately observed regular leaf into the unlocked session.
pub(crate) struct FailedRoot {
    pub(super) path: PathBuf,
    pub(super) metadata: std::fs::Metadata,
    error: io::Error,
}

impl FailedRoot {
    fn capture(parent: &File, parent_path: &Path, name: &OsStr, error: io::Error) -> Result<Self> {
        let witness = || {
            let pinned = parent.metadata().ok()?;
            let same_parent = |path: &Path| {
                path.metadata()
                    .is_ok_and(|m| (m.dev(), m.ino()) == (pinned.dev(), pinned.ino()))
            };
            let stat = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).ok()?;
            if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
                return None;
            }
            // Resolve the regular leaf just witnessed, without a directory-only suffix.
            // Receipts use the filesystem's canonical spelling, not the caller's alias.
            let root = parent_path.join(name).canonicalize().ok()?;
            if !same_parent(root.parent()?) {
                return None;
            }
            let leaf = statat(parent, root.file_name()?, AtFlags::SYMLINK_NOFOLLOW).ok()?;
            let metadata = root.symlink_metadata().ok()?;
            (FileType::from_raw_mode(leaf.st_mode) == FileType::RegularFile
                && (leaf.st_dev, leaf.st_ino) == (stat.st_dev, stat.st_ino)
                && same_parent(parent_path)
                && metadata.is_file()
                && (metadata.dev(), metadata.ino()) == (stat.st_dev as u64, stat.st_ino))
                .then_some((root, metadata))
        };
        match witness() {
            Some((path, metadata)) => Ok(Self {
                path,
                metadata,
                error,
            }),
            None => Err(error.into()),
        }
    }

    pub fn reject(
        self,
        dir: &Path,
        vault: ssync_format::Id,
        key: &ssync_format::LocalKey,
    ) -> Result<Source> {
        let dir = Source::separate_root_state(dir, &self.path, &self.metadata)?;
        match dir.join("writer.db").symlink_metadata() {
            Ok(_) => State::open(&dir, vault, key)?.record_change(Change::Tree(self.path))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        Err(self.error.into())
    }
}

/// Materialized only for the current directory, worker cohort or append batch. The
/// identities bind every component to the original walk, even after a process restart.
#[derive(Clone)]
pub(crate) struct Location {
    pub root: PathBuf,
    pub canonical: PathBuf,
    pub rel: PathBuf,
    pub chain: Vec<u8>,
}

/// What the failed witness disproves, expressed in the same canonical namespace
/// as `sources.path`. Only failures allocate a path during a checked walk.
#[derive(Debug)]
pub(crate) enum Change {
    Leaf(PathBuf),
    Tree(PathBuf),
}

#[derive(Debug)]
pub(crate) struct CheckFailure {
    pub change: Change,
    pub error: io::Error,
}

type Check<T> = std::result::Result<T, CheckFailure>;

fn dir_id(dev: u64, ino: u64) -> [u8; 16] {
    let mut id = [0; 16];
    id[..8].copy_from_slice(&dev.to_be_bytes());
    id[8..].copy_from_slice(&ino.to_be_bytes());
    id
}

pub(crate) struct Entry {
    pub base: Box<OsStr>,
    pub parent: usize, // 0 = root; otherwise one plus the index in Tree::dirs.
    pub stamp: Stamp,
}

impl Entry {
    pub fn name(&self) -> String {
        normalize_name(self.base.to_str().expect("validated source name"))
            .expect("validated NFC name")
    }
}

// Reclassification after replay must not delay the physical source fence.
struct ScanReport<'a> {
    report: &'a mut ImportReport,
    remembered: Option<&'a State>,
    root: &'a Path,
}

impl ScanReport<'_> {
    fn issue(&mut self, index: usize, issue: PathIssue, skipped: bool) -> Result<()> {
        if let Some(state) = self.remembered {
            let mut path = self.root.to_owned();
            path.extend(issue.path.components());
            state.record_change(Change::Tree(path))?;
        }
        let rows = if skipped {
            &mut self.report.skipped
        } else {
            &mut self.report.failed
        };
        rows.push_scan(index, issue);
        Ok(())
    }
}

const TY_DIR: i64 = 1;
const TY_FILE: i64 = 2;
const TY_SYMLINK: i64 = 3;
const TY_OTHER: i64 = 4;

fn ty_code(ty: FileType) -> i64 {
    match ty {
        FileType::Directory => TY_DIR,
        FileType::RegularFile => TY_FILE,
        FileType::Symlink => TY_SYMLINK,
        _ => TY_OTHER,
    }
}

fn encode_stamp(s: Stamp) -> [u8; 56] {
    let mut out = [0u8; 56];
    out[0..8].copy_from_slice(&s.size.to_le_bytes());
    out[8..24].copy_from_slice(&s.ns.to_le_bytes());
    out[24..40].copy_from_slice(&s.change_ns.to_le_bytes());
    out[40..48].copy_from_slice(&s.dev.to_le_bytes());
    out[48..56].copy_from_slice(&s.ino.to_le_bytes());
    out
}

fn decode_stamp(bytes: &[u8]) -> Stamp {
    let b: &[u8; 56] = bytes.try_into().expect("validated 56-byte stamp");
    Stamp {
        size: u64::from_le_bytes(b[0..8].try_into().unwrap()),
        ns: i128::from_le_bytes(b[8..24].try_into().unwrap()),
        change_ns: i128::from_le_bytes(b[24..40].try_into().unwrap()),
        dev: u64::from_le_bytes(b[40..48].try_into().unwrap()),
        ino: u64::from_le_bytes(b[48..56].try_into().unwrap()),
    }
}

const SCAN_SCHEMA: &str = "
CREATE TABLE dirs (
    idx INTEGER PRIMARY KEY,
    parent INTEGER NOT NULL,
    base BLOB NOT NULL,
    stamp BLOB NOT NULL
);
CREATE TABLE files (
    idx INTEGER PRIMARY KEY,
    parent INTEGER NOT NULL,
    base BLOB NOT NULL,
    stamp BLOB NOT NULL
);
CREATE TABLE stage (
    seq INTEGER PRIMARY KEY,
    normalized TEXT NOT NULL,
    base BLOB NOT NULL,
    stamp BLOB NOT NULL,
    ty INTEGER NOT NULL
);
CREATE INDEX stage_norm ON stage(normalized);
CREATE TABLE stack (
    seq INTEGER PRIMARY KEY,
    dir_idx INTEGER NOT NULL
);
";

/// Disk-backed encrypted scan catalog. Keeps per-directory staging, DFS stack,
/// directories and files in a SQLCipher 4 scratch file under `.ssync-writer-work/scan`
/// so directory scans stay bounded in RAM even for very large or wide trees.
pub(crate) struct Tree {
    db: Mutex<Option<Connection>>,
    path: Option<(PathBuf, u64, u64)>,
    pending: u32,
    dir_count: usize,
    file_count: usize,
    bytes_total: u64,
    has_framed_file: bool,
}

impl Drop for Tree {
    fn drop(&mut self) {
        // Unlink while the fd is still open (journal_mode=OFF: no sidecars), then close, so
        // the inode cannot be reused between the identity check and the unlink.
        if let Some(path) = &self.path {
            unlink_scratch(path);
        }
        if let Ok(mut guard) = self.db.lock() {
            guard.take();
        }
    }
}

#[cfg(test)]
impl Default for Tree {
    fn default() -> Self {
        Self::memory().expect("in-memory scan tree")
    }
}

impl Tree {
    pub fn open(state_dir: &Path, key: &LocalKey) -> Result<Self> {
        let (db, path) = open_scratch(
            state_dir,
            SCAN_NAME,
            key,
            &format!(
                "PRAGMA locking_mode=EXCLUSIVE;
                 PRAGMA journal_mode=OFF;
                 PRAGMA synchronous=OFF;
                 PRAGMA cache_size=-2000;
                 PRAGMA secure_delete=OFF;
                 {SCAN_SCHEMA}"
            ),
        )?;
        Ok(Self {
            db: Mutex::new(Some(db)),
            path: Some(path),
            pending: 0,
            dir_count: 0,
            file_count: 0,
            bytes_total: 0,
            has_framed_file: false,
        })
    }

    #[cfg(test)]
    pub fn memory() -> Result<Self> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "PRAGMA temp_store=MEMORY;
             PRAGMA journal_mode=OFF;
             PRAGMA synchronous=OFF;
             PRAGMA cache_size=-2000;",
        )?;
        db.execute_batch(SCAN_SCHEMA)?;
        Ok(Self {
            db: Mutex::new(Some(db)),
            path: None,
            pending: 0,
            dir_count: 0,
            file_count: 0,
            bytes_total: 0,
            has_framed_file: false,
        })
    }

    pub fn dir_count(&self) -> usize {
        self.dir_count
    }

    pub fn file_count(&self) -> usize {
        self.file_count
    }

    pub fn bytes_total(&self) -> u64 {
        self.bytes_total
    }

    pub fn has_framed_file(&self) -> bool {
        self.has_framed_file
    }

    #[cfg(test)]
    pub fn push_dir(&mut self, entry: Entry) -> Result<usize> {
        let db = self
            .db
            .get_mut()
            .expect("scan db lock")
            .as_ref()
            .expect("scan db open");
        let idx = self.dir_count;
        db.prepare_cached("INSERT INTO dirs(idx,parent,base,stamp) VALUES(?1,?2,?3,?4)")?
            .execute(params![
                idx as i64,
                entry.parent as i64,
                entry.base.as_bytes(),
                &encode_stamp(entry.stamp)[..],
            ])?;
        self.dir_count += 1;
        Ok(self.dir_count)
    }

    #[cfg(test)]
    pub fn push_file(&mut self, entry: Entry) -> Result<()> {
        let db = self
            .db
            .get_mut()
            .expect("scan db lock")
            .as_ref()
            .expect("scan db open");
        let idx = self.file_count;
        db.prepare_cached("INSERT INTO files(idx,parent,base,stamp) VALUES(?1,?2,?3,?4)")?
            .execute(params![
                idx as i64,
                entry.parent as i64,
                entry.base.as_bytes(),
                &encode_stamp(entry.stamp)[..],
            ])?;
        self.file_count += 1;
        self.bytes_total = self.bytes_total.saturating_add(entry.stamp.size);
        if (ssync_format::blob::MAX_FILE_SIZE_V2_1T + 1..=ssync_format::blob::MAX_FILE_SIZE_V2_2T)
            .contains(&entry.stamp.size)
        {
            self.has_framed_file = true;
        }
        Ok(())
    }

    fn stage_child(&mut self, normalized: &str, base: &OsStr, stamp: Stamp, ty: i64) -> Result<()> {
        let db = self
            .db
            .get_mut()
            .expect("scan db lock")
            .as_ref()
            .expect("scan db open");
        scratch_write(db, &mut self.pending)?;
        db.prepare_cached("INSERT INTO stage(normalized,base,stamp,ty) VALUES(?1,?2,?3,?4)")?
            .execute(params![
                normalized,
                base.as_bytes(),
                &encode_stamp(stamp)[..],
                ty,
            ])?;
        Ok(())
    }

    fn clear_stage(&mut self) -> Result<()> {
        let db = self
            .db
            .get_mut()
            .expect("scan db lock")
            .as_ref()
            .expect("scan db open");
        db.prepare_cached("DELETE FROM stage")?.execute([])?;
        Ok(())
    }

    fn push_stack(&mut self, dir_idx: usize) -> Result<()> {
        let db = self
            .db
            .get_mut()
            .expect("scan db lock")
            .as_ref()
            .expect("scan db open");
        db.prepare_cached("INSERT INTO stack(dir_idx) VALUES(?1)")?
            .execute([dir_idx as i64])?;
        Ok(())
    }

    fn pop_stack(&mut self) -> Result<Option<usize>> {
        let db = self
            .db
            .get_mut()
            .expect("scan db lock")
            .as_ref()
            .expect("scan db open");
        let Some((seq, dir_idx)): Option<(i64, i64)> = db
            .prepare_cached("SELECT seq, dir_idx FROM stack ORDER BY seq DESC LIMIT 1")?
            .query_row([], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?
        else {
            return Ok(None);
        };
        db.prepare_cached("DELETE FROM stack WHERE seq=?1")?
            .execute([seq])?;
        Ok(Some(dir_idx as usize))
    }

    fn observe_staged(&mut self, parent: &Path, state: &State) -> Result<()> {
        let db = self
            .db
            .get_mut()
            .expect("scan db lock")
            .as_ref()
            .expect("scan db open");
        let mut stmt = db.prepare_cached("SELECT base, stamp, ty FROM stage ORDER BY seq")?;
        let mut rows = stmt.query([])?;
        let mut chunk = Vec::with_capacity(256);
        while let Some(row) = rows.next()? {
            let base: Vec<u8> = row.get(0)?;
            let stamp_bytes: Vec<u8> = row.get(1)?;
            let ty: i64 = row.get(2)?;
            let obs = match ty {
                TY_FILE => Some(decode_stamp(&stamp_bytes)),
                TY_DIR => None,
                _ => continue,
            };
            chunk.push((parent.join(OsStr::from_bytes(&base)), obs));
            if chunk.len() == 256 {
                state.observe_scan(chunk.drain(..))?;
            }
        }
        if !chunk.is_empty() {
            state.observe_scan(chunk.into_iter())?;
        }
        Ok(())
    }

    fn drain_staged(
        &mut self,
        parent_index: usize,
        rel: &Path,
        report: &mut ScanReport,
    ) -> Result<()> {
        let db = self
            .db
            .get_mut()
            .expect("scan db lock")
            .as_ref()
            .expect("scan db open");
        let mut stmt =
            db.prepare_cached("SELECT normalized, base, stamp, ty FROM stage ORDER BY normalized")?;
        let mut rows = stmt.query([])?;
        let mut prev: Option<(String, Vec<u8>, [u8; 56], i64)> = None;
        let mut prev_equal = false;
        loop {
            let next = match rows.next()? {
                Some(row) => {
                    let normalized: String = row.get(0)?;
                    let base: Vec<u8> = row.get(1)?;
                    let stamp_vec: Vec<u8> = row.get(2)?;
                    let stamp: [u8; 56] = stamp_vec.try_into().expect("validated 56-byte stamp");
                    let ty: i64 = row.get(3)?;
                    Some((normalized, base, stamp, ty))
                }
                None => None,
            };
            if let Some((norm, base, stamp_bytes, ty)) = prev.take() {
                let equal = next.as_ref().is_some_and(|(n, ..)| *n == norm);
                if prev_equal || equal {
                    report.issue(
                        parent_index,
                        PathIssue::new(
                            rel.join(Path::new(OsStr::from_bytes(&base))),
                            "source names collide after NFC normalization",
                        ),
                        false,
                    )?;
                } else if ty == TY_DIR {
                    let dir_idx = self.dir_count;
                    db.prepare_cached(
                        "INSERT INTO dirs(idx,parent,base,stamp) VALUES(?1,?2,?3,?4)",
                    )?
                    .execute(params![
                        dir_idx as i64,
                        parent_index as i64,
                        &base,
                        &stamp_bytes[..],
                    ])?;
                    self.dir_count += 1;
                    db.prepare_cached("INSERT INTO stack(dir_idx) VALUES(?1)")?
                        .execute([self.dir_count as i64])?;
                } else if ty == TY_FILE {
                    let stamp = decode_stamp(&stamp_bytes);
                    let file_idx = self.file_count;
                    db.prepare_cached(
                        "INSERT INTO files(idx,parent,base,stamp) VALUES(?1,?2,?3,?4)",
                    )?
                    .execute(params![
                        file_idx as i64,
                        parent_index as i64,
                        &base,
                        &stamp_bytes[..],
                    ])?;
                    self.file_count += 1;
                    self.bytes_total = self.bytes_total.saturating_add(stamp.size);
                    if (ssync_format::blob::MAX_FILE_SIZE_V2_1T + 1
                        ..=ssync_format::blob::MAX_FILE_SIZE_V2_2T)
                        .contains(&stamp.size)
                    {
                        self.has_framed_file = true;
                    }
                } else {
                    let reason = if ty == TY_SYMLINK {
                        "symlink"
                    } else {
                        "special file"
                    };
                    report.issue(
                        parent_index,
                        PathIssue::new(rel.join(Path::new(OsStr::from_bytes(&base))), reason),
                        true,
                    )?;
                }
                prev_equal = equal;
            }
            match next {
                Some(item) => prev = Some(item),
                None => break,
            }
        }
        Ok(())
    }

    fn finish_scan(&mut self) -> Result<()> {
        let db = self
            .db
            .get_mut()
            .expect("scan db lock")
            .as_ref()
            .expect("scan db open");
        if !db.is_autocommit() {
            db.execute_batch("COMMIT")?;
        }
        db.execute_batch("DROP TABLE stage; DROP TABLE stack;")?;
        Ok(())
    }

    pub fn dir(&self, index: usize) -> Result<Entry> {
        let guard = self.db.lock().expect("scan db lock");
        let db = guard.as_ref().expect("scan db open");
        Ok(db
            .prepare_cached("SELECT parent, base, stamp FROM dirs WHERE idx=?1")?
            .query_row([index as i64], |r| {
                let parent: i64 = r.get(0)?;
                let base: Vec<u8> = r.get(1)?;
                let stamp: Vec<u8> = r.get(2)?;
                Ok(Entry {
                    parent: parent as usize,
                    base: OsStr::from_bytes(&base).into(),
                    stamp: decode_stamp(&stamp),
                })
            })?)
    }

    pub fn file(&self, index: usize) -> Result<Entry> {
        let guard = self.db.lock().expect("scan db lock");
        let db = guard.as_ref().expect("scan db open");
        Ok(db
            .prepare_cached("SELECT parent, base, stamp FROM files WHERE idx=?1")?
            .query_row([index as i64], |r| {
                let parent: i64 = r.get(0)?;
                let base: Vec<u8> = r.get(1)?;
                let stamp: Vec<u8> = r.get(2)?;
                Ok(Entry {
                    parent: parent as usize,
                    base: OsStr::from_bytes(&base).into(),
                    stamp: decode_stamp(&stamp),
                })
            })?)
    }

    pub fn file_slice(&self, start: usize, limit: usize) -> Result<Vec<Entry>> {
        let guard = self.db.lock().expect("scan db lock");
        let db = guard.as_ref().expect("scan db open");
        let mut stmt = db.prepare_cached(
            "SELECT parent, base, stamp FROM files WHERE idx >= ?1 AND idx < ?2 ORDER BY idx",
        )?;
        let mut rows = stmt.query([start as i64, (start + limit) as i64])?;
        let mut out = Vec::with_capacity(limit);
        while let Some(r) = rows.next()? {
            let parent: i64 = r.get(0)?;
            let base: Vec<u8> = r.get(1)?;
            let stamp: Vec<u8> = r.get(2)?;
            out.push(Entry {
                parent: parent as usize,
                base: OsStr::from_bytes(&base).into(),
                stamp: decode_stamp(&stamp),
            });
        }
        Ok(out)
    }

    pub fn relative(&self, index: usize) -> Result<PathBuf> {
        let guard = self.db.lock().expect("scan db lock");
        let db = guard.as_ref().expect("scan db open");
        let (mut at, leaf): (usize, Vec<u8>) = if index < self.dir_count {
            db.prepare_cached("SELECT parent, base FROM dirs WHERE idx=?1")?
                .query_row([index as i64], |r| {
                    Ok((r.get::<_, i64>(0)? as usize, r.get(1)?))
                })?
        } else {
            db.prepare_cached("SELECT parent, base FROM files WHERE idx=?1")?
                .query_row([(index - self.dir_count) as i64], |r| {
                    Ok((r.get::<_, i64>(0)? as usize, r.get(1)?))
                })?
        };
        let mut components = vec![leaf];
        let mut get_dir = db.prepare_cached("SELECT parent, base FROM dirs WHERE idx=?1")?;
        while at != 0 {
            let (parent, base): (i64, Vec<u8>) =
                get_dir.query_row([(at - 1) as i64], |r| Ok((r.get(0)?, r.get(1)?)))?;
            components.push(base);
            at = parent as usize;
        }
        Ok(components
            .into_iter()
            .rev()
            .map(|b| Path::new(OsStr::from_bytes(&b)).to_owned())
            .collect())
    }

    pub fn directory(&self, source: &Source, mut index: usize) -> Result<Location> {
        let guard = self.db.lock().expect("scan db lock");
        let db = guard.as_ref().expect("scan db open");
        let mut ancestors = Vec::new();
        let mut get_dir = db.prepare_cached("SELECT parent, base, stamp FROM dirs WHERE idx=?1")?;
        while index != 0 {
            let (parent, base, stamp): (i64, Vec<u8>, Vec<u8>) = get_dir
                .query_row([(index - 1) as i64], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?;
            ancestors.push((base, decode_stamp(&stamp)));
            index = parent as usize;
        }
        drop(get_dir);
        drop(guard);
        let mut loc = Location {
            root: source.named.clone(),
            canonical: source.root.clone(),
            rel: PathBuf::new(),
            chain: source.identity.to_vec(),
        };
        for (base, stamp) in ancestors.into_iter().rev() {
            loc.rel.push(Path::new(OsStr::from_bytes(&base)));
            loc.chain.extend(dir_id(stamp.dev, stamp.ino));
        }
        Ok(loc)
    }

    pub fn locate(&self, source: &Source, entry: &Entry) -> Result<Location> {
        let mut loc = self.directory(source, entry.parent)?;
        loc.rel.push(Path::new(&entry.base));
        Ok(loc)
    }
}

pub(crate) fn timestamp(s: &Stat) -> Stamp {
    Stamp {
        size: s.st_size.try_into().unwrap_or(0),
        dev: s.st_dev as u64,
        ino: s.st_ino,
        change_ns: i128::from(s.st_ctime) * 1_000_000_000 + i128::from(s.st_ctime_nsec),
        ns: i128::from(s.st_mtime) * 1_000_000_000 + i128::from(s.st_mtime_nsec),
    }
}

impl Source {
    pub fn open(path: &Path) -> Result<std::result::Result<Self, FailedRoot>> {
        let absolute = std::path::absolute(path)?;
        // Keep `..` and ancestor aliases for kernel resolution, but apply NOFOLLOW
        // to the actual leaf even if the argument ends in a directory-only suffix.
        let named: PathBuf = absolute.components().collect();
        let opened = match (named.parent(), named.file_name()) {
            (Some(path), Some(name)) => match open(path, DIR - OFlags::NOFOLLOW, Mode::empty()) {
                Ok(fd) => {
                    let parent = File::from(fd);
                    match openat(&parent, name, DIR, Mode::empty()) {
                        Err(e @ rustix::io::Errno::NOTDIR) => {
                            return FailedRoot::capture(&parent, path, name, e.into()).map(Err);
                        }
                        other => other,
                    }
                }
                // A searchable but unreadable parent can still admit a directory.
                // Without a pinned parent, never infer a regular-file replacement.
                Err(_) => open(&named, DIR, Mode::empty()),
            },
            _ => open(&named, DIR, Mode::empty()),
        };
        let dir = File::from(opened.map_err(io::Error::from)?);
        let root = named.canonicalize()?;
        let stat = dir.metadata()?;
        let canonical = root.metadata()?;
        if (stat.dev(), stat.ino()) != (canonical.dev(), canonical.ino()) {
            return Err(io::Error::other("source directory replaced").into());
        }
        Ok(Ok(Self {
            dir,
            named,
            root,
            identity: dir_id(stat.dev(), stat.ino()),
        }))
    }

    #[cfg(test)]
    pub fn new(path: &Path) -> Result<Self> {
        Self::open(path)?.map_err(|failed| failed.error.into())
    }

    fn list(
        &self,
        index: usize,
        loc: &Location,
        tree: &mut Tree,
        report: &mut ScanReport,
    ) -> Result<bool> {
        let rel = &loc.rel;
        let list_error = |e| loc.directory_failure(rel, rel.components().count(), e);
        let failed = |tree: &mut Tree, report: &mut ScanReport, e: CheckFailure| {
            tree.clear_stage()?;
            let Change::Tree(path) = e.change else {
                unreachable!("directory check")
            };
            report.issue(
                index,
                PathIssue::new(
                    path.strip_prefix(&self.root).expect("source prefix"),
                    e.error,
                ),
                false,
            )?;
            Ok(false)
        };
        tree.clear_stage()?;
        let fd = match loc.directory(rel) {
            Ok(fd) => fd,
            Err(e) => return failed(tree, report, e),
        };
        let listing = match Dir::read_from(&fd) {
            Ok(list) => list,
            Err(e) => return failed(tree, report, list_error(e.into())),
        };
        for entry in listing {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => return failed(tree, report, list_error(e.into())),
            };
            let name = OsStr::from_bytes(entry.file_name().to_bytes());
            if name == "." || name == ".." {
                continue;
            }
            match statat(&fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(s) => Self::stage_entry(index, rel, name, s, tree, report)?,
                Err(e) => report.issue(index, PathIssue::new(rel.join(name), e), false)?,
            }
        }
        Ok(true)
    }

    fn stage_entry(
        index: usize,
        parent: &Path,
        raw: &OsStr,
        stat: Stat,
        tree: &mut Tree,
        report: &mut ScanReport,
    ) -> Result<()> {
        let ty = FileType::from_raw_mode(stat.st_mode);
        let Some(name) = raw.to_str().and_then(|s| normalize_name(s).ok()) else {
            report.issue(
                index,
                PathIssue::new(parent.join(raw), "invalid name"),
                false,
            )?;
            return Ok(());
        };
        tree.stage_child(&name, raw, timestamp(&stat), ty_code(ty))
    }

    pub fn scan(&self, report: &mut ImportReport, state: &State, key: &LocalKey) -> Result<Tree> {
        let remembered = state.has_sources()?;
        if remembered {
            // Reaching the canonical root also disproves a regular file at any
            // of its directory components, even when the root has no children.
            state.observe_scan(self.root.ancestors().map(|dir| (dir.to_owned(), None)))?;
        }
        let mut tree = Tree::open(state.state_dir(), key)?;
        let mut report = ScanReport {
            report,
            remembered: remembered.then_some(state),
            root: &self.root,
        };
        tree.push_stack(0)?;
        while let Some(next) = tree.pop_stack()? {
            let loc = tree.directory(self, next)?;
            let rel = &loc.rel;
            let listed = self.list(next, &loc, &mut tree, &mut report)?;
            if listed {
                if remembered {
                    let parent = self.root.join(rel);
                    tree.observe_staged(&parent, state)?;
                }
                Self::scan_children(next, rel, &mut tree, &mut report)?;
                tree.clear_stage()?;
            }
        }
        tree.finish_scan()?;
        Ok(tree)
    }

    fn scan_children(
        parent_index: usize,
        rel: &Path,
        tree: &mut Tree,
        report: &mut ScanReport,
    ) -> Result<()> {
        tree.drain_staged(parent_index, rel, report)
    }
}

impl Location {
    fn directory_failure(&self, rel: &Path, depth: usize, error: io::Error) -> CheckFailure {
        let mut path = self.canonical.clone();
        path.extend(rel.components().take(depth));
        CheckFailure {
            change: Change::Tree(path),
            error,
        }
    }

    pub fn leaf(&self) -> Change {
        Change::Leaf(self.canonical.join(&self.rel))
    }

    fn leaf_failure(&self, error: io::Error) -> CheckFailure {
        CheckFailure {
            change: self.leaf(),
            error,
        }
    }

    fn directory(&self, rel: &Path) -> Check<File> {
        let (chain, remainder) = self.chain.as_chunks::<16>();
        let mut ids = chain.iter();
        let fail = |depth, error| self.directory_failure(rel, depth, error);
        let mut fd =
            File::from(open(&self.root, DIR, Mode::empty()).map_err(|e| fail(0, e.into()))?);
        // Both the argument and the canonical receipt key must still reach the
        // pinned directory. Once there, the same no-follow descent checks both.
        if self.root != self.canonical {
            let st = self.canonical.metadata().map_err(|e| fail(0, e))?;
            if chain.first() != Some(&dir_id(st.dev(), st.ino())) {
                return Err(fail(
                    0,
                    io::Error::other("source receipt directory replaced since scan"),
                ));
            }
        }
        let mut names = rel.components();
        let mut depth = 0;
        loop {
            let st = fstat(&fd).map_err(|e| fail(depth, e.into()))?;
            if ids.next() != Some(&dir_id(st.st_dev as u64, st.st_ino)) {
                return Err(fail(
                    depth,
                    io::Error::other("source directory replaced since scan"),
                ));
            }
            match names.next() {
                None if ids.len() == 0 && remainder.is_empty() => return Ok(fd),
                Some(Component::Normal(name)) => {
                    depth += 1;
                    fd = openat(&fd, name, DIR, Mode::empty())
                        .map_err(|e| fail(depth, e.into()))?
                        .into();
                }
                _ => {
                    return Err(fail(
                        depth,
                        io::Error::other("invalid source directory path"),
                    ));
                }
            }
        }
    }

    fn parent(&self) -> Check<(File, &OsStr)> {
        let parent = self
            .rel
            .parent()
            .ok_or_else(|| self.leaf_failure(io::Error::other("missing parent")))?;
        let name = self
            .rel
            .file_name()
            .ok_or_else(|| self.leaf_failure(io::Error::other("missing filename")))?;
        Ok((self.directory(parent)?, name))
    }

    pub fn still_directory(&self) -> std::result::Result<(), Change> {
        self.directory(&self.rel).map(drop).map_err(|e| e.change)
    }

    pub fn file(&self) -> Check<OpenFile<'_>> {
        let (parent, name) = self.parent()?;
        if FileType::from_raw_mode(
            statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|e| self.leaf_failure(e.into()))?
                .st_mode,
        ) != FileType::RegularFile
        {
            return Err(self.leaf_failure(io::Error::other("source is no longer a regular file")));
        }
        let flags =
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
        let fd = File::from(
            openat(&parent, name, flags, Mode::empty()).map_err(|e| self.leaf_failure(e.into()))?,
        );
        let before = fstat(&fd).map_err(|e| self.leaf_failure(e.into()))?;
        if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile {
            return Err(self.leaf_failure(io::Error::other("source is not a regular file")));
        }
        Ok(OpenFile {
            fd,
            stamp: timestamp(&before),
            location: self,
            parent,
            name,
        })
    }

    pub fn matches(&self, stamp: Stamp) -> std::result::Result<(), Change> {
        let (parent, name) = self.parent().map_err(|e| e.change)?;
        self.matches_entry(&parent, name, stamp)
    }

    fn matches_entry(
        &self,
        parent: &File,
        name: &OsStr,
        stamp: Stamp,
    ) -> std::result::Result<(), Change> {
        statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)
            .ok()
            .filter(|st| {
                FileType::from_raw_mode(st.st_mode) == FileType::RegularFile
                    && timestamp(st) == stamp
            })
            .map(|_| ())
            .ok_or_else(|| self.leaf())
    }
}

/// Keep the opened parent while waiting for the first read. Checking its named
/// entry doesn't require walking the whole ancestor chain a second time. Full
/// location checks still guard the read result, POST and acknowledgement.
pub(crate) struct OpenFile<'a> {
    pub fd: File,
    pub stamp: Stamp,
    pub location: &'a Location,
    parent: File,
    name: &'a OsStr,
}
impl OpenFile<'_> {
    pub fn still_named(&self) -> std::result::Result<(), Change> {
        self.location
            .matches_entry(&self.parent, self.name, self.stamp)
    }
}

impl Source {
    /// Resolve even a not-yet-created state directory before making *any* writes.
    pub fn separate_state(&self, dir: &Path) -> Result<PathBuf> {
        Self::separate_root_state(dir, &self.root, &self.dir.metadata()?)
    }

    fn separate_root_state(dir: &Path, root: &Path, source: &std::fs::Metadata) -> Result<PathBuf> {
        let absolute = std::path::absolute(dir)?;
        if absolute.components().any(|c| c == Component::ParentDir) {
            return Err(Error::Argument("use a state directory without '..'".into()));
        }
        for prefix in absolute.ancestors() {
            match prefix.canonicalize() {
                Ok(real) => {
                    let state = real.join(absolute.strip_prefix(prefix).expect("ancestor"));
                    // Lexical prefix comparisons alone are insufficient on case-insensitive
                    // volumes. Compare identities of the existing ancestors before mkdir.
                    let within_source =
                        real.ancestors()
                            .map(std::fs::metadata)
                            .try_fold(false, |seen, m| {
                                let m = m?;
                                Ok::<_, io::Error>(
                                    seen || (m.dev(), m.ino()) == (source.dev(), source.ino()),
                                )
                            })?;
                    if within_source || state.starts_with(root) || root.starts_with(&state) {
                        return Err(Error::Argument(
                            "source and state directories must be disjoint".into(),
                        ));
                    }
                    return Ok(state);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Err(Error::Argument("invalid state directory".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_parent_is_not_a_witness_even_for_the_same_leaf_inode() {
        use std::fs;
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old");
        let new = dir.path().join("new");
        let alias = dir.path().join("alias");
        fs::create_dir(&old).unwrap();
        fs::create_dir(&new).unwrap();
        File::create(old.join("Root")).unwrap();
        fs::hard_link(old.join("Root"), new.join("Root")).unwrap();
        symlink(&old, &alias).unwrap();
        let pinned = File::open(&alias).unwrap();
        fs::remove_file(&alias).unwrap();
        symlink(&new, &alias).unwrap();
        let result = FailedRoot::capture(
            &pinned,
            &alias,
            OsStr::new("Root"),
            io::ErrorKind::NotADirectory.into(),
        );
        assert!(matches!(result, Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotADirectory));
    }

    #[test]
    fn both_spellings_fail_for_colliding_folders_and_files() {
        // APFS cannot create both spellings. Feed the scanner the readdir/stat results
        // a byte-preserving Unix filesystem returns, with real directory/file metadata.
        let dir = tempfile::tempdir().unwrap();
        let d = fstat(File::open(dir.path()).unwrap()).unwrap();
        let f = fstat(File::create(dir.path().join("sample")).unwrap()).unwrap();
        let mut tree = Tree::default();
        let mut report = ImportReport::default();
        let mut scan = ScanReport {
            report: &mut report,
            remembered: None,
            root: dir.path(),
        };
        for (raw, stat) in [
            ("café", d),
            ("cafe\u{301}", d),
            ("café.jpg", f),
            ("cafe\u{301}.jpg", f),
            ("good", f),
        ] {
            Source::stage_entry(
                0,
                Path::new("parent"),
                OsStr::new(raw),
                stat,
                &mut tree,
                &mut scan,
            )
            .unwrap();
        }
        Source::scan_children(0, Path::new("parent"), &mut tree, &mut scan).unwrap();
        assert_eq!(tree.dir_count(), 0);
        assert!(tree.pop_stack().unwrap().is_none());
        assert_eq!(tree.file_count(), 1);
        assert_eq!(tree.file(0).unwrap().name(), "good");
        let failed: std::collections::HashSet<_> = report.failed.iter().map(|i| i.path).collect();
        for name in ["café", "cafe\u{301}", "café.jpg", "cafe\u{301}.jpg"] {
            assert!(failed.contains(&Path::new("parent").join(name)));
        }
    }

    #[test]
    fn bounded_encrypted_scan_semantics_and_cleanup() {
        use std::fs;
        use std::os::unix::fs::symlink;
        use std::sync::Arc;

        let src_dir = tempfile::tempdir().unwrap();
        let state_dir = tempfile::tempdir().unwrap();

        // Build synthetic tree in non-sorted creation order with nested dirs, files, and symlinks.
        let z_dir = src_dir.path().join("z_dir");
        let a_dir = src_dir.path().join("a_dir");
        let sub2 = a_dir.join("sub2");
        let sub1 = a_dir.join("sub1");
        fs::create_dir_all(&z_dir).unwrap();
        fs::create_dir_all(&sub2).unwrap();
        fs::create_dir_all(&sub1).unwrap();
        fs::write(z_dir.join("b.txt"), b"bb").unwrap();
        fs::write(z_dir.join("a.txt"), b"a").unwrap();
        fs::write(sub2.join("deep.txt"), b"dddd").unwrap();
        fs::write(sub1.join("leaf.txt"), b"lll").unwrap();
        fs::write(src_dir.path().join("secret_sentinel_name.txt"), b"12345").unwrap();
        fs::write(src_dir.path().join("a_file.txt"), b"123456").unwrap();
        symlink(
            src_dir.path().join("a_file.txt"),
            src_dir.path().join("link_file"),
        )
        .unwrap();
        symlink(&a_dir, src_dir.path().join("link_dir")).unwrap();

        let vault = [7u8; 16];
        let key = LocalKey::from_bytes(&[0x5au8; 32]);
        let state = State::open(state_dir.path(), vault, &key).unwrap();
        let source = Source::new(src_dir.path()).unwrap();

        // 1. Verify indexed stage sort uses stage_norm without an in-memory temp B-tree.
        {
            let probe = Tree::open(state.state_dir(), &key).unwrap();
            let guard = probe.db.lock().unwrap();
            let db = guard.as_ref().unwrap();
            let mut stmt = db
                .prepare("EXPLAIN QUERY PLAN SELECT normalized, base, stamp, ty FROM stage ORDER BY normalized")
                .unwrap();
            let plan: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            let joined = plan.join(" | ");
            assert!(
                joined.contains("stage_norm") && !joined.contains("TEMP B-TREE"),
                "unexpected query plan: {joined}"
            );
            drop(stmt);
            drop(guard);
            drop(probe);
            assert!(
                !state.state_dir().join(SCAN_NAME).exists(),
                "scan scratch must be unlinked on Drop"
            );
        }

        // 2. Run full encrypted disk-backed Source::scan and verify exact DFS LIFO + NFC ordering.
        let mut report = ImportReport::default();
        let tree = source.scan(&mut report, &state, &key).unwrap();

        // Root children sorted: a_dir, a_file.txt, link_dir, link_file, secret_sentinel_name.txt, z_dir.
        // LIFO stack pushes a_dir (1), then z_dir (2); pops z_dir first, then a_dir (which pushes sub1 (3), sub2 (4); pops sub2 then sub1).
        let expected_dirs = ["a_dir", "z_dir", "a_dir/sub1", "a_dir/sub2"];
        assert_eq!(tree.dir_count(), expected_dirs.len());
        for (i, exp) in expected_dirs.iter().enumerate() {
            assert_eq!(tree.relative(i).unwrap(), PathBuf::from(exp), "dir {i}");
        }

        let expected_files = [
            "a_file.txt",
            "secret_sentinel_name.txt",
            "z_dir/a.txt",
            "z_dir/b.txt",
            "a_dir/sub2/deep.txt",
            "a_dir/sub1/leaf.txt",
        ];
        assert_eq!(tree.file_count(), expected_files.len());
        assert_eq!(tree.bytes_total(), 6 + 5 + 1 + 2 + 4 + 3);
        let sliced = tree.file_slice(0, expected_files.len()).unwrap();
        assert_eq!(sliced.len(), expected_files.len());
        for (i, exp) in expected_files.iter().enumerate() {
            let idx = tree.dir_count() + i;
            assert_eq!(tree.relative(idx).unwrap(), PathBuf::from(exp), "file {i}");
            assert_eq!(
                tree.locate(&source, &sliced[i]).unwrap().rel,
                PathBuf::from(exp)
            );
        }

        // Symlink policy: both file and dir symlinks skipped, never followed.
        let skipped: Vec<_> = report.skipped.iter().map(|i| (i.path, i.reason)).collect();
        assert_eq!(
            skipped,
            vec![
                (PathBuf::from("link_dir"), "symlink".to_string()),
                (PathBuf::from("link_file"), "symlink".to_string()),
            ]
        );
        assert!(report.failed.is_empty());

        // 3. No plaintext on disk: verify encrypted SQLCipher scratch file mode & raw ciphertext.
        let scratch = state.state_dir().join(SCAN_NAME);
        let meta = scratch.symlink_metadata().unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600, "scratch must be 0600");
        let raw = fs::read(&scratch).unwrap();
        assert!(!raw.is_empty(), "encrypted scratch should be non-empty");
        assert!(
            !raw.starts_with(b"SQLite format 3\0"),
            "scratch has plaintext SQLite header"
        );
        for needle in [
            b"secret_sentinel_name.txt".as_slice(),
            b"deep.txt".as_slice(),
            b"z_dir".as_slice(),
        ] {
            assert!(
                !raw.windows(needle.len()).any(|w| w == needle),
                "plaintext filename leaked in scan scratch"
            );
        }

        // 4. ImportReport outliving discard_if_settled() still expands scanned diagnostics cleanly.
        let tree = Arc::new(tree);
        let deep_idx = tree.dir_count() + 4;
        report.failed.entry(&tree, deep_idx, "synthetic".into());
        state.discard_if_settled().unwrap();
        assert!(
            !state.state_dir().join(crate::state::WORK_DIR).exists(),
            "discard_if_settled must remove .ssync-writer-work cleanly"
        );
        let issues: Vec<_> = report.failed.iter().collect();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].path, PathBuf::from("a_dir/sub2/deep.txt"));
        drop(report);
        drop(tree);

        // 5. NFC collision policy on encrypted disk-backed Tree::open.
        let mut coll_tree = Tree::open(state.state_dir(), &key).unwrap();
        let mut coll_report = ImportReport::default();
        let mut scan = ScanReport {
            report: &mut coll_report,
            remembered: None,
            root: src_dir.path(),
        };
        let d_stat = fstat(File::open(&a_dir).unwrap()).unwrap();
        let f_stat = fstat(File::open(src_dir.path().join("a_file.txt")).unwrap()).unwrap();
        for (raw_name, st) in [
            ("zeta", f_stat),
            ("café", d_stat),
            ("cafe\u{301}", d_stat),
            ("café.jpg", f_stat),
            ("cafe\u{301}.jpg", f_stat),
            ("alpha", f_stat),
        ] {
            Source::stage_entry(
                0,
                Path::new("p"),
                OsStr::new(raw_name),
                st,
                &mut coll_tree,
                &mut scan,
            )
            .unwrap();
        }
        Source::scan_children(0, Path::new("p"), &mut coll_tree, &mut scan).unwrap();
        assert_eq!(coll_tree.dir_count(), 0);
        assert_eq!(coll_tree.file_count(), 2);
        assert_eq!(coll_tree.file(0).unwrap().name(), "alpha");
        assert_eq!(coll_tree.file(1).unwrap().name(), "zeta");
        let coll_failed: std::collections::HashSet<_> =
            coll_report.failed.iter().map(|i| i.path).collect();
        for name in ["café", "cafe\u{301}", "café.jpg", "cafe\u{301}.jpg"] {
            assert!(coll_failed.contains(&Path::new("p").join(name)));
        }
        drop(coll_tree);
        assert!(!state.state_dir().join(SCAN_NAME).exists());
    }

    fn stamp(size: u64) -> Stamp {
        Stamp {
            size,
            ns: 0,
            change_ns: 0,
            dev: 1,
            ino: 2,
        }
    }

    // Synthetic, non-space read failure: TEMP views shadow `dirs`/`files` and raise an
    // ordinary SQLite error from inside sqlite3_step (after a successful prepare).
    fn break_tree_reads(tree: &mut Tree) {
        let db = tree.db.get_mut().unwrap().as_ref().unwrap();
        db.create_scalar_function(
            "synthetic_eio",
            1,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8,
            |_| -> rusqlite::Result<i64> {
                Err(rusqlite::Error::UserFunctionError(
                    "synthetic scan read error".into(),
                ))
            },
        )
        .unwrap();
        db.execute_batch(
            "CREATE TEMP VIEW dirs AS SELECT * FROM main.dirs WHERE synthetic_eio(idx);
             CREATE TEMP VIEW files AS SELECT * FROM main.files WHERE synthetic_eio(idx);",
        )
        .unwrap();
    }

    #[test]
    fn tree_read_errors_are_errors_with_diagnostics() {
        use crate::state::{FolderPaths, Place};
        let state_dir = tempfile::tempdir().unwrap();
        let src_dir = tempfile::tempdir().unwrap();
        let key = LocalKey::from_bytes(&[0x5au8; 32]);
        let state = State::open(state_dir.path(), [7u8; 16], &key).unwrap();
        let source = Source::new(src_dir.path()).unwrap();
        let mut tree = Tree::open(state.state_dir(), &key).unwrap();
        let secret = "secret_sentinel_name";
        tree.push_dir(Entry {
            base: OsStr::new(secret).into(),
            parent: 0,
            stamp: stamp(0),
        })
        .unwrap();
        let f = Entry {
            base: OsStr::new(secret).into(),
            parent: 1,
            stamp: stamp(3),
        };
        tree.push_file(Entry {
            base: f.base.clone(),
            parent: 1,
            stamp: f.stamp,
        })
        .unwrap();
        break_tree_reads(&mut tree);
        let tree = std::sync::Arc::new(tree);
        let paths = FolderPaths::new(&source, &tree, &[]);
        let errors = [
            ("dir", tree.dir(0).err()),
            ("file", tree.file(0).err()),
            ("file_slice", tree.file_slice(0, 1).err()),
            ("relative", tree.relative(1).err()),
            ("directory", tree.directory(&source, 1).err()),
            ("locate", tree.locate(&source, &f).err()),
            ("FolderPaths::file", paths.file(0).err()),
            (
                "FolderPaths::location",
                paths.location(Place::Scanned(1)).err(),
            ),
        ];
        for (name, e) in errors {
            let e = e
                .unwrap_or_else(|| panic!("{name}: read error was swallowed"))
                .to_string();
            assert!(e.contains("synthetic scan read error"), "{name}: {e}");
            assert!(!e.contains(secret), "{name}: {e}");
        }
        // Public PathIssues keeps every row and its reason; the read error replaces the path.
        let mut issues = crate::PathIssues::default();
        issues.entry(&tree, 1, "reason".into());
        let all: Vec<_> = issues.iter().collect();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].path, PathBuf::new());
        assert!(
            all[0].reason.starts_with("reason; scan path unavailable: "),
            "{}",
            all[0].reason
        );
        assert!(all[0].reason.contains("synthetic scan read error"));
        assert!(!all[0].reason.contains(secret));
        assert_eq!(issues[0], all[0]);
        // Merging (report_damage) propagates instead of mis-indexing.
        let e = issues
            .merge(std::iter::once(Ok::<_, crate::Error>(PathIssue::new(
                "x", "y",
            ))))
            .unwrap_err()
            .to_string();
        assert!(e.contains("synthetic scan read error"), "{e}");
        assert_eq!(issues.len(), 1);
    }
}
