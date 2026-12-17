//! Separate durable stages: prepared chunks, an exact encrypted append intent, then import memory.
use std::fs::{DirBuilder, File};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

mod append;
mod folder_paths;
pub(crate) use append::{Folder, FolderWitness, Receipt};
pub(crate) use folder_paths::{FolderPaths, Place};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use rustix::fs::{Mode, OFlags, open};
use ssync_format::{Hash, Id, LocalKey, random_id};
use zeroize::Zeroizing;

use crate::{Error, Result, source::Change};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS installation(id INTEGER PRIMARY KEY CHECK(id=1), device BLOB NOT NULL, counter BLOB NOT NULL, undo_required INTEGER NOT NULL DEFAULT 0 CHECK(undo_required IN (0,1,2)), outstanding BLOB, answer_head BLOB);
CREATE TABLE IF NOT EXISTS sources(
    id INTEGER PRIMARY KEY, vault BLOB NOT NULL, path BLOB NOT NULL, size INTEGER, ns TEXT,
    generation INTEGER NOT NULL DEFAULT 0, content_generation INTEGER NOT NULL DEFAULT 0, UNIQUE(vault,path));
CREATE TABLE IF NOT EXISTS imported(
    src INTEGER NOT NULL REFERENCES sources, size INTEGER NOT NULL, ns TEXT NOT NULL, node BLOB NOT NULL,
    seq BLOB NOT NULL, record BLOB NOT NULL, identity BLOB NOT NULL, parent BLOB NOT NULL, generation INTEGER NOT NULL,
    PRIMARY KEY(src,parent,size,ns));
CREATE TABLE IF NOT EXISTS staging(
    src INTEGER PRIMARY KEY REFERENCES sources, size INTEGER NOT NULL, ns TEXT NOT NULL, identity BLOB NOT NULL, fk BLOB NOT NULL, parent BLOB NOT NULL, content_generation INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS chunks(
    src INTEGER NOT NULL REFERENCES staging ON DELETE CASCADE, idx INTEGER NOT NULL,
    digest BLOB NOT NULL, blob BLOB NOT NULL, PRIMARY KEY(src,idx));
CREATE TABLE IF NOT EXISTS preview_attempts(src INTEGER PRIMARY KEY REFERENCES sources, hash BLOB NOT NULL);
CREATE TABLE IF NOT EXISTS made_thumbs(hash BLOB PRIMARY KEY NOT NULL);
CREATE TABLE IF NOT EXISTS staged_thumbs(src INTEGER PRIMARY KEY REFERENCES staging ON DELETE CASCADE, width INTEGER NOT NULL, height INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS undo_diagnoses(record BLOB PRIMARY KEY NOT NULL, seq BLOB NOT NULL);
CREATE TABLE IF NOT EXISTS proposals(id BLOB PRIMARY KEY NOT NULL, vault BLOB NOT NULL, head BLOB NOT NULL, repair INTEGER NOT NULL, answered BLOB);
CREATE TABLE IF NOT EXISTS pending(
    vault BLOB NOT NULL, id BLOB PRIMARY KEY NOT NULL REFERENCES proposals ON DELETE CASCADE, head BLOB NOT NULL, sealed BLOB NOT NULL, repair INTEGER NOT NULL, watching INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS receipts(
    record BLOB NOT NULL REFERENCES proposals ON DELETE CASCADE, src INTEGER NOT NULL REFERENCES sources,
    size INTEGER NOT NULL, ns TEXT NOT NULL, node BLOB NOT NULL, identity BLOB NOT NULL,
    root BLOB NOT NULL, rel BLOB NOT NULL, chain BLOB NOT NULL, canonical BLOB NOT NULL, route BLOB NOT NULL, parent BLOB NOT NULL, content_generation INTEGER NOT NULL, PRIMARY KEY(record,src));
CREATE TABLE IF NOT EXISTS damaged_files(src INTEGER NOT NULL REFERENCES sources, route BLOB NOT NULL, seq BLOB NOT NULL, PRIMARY KEY(src,route,seq));
CREATE TABLE IF NOT EXISTS folder_paths(id INTEGER PRIMARY KEY, parent INTEGER NOT NULL, name BLOB NOT NULL, UNIQUE(parent,name));
CREATE TABLE IF NOT EXISTS damaged_folders(parent_scope BLOB NOT NULL, name TEXT NOT NULL, path INTEGER NOT NULL REFERENCES folder_paths, seq BLOB NOT NULL, scope BLOB NOT NULL, route BLOB NOT NULL, PRIMARY KEY(route,path,seq), UNIQUE(parent_scope,name,path,route,seq));
CREATE TABLE IF NOT EXISTS routes(node BLOB PRIMARY KEY, scope BLOB NOT NULL, seq BLOB NOT NULL, record BLOB NOT NULL, route BLOB NOT NULL);
CREATE TABLE IF NOT EXISTS folders(
    parent_scope BLOB NOT NULL, name TEXT NOT NULL, scope BLOB NOT NULL, seq BLOB NOT NULL, record BLOB NOT NULL, node BLOB NOT NULL,
    PRIMARY KEY(parent_scope,name));
CREATE TABLE IF NOT EXISTS pending_folders(
    record BLOB NOT NULL REFERENCES proposals ON DELETE CASCADE, parent_scope BLOB NOT NULL, name TEXT NOT NULL, scope BLOB NOT NULL,
    path INTEGER NOT NULL REFERENCES folder_paths, node BLOB NOT NULL, route BLOB NOT NULL, PRIMARY KEY(record,parent_scope,name));
CREATE TABLE IF NOT EXISTS stage_encoding(src INTEGER PRIMARY KEY REFERENCES staging ON DELETE CASCADE, fk BLOB NOT NULL, version INTEGER NOT NULL, chunk_size INTEGER NOT NULL);
";

const VERSION: i32 = 17;
/// v16 lacks `stage_encoding`. Its stages (no row) resume with the v1 encoding.
const UPGRADE_16: &str = "BEGIN IMMEDIATE;
CREATE TABLE stage_encoding(src INTEGER PRIMARY KEY REFERENCES staging ON DELETE CASCADE, fk BLOB NOT NULL, version INTEGER NOT NULL, chunk_size INTEGER NOT NULL);
PRAGMA user_version=17;
COMMIT;";

// A source check fences both positive receipts and staged keys/old proposals. A
// remote-only reimport mark fences skips but permits a fully revalidated stage.
pub(crate) fn record_change(db: &Connection, vault: Id, change: Change) -> Result<()> {
    let path = match change {
        Change::Leaf(path) => path,
        Change::Tree(path) => {
            State::invalidate_descendants(db, vault, &path)?;
            path
        }
    };
    db.prepare_cached("UPDATE sources SET generation=generation+1,content_generation=content_generation+1 WHERE vault=? AND path=?")?.execute(params![vault,path.as_os_str().as_encoded_bytes()])?;
    Ok(())
}

/// Compare an observed source to its last size/mtime and any current full stage
/// witness. Discovery and stage selection must make exactly the same decision.
/// Completed receipts deliberately don't compare inode or change time.
pub(crate) fn observe_file(db: &Connection, vault: Id, path: &[u8], stamp: Stamp) -> Result<()> {
    db.prepare_cached("UPDATE sources SET size=?3,ns=?4,generation=generation+1,content_generation=content_generation+1
        WHERE vault=?1 AND path=?2 AND (size IS NOT ?3 OR ns IS NOT ?4 OR EXISTS (
            SELECT 1 FROM staging t WHERE t.src=sources.id AND t.content_generation=sources.content_generation
                AND (t.size!=?3 OR t.ns!=?4 OR t.identity!=?5)))")?
        .execute(params![vault,path,stamp.sql_size()?,stamp.ns.to_string(),stamp.identity()])?;
    Ok(())
}

/// Positive receipts use the node; only a negative diagnosis can also match the
/// requested route after a new creation. The prefix hash is fixed-size at every depth.
#[derive(Clone, Copy)]
pub(crate) struct Destination {
    pub node: Id,
    pub route: ssync_format::Hash,
}

fn damaged(e: rusqlite::Error) -> Error {
    match e.sqlite_error_code() {
        Some(rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt) => {
            Error::Corrupt
        }
        _ => e.into(),
    }
}

/// SQLCipher 4 with default settings, keyed with the raw 32-byte `K_local` (CLIENT_API.md
/// section 4). Every page, WAL frame and journal page is encrypted; temp storage is memory.
pub(crate) fn open_encrypted(path: &Path, key: &LocalKey) -> Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let cipher: Option<String> = db
        .query_row("PRAGMA cipher_version", [], |r| r.get(0))
        .optional()?;
    if cipher.is_none() {
        return Err(Error::State("SQLite was built without encryption".into()));
    }
    {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut sql = Zeroizing::new(String::with_capacity(96));
        sql.push_str("PRAGMA key = \"x'");
        for &b in key.as_bytes() {
            sql.push(HEX[usize::from(b >> 4)] as char);
            sql.push(HEX[usize::from(b & 15)] as char);
        }
        sql.push_str("'\";");
        db.execute_batch(&sql)?;
    }
    db.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL; PRAGMA fullfsync=ON; PRAGMA secure_delete=ON;").map_err(damaged)?;
    Ok(db)
}

/// A per-run encrypted scratch under the locked state dir: never authoritative, rebuilt every
/// run. Returns the connection plus the (path, dev, ino) that `unlink_scratch` checks.
pub(crate) fn open_scratch(
    state_dir: &Path,
    name: &str,
    key: &LocalKey,
    init: &str,
) -> Result<(Connection, (std::path::PathBuf, u64, u64))> {
    // SQLITE_OPEN_NOFOLLOW also checks ancestor components (see State::open).
    let dir = state_dir.canonicalize()?;
    let work = dir.join(WORK_DIR);
    match DirBuilder::new().mode(0o700).create(&work) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let meta = work.symlink_metadata()?;
            if !meta.is_dir() || meta.mode() & 0o077 != 0 {
                return Err(Error::Corrupt);
            }
        }
        Err(e) => return Err(e.into()),
    }
    let path = dir.join(name);
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut side = path.clone().into_os_string();
        side.push(suffix);
        match std::fs::remove_file(side) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    let meta = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?
        .metadata()?;
    let id = (path, meta.dev(), meta.ino());
    match open_encrypted(&id.0, key).and_then(|db| Ok(db.execute_batch(init).map(|()| db)?)) {
        Ok(db) => Ok((db, id)),
        Err(e) => {
            unlink_scratch(&id);
            Err(e)
        }
    }
}

/// Unlinks the scratch only if the path still names the inode we created. Callers unlink
/// before closing the connection so the inode cannot be reused in between.
pub(crate) fn unlink_scratch((path, dev, ino): &(std::path::PathBuf, u64, u64)) {
    if let Ok(meta) = path.symlink_metadata()
        && (meta.dev(), meta.ino()) == (*dev, *ino)
    {
        let _ = std::fs::remove_file(path);
    }
}

/// Amortizes scratch writes: one transaction per `SCRATCH_BATCH` writes keeps encryption and
/// page flushes off the per-row path while the dirty set stays bounded by the batch.
pub(crate) const SCRATCH_BATCH: u32 = 4096;
pub(crate) fn scratch_write(db: &Connection, pending: &mut u32) -> rusqlite::Result<()> {
    if *pending >= SCRATCH_BATCH && !db.is_autocommit() {
        db.execute_batch("COMMIT")?;
    }
    if db.is_autocommit() {
        db.execute_batch("BEGIN")?;
        *pending = 0;
    }
    *pending += 1;
    Ok(())
}

/// Nanoseconds (not the millisecond value in the log) distinguish local versions. TEXT in
/// SQLite avoids truncating filesystem timestamps outside the i64-nanoseconds range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub size: u64,
    pub ns: i128,
    pub change_ns: i128,
    pub dev: u64,
    pub ino: u64,
}

impl Stamp {
    pub(crate) fn identity(self) -> [u8; 32] {
        let mut bytes = [0; 32];
        bytes[..8].copy_from_slice(&self.dev.to_be_bytes());
        bytes[8..16].copy_from_slice(&self.ino.to_be_bytes());
        bytes[16..].copy_from_slice(&self.change_ns.to_be_bytes());
        bytes
    }

    pub(crate) fn sql_size(self) -> Result<i64> {
        i64::try_from(self.size).map_err(|_| Error::State("file size exceeds i64".into()))
    }
}

struct ImportLock(File);

impl Drop for ImportLock {
    fn drop(&mut self) {
        // A concurrent fork may still hold this open file description before exec closes
        // CLOEXEC fds. Explicitly release; don't wait for the very last fd to close.
        let _ = self.0.unlock();
    }
}

// Core cleans regular .ssync-* files at the top level before the writer has its key.
// Only the writer (under its directory lock) cleans the contents of this directory.
pub(crate) const WORK_DIR: &str = ".ssync-writer-work";
const SNAPSHOT_NAME: &str = ".ssync-writer-work/snapshot";
pub(crate) const SCAN_NAME: &str = ".ssync-writer-work/scan";
pub(crate) const REPLAY_NAME: &str = ".ssync-writer-work/replay";

pub(crate) struct Snapshot {
    db: Connection,
}

pub(crate) struct State {
    db: Connection,
    path: std::path::PathBuf,
    vault: Id,
    pub device: Id,
    pub authenticated: std::sync::Arc<crate::journal::Authenticated>,
    _lock: ImportLock,
}

impl State {
    pub fn open(dir: &Path, vault: Id, key: &LocalKey) -> Result<Self> {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let dir = dir.canonicalize()?; // SQLITE_OPEN_NOFOLLOW also checks ancestor components.
        // Import memory of unencrypted pre-release builds. Never migrated, never deleted.
        for name in ["writer.sqlite", "index.sqlite"] {
            match dir.join(name).symlink_metadata() {
                Ok(_) => {
                    return Err(Error::State(format!(
                        "{name} from an unencrypted pre-release build is present; move it away"
                    )));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        let private = |path, create| -> Result<File> {
            let flags =
                create | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
            let f = File::from(
                open(path, flags, Mode::RUSR | Mode::WUSR).map_err(std::io::Error::from)?,
            );
            let meta = f.metadata()?;
            if !meta.is_file() || meta.nlink() != 1 || meta.mode() & 0o077 != 0 {
                return Err(Error::State(
                    "expected a private regular state file with a single link (0600)".into(),
                ));
            }
            Ok(f)
        };
        // Lock the directory inode, including across first publication of writer.db.
        let lock = File::open(&dir)?;
        lock.try_lock()
            .map_err(|e| Error::State(format!("cannot lock writer state: {e}")))?;
        let lock = ImportLock(lock);
        let work = dir.join(WORK_DIR);
        match work.symlink_metadata() {
            Ok(m) if !m.is_dir() || m.mode() & 0o077 != 0 => return Err(Error::Corrupt),
            Ok(_) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        // SQLite can reuse sidecars left by a hard kill. Apply the same alias checks as for
        // the main DB before letting SQLite recover, truncate or write through them.
        for name in ["writer.db-journal", "writer.db-wal", "writer.db-shm"] {
            let path = dir.join(name);
            match path.symlink_metadata() {
                Ok(_) => drop(private(path, OFlags::empty())?),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        let path = dir.join("writer.db");
        match private(path.clone(), OFlags::empty()) {
            Ok(f) if f.metadata()?.len() < 4096 || f.metadata()?.len() % 4096 != 0 => {
                return Err(Error::Corrupt);
            }
            Ok(_) => (),
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                let tmp = dir.join(".ssync-writer-creating");
                // Interrupted first creation: the only authoritative name is writer.db.
                match std::fs::remove_file(&tmp) {
                    Ok(()) => (),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e.into()),
                }
                let file = private(tmp.clone(), OFlags::CREATE | OFlags::EXCL)?;
                let db = open_encrypted(&tmp, key)?;
                db.execute_batch("PRAGMA journal_mode=MEMORY; BEGIN IMMEDIATE;")?;
                db.execute_batch(SCHEMA)?;
                db.pragma_update(None, "user_version", VERSION)?;
                #[cfg(test)]
                kills::creation_cut();
                db.execute(
                    "INSERT INTO installation(id,device,counter) VALUES(1,?,?)",
                    params![random_id()?, 0u64.to_be_bytes()],
                )?;
                db.execute_batch("COMMIT;")?;
                db.close().map_err(|(_, e)| e)?;
                file.sync_all()?;
                let dir_fd = File::open(&dir)?;
                // Even a non-cooperating creator must not lose an existing final DB.
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                rustix::fs::renameat_with(
                    &dir_fd,
                    ".ssync-writer-creating",
                    &dir_fd,
                    "writer.db",
                    rustix::fs::RenameFlags::NOREPLACE,
                )
                .map_err(std::io::Error::from)?;
                #[cfg(not(any(target_os = "macos", target_os = "linux")))]
                std::fs::rename(tmp, &path)?; // Directory flock serializes all writers
                dir_fd.sync_all()?;
            }
            Err(e) => return Err(e),
        }
        let mut db = open_encrypted(&path, key)?;
        Self::upgrade(&db)?;
        let device = Self::validate(&db)?;
        let (marked, intent): (u8, Option<Id>) = db.query_row(
            "SELECT undo_required,outstanding FROM installation WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if marked != 0 {
            let snap_path = dir.join(SNAPSHOT_NAME);
            private(snap_path.clone(), OFlags::empty())?;
            for suffix in ["-wal", "-shm", "-journal"] {
                match private(
                    dir.join(format!("{SNAPSHOT_NAME}{suffix}")),
                    OFlags::empty(),
                ) {
                    Ok(_) => (),
                    Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e),
                }
            }
            let snapshot = open_encrypted(&snap_path, key)?;
            Self::upgrade(&snapshot)?;
            if Self::validate(&snapshot)? != device {
                return Err(Error::Corrupt);
            }
            Self::overlay_evidence(&snapshot, &path, key, intent.filter(|_| marked == 2))?;
            Self::finish_undo(&snapshot, &mut db)?;
        }
        Self::remove_scratch(&dir)?;
        Self::discard_answered(&db)?;
        // An interrupted generator may already have produced the JPEG. Only a
        // normal return without bytes was allowed to disarm its own intent.
        db.execute_batch("BEGIN; INSERT OR IGNORE INTO made_thumbs SELECT hash FROM preview_attempts; DELETE FROM preview_attempts; COMMIT;")?;
        db.execute_batch("PRAGMA journal_mode=WAL;")
            .map_err(damaged)?;
        Ok(Self {
            db,
            path,
            device,
            vault,
            authenticated: Default::default(),
            _lock: lock,
        })
    }

    fn remove_scratch(dir: &Path) -> Result<()> {
        for name in [SNAPSHOT_NAME, SCAN_NAME, REPLAY_NAME] {
            for suffix in ["", "-wal", "-shm", "-journal"] {
                match std::fs::remove_file(dir.join(format!("{name}{suffix}"))) {
                    Ok(()) => (),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e.into()),
                }
            }
        }
        match std::fs::remove_dir(dir.join(WORK_DIR)) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }

    // Keep the WAL bounded even if every file in a large run needed an append.
    fn discard_answered(db: &Connection) -> Result<()> {
        let mut next = db.prepare_cached("DELETE FROM proposals WHERE id=(SELECT id FROM proposals WHERE answered IS NOT NULL LIMIT 1)")?;
        while next.execute([])? != 0 {}
        db.execute("DELETE FROM undo_diagnoses", [])?;
        Ok(())
    }

    /// Locked writer state directory; scratch files live under its work subdirectory.
    pub(crate) fn state_dir(&self) -> &Path {
        self.path.parent().expect("writer directory")
    }

    pub fn discard_if_settled(&self) -> Result<()> {
        if !self
            .db
            .query_row("SELECT undo_required FROM installation", [], |r| {
                r.get::<_, bool>(0)
            })?
        {
            Self::remove_scratch(self.path.parent().expect("writer directory"))?;
            Self::discard_answered(&self.db)?;
        }
        Ok(())
    }

    fn upgrade(db: &Connection) -> Result<()> {
        let version = db
            .pragma_query_value(None, "user_version", |r| r.get::<_, i32>(0))
            .map_err(damaged)?;
        if version == 16 {
            db.execute_batch(UPGRADE_16).map_err(damaged)?;
        }
        Ok(())
    }

    fn validate(db: &Connection) -> Result<Id> {
        // SQLite can read the schema even if a later page was cut off. Its authenticated
        // header page count is the logical size (including committed WAL frames).
        if db
            .query_row("PRAGMA quick_check(1)", [], |r| r.get::<_, String>(0))
            .map_err(damaged)?
            != "ok"
        {
            return Err(Error::Corrupt);
        }
        if db
            .pragma_query_value(None, "user_version", |r| r.get::<_, i32>(0))
            .map_err(damaged)?
            != VERSION
        {
            return Err(Error::Corrupt);
        }
        // SQLite strips IF NOT EXISTS and the terminator in sqlite_schema. Check
        // the actual columns and constraints, not just the table names/version.
        let tables = SCHEMA.split(';').map(str::trim).filter(|s| !s.is_empty());
        let actual: usize = db.query_row("SELECT count(*) FROM sqlite_schema WHERE type='table' AND name NOT GLOB 'sqlite_*'", [], |r| r.get(0)).map_err(damaged)?;
        if actual != tables.clone().count() {
            return Err(Error::Corrupt);
        }
        for ddl in tables {
            let sql = ddl.replacen(" IF NOT EXISTS", "", 1);
            if !db
                .prepare_cached("SELECT 1 FROM sqlite_schema WHERE type='table' AND sql=?")
                .map_err(damaged)?
                .exists([sql])
                .map_err(damaged)?
            {
                return Err(Error::Corrupt);
            }
        }
        let device = db
            .query_row("SELECT device FROM installation WHERE id=1", [], |r| {
                r.get(0)
            })
            .map_err(|_| Error::Corrupt)?;
        Ok(device)
    }

    // Copy only the starting database, never the stream of later WAL frames.
    // SQLite's backup transaction ends before the first worker or network call.
    pub fn snapshot(&self, key: &LocalKey) -> Result<Snapshot> {
        let dir = self.path.parent().expect("writer directory");
        let work = dir.join(WORK_DIR);
        DirBuilder::new().mode(0o700).create(&work)?;
        let path = dir.join(SNAPSHOT_NAME);
        let file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let mut db = open_encrypted(&path, key)?;
        db.execute_batch("PRAGMA journal_mode=MEMORY;")?;
        Self::copy_database(&self.db, &mut db)?;
        file.sync_all()?;
        File::open(work)?.sync_all()?;
        self._lock.0.sync_all()?;
        // Replay can itself report a falling head. No request is issued until the
        // snapshot, both directory entries and the decision in writer.db are durable.
        self.db.execute("UPDATE installation SET undo_required=2, outstanding=NULL, answer_head=NULL WHERE id=1", [])?;
        Ok(Snapshot { db })
    }
    pub fn restore_snapshot(&mut self, snapshot: &Snapshot, key: &LocalKey) -> Result<()> {
        // Already armed. Even if this transaction dies we undo on open; only the
        // uncertain POST's watch (never a positive receipt) may then survive it.
        self.db.execute(
            "UPDATE installation SET undo_required=1, outstanding=NULL WHERE id=1",
            [],
        )?;
        Self::overlay_evidence(&snapshot.db, &self.path, key, None)?;
        Self::finish_undo(&snapshot.db, &mut self.db)
    }

    #[cfg(test)]
    pub fn retreat_cut() {
        kills::undo_cut("retreat reply");
    }

    pub fn answer(&self, head: u64) -> Result<()> {
        self.db.execute(
            "UPDATE installation SET undo_required=0,outstanding=NULL,answer_head=? WHERE id=1",
            [head.to_be_bytes()],
        )?;
        Ok(())
    }
    // Without a durable answer we undo all positive memory. Preserve the run's
    // posted proposals for normal replay (never permission to POST): an earlier
    // landed batch doesn't become a duplicate just because a later answer was lost.
    // Source/path IDs are append-only, so their original numbers still refer to the
    // same entries in the starting database. Write the capsule in one restartable,
    // journaled transaction before SQLite atomically installs the snapshot.
    fn overlay_evidence(
        snapshot: &Connection,
        live: &Path,
        key: &LocalKey,
        outstanding: Option<Id>,
    ) -> Result<()> {
        use std::fmt::Write;
        let mut raw = Zeroizing::new(String::with_capacity(67));
        raw.push_str("x'");
        for b in key.as_bytes() {
            write!(raw, "{b:02x}").expect("write to String");
        }
        raw.push('\'');
        snapshot.execute_batch("PRAGMA journal_mode=DELETE;")?;
        snapshot.execute(
            "ATTACH DATABASE ? AS live KEY ?",
            params![live.as_os_str().as_encoded_bytes(), raw.as_str()],
        )?;
        let tx = snapshot.unchecked_transaction()?;
        // Never restore a pre-change file key.
        tx.execute("DELETE FROM main.staging WHERE content_generation < (SELECT s.content_generation FROM live.sources s WHERE s.id=src)", [])?;
        // Merge negative knowledge before copying proposal rows: even a newly
        // created source may have been invalidated and then confirmed this run.
        tx.execute(
            "INSERT INTO main.sources SELECT * FROM live.sources WHERE generation>0
            ON CONFLICT(id) DO UPDATE SET generation=excluded.generation,
                content_generation=excluded.content_generation,size=excluded.size,ns=excluded.ns
            WHERE excluded.generation>sources.generation",
            [],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO main.made_thumbs SELECT * FROM live.made_thumbs",
            [],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO main.made_thumbs SELECT hash FROM live.preview_attempts",
            [],
        )?;
        // These records were pending at the start of replay. Keep the learned
        // diagnosis, even if the run later repaired it: undo undoes that repair.
        {
            let mut q = tx.prepare("SELECT record,seq FROM live.undo_diagnoses ORDER BY seq")?;
            let mut rows = q.query([])?;
            while let Some(r) = rows.next()? {
                append::diagnose(&tx, r.get(0)?, r.get(1)?)?;
            }
        }
        if let Some(id) = outstanding
            && !tx
                .prepare("SELECT 1 FROM main.pending WHERE id=?")?
                .exists([id])?
        {
            // The transaction either copies every witness set or none. The active
            // pending ID is its completion check on a second interrupted open.
            let mut get = tx.prepare(
                "SELECT id FROM live.proposals WHERE answered IS NOT NULL UNION ALL SELECT ?",
            )?;
            let mut rows = get.query([id])?;
            while let Some(row) = rows.next()? {
                let proposal: Id = row.get(0)?;
                tx.execute("INSERT INTO main.proposals(id,vault,head,repair) SELECT id,vault,head,repair FROM live.proposals WHERE id=?", [proposal])?;
                if tx.execute("INSERT INTO main.pending(vault,id,head,sealed,repair)
                    SELECT vault,id,head,sealed,repair FROM live.pending WHERE id=?1 UNION ALL
                    SELECT vault,id,head,answered,repair FROM live.proposals WHERE id=?1 AND answered IS NOT NULL", [proposal])? != 1 { return Err(Error::Corrupt); }
                tx.execute("INSERT OR IGNORE INTO main.sources SELECT s.* FROM live.receipts r JOIN live.sources s ON r.src=s.id WHERE r.record=?", [proposal])?;
                tx.execute(
                    "INSERT INTO main.receipts SELECT * FROM live.receipts WHERE record=?",
                    [proposal],
                )?;
                if tx
                    .prepare_cached("SELECT 1 FROM live.pending_folders WHERE record=?")?
                    .exists([proposal])?
                {
                    tx.execute("INSERT INTO main.folder_paths SELECT * FROM live.folder_paths WHERE id > coalesce((SELECT max(id) FROM main.folder_paths),0)", [])?;
                    tx.execute("INSERT INTO main.pending_folders SELECT * FROM live.pending_folders WHERE record=?", [proposal])?;
                }
            }
            #[cfg(test)]
            kills::undo_cut("preserving proposals");
            tx.execute(
                "DELETE FROM main.staging WHERE src IN (SELECT src FROM live.staging)",
                [],
            )?;
            tx.execute("INSERT OR IGNORE INTO main.sources SELECT s.* FROM live.sources s JOIN live.staging t ON t.src=s.id WHERE t.content_generation=s.content_generation", [])?;
            tx.execute("INSERT INTO main.staging SELECT t.* FROM live.staging t JOIN main.sources s ON s.id=t.src WHERE t.content_generation=s.content_generation", [])?;
            tx.execute("INSERT INTO main.stage_encoding SELECT e.* FROM live.stage_encoding e JOIN main.staging t ON e.src=t.src AND e.fk=t.fk", [])?;
            tx.execute("INSERT INTO main.chunks SELECT c.* FROM live.chunks c JOIN main.staging t USING(src)", [])?;
            tx.execute("INSERT INTO main.staged_thumbs SELECT t.* FROM live.staged_thumbs t JOIN main.staging USING(src)", [])?;
        }
        tx.commit()?;
        #[cfg(test)]
        kills::undo_cut("proposals committed");
        snapshot.execute_batch("DETACH live;")?;
        Ok(())
    }
    fn finish_undo(snapshot: &Connection, destination: &mut Connection) -> Result<()> {
        // The backup includes the original unmarked installation row. Replacing it and
        // all the run's receipts is one SQLite commit, including on a second interruption.
        #[cfg(test)]
        kills::undo_cut("before copy");
        Self::copy_database(snapshot, destination)?;
        #[cfg(test)]
        kills::undo_cut("after commit");
        Ok(())
    }
    fn copy_database(src: &Connection, dst: &mut Connection) -> Result<()> {
        use rusqlite::backup::{Backup, StepResult};
        if Backup::new(src, dst)?.step(-1)? != StepResult::Done {
            return Err(Error::State("could not copy writer snapshot".into()));
        }
        Ok(())
    }
    pub fn requires_preview(&self, hash: &[u8]) -> Result<bool> {
        Ok(self
            .db
            .prepare_cached("SELECT 1 FROM made_thumbs WHERE hash=?")?
            .exists([hash])?)
    }

    pub fn has_made_thumbnails(&self) -> Result<bool> {
        Ok(self
            .db
            .prepare_cached("SELECT 1 FROM made_thumbs LIMIT 1")?
            .exists([])?)
    }

    pub fn record_change(&self, change: Change) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        record_change(&tx, self.vault, change)?;
        tx.commit()?;
        Ok(())
    }

    pub fn change_count(&self) -> u64 {
        self.db.total_changes()
    }

    pub fn current_skip(&self, skip: crate::journal::Skip, before_planning: u64) -> Result<bool> {
        // The coordinator and journal share this one locked DB connection. No
        // changed rows since planning means no generation could have advanced.
        // Avoid an autocommit read per file on a wholly unchanged rerun.
        if self.change_count() == before_planning {
            return Ok(true);
        }
        Ok(self
            .db
            .prepare_cached("SELECT 1 FROM sources WHERE id=? AND generation=?")?
            .exists(params![skip.src, skip.generation])?)
    }

    pub fn has_sources(&self) -> Result<bool> {
        Ok(self
            .db
            .prepare_cached("SELECT 1 FROM sources WHERE vault=? LIMIT 1")?
            .exists([self.vault])?)
    }

    // A folder POST (or replay) can retreat before stage selection. Compare the
    // scan's observations to the same source facts now, not just in file workers.
    pub fn observe_scan(
        &self,
        entries: impl Iterator<Item = (std::path::PathBuf, Option<Stamp>)>,
    ) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        for (path, file) in entries {
            if let Some(stamp) = file {
                observe_file(&tx, self.vault, path.as_os_str().as_encoded_bytes(), stamp)?;
                Self::invalidate_descendants(&tx, self.vault, &path)?;
            } else {
                record_change(&tx, self.vault, Change::Leaf(path))?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn invalidate_descendants(db: &Connection, vault: Id, path: &Path) -> Result<()> {
        let mut prefix = path.as_os_str().as_encoded_bytes().to_vec();
        if !prefix.ends_with(b"/") {
            prefix.push(b'/');
        }
        // BLOB range ["dir/", "dir0"): component boundary, including non-UTF8 paths.
        let mut end = prefix.clone();
        *end.last_mut().expect("slash") += 1;
        db.prepare_cached("UPDATE sources SET generation=generation+1,content_generation=content_generation+1 WHERE vault=? AND path>=? AND path<?")?.execute(params![vault,prefix,end])?;
        Ok(())
    }

    pub fn confirmed_counter(&self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.db.query_row(
            "SELECT counter FROM installation WHERE id=1",
            [],
            |r| r.get(0),
        )?))
    }

    /// The scan already supplies the inputs for a whole cohort. Commit their initial
    /// stages together; workers must compare the opened file's stamp before using one.
    pub fn stages(
        &mut self,
        paths: impl IntoIterator<Item = (Destination, std::path::PathBuf, Stamp)>,
        framed: bool,
    ) -> Result<Vec<crate::journal::Decision>> {
        let tx = self.db.transaction()?;
        let stages = paths
            .into_iter()
            .map(|(parent, path, stamp)| {
                crate::journal::Journal::stage(
                    &tx,
                    self.vault,
                    parent,
                    &path,
                    stamp,
                    &self.authenticated,
                    framed,
                )
            })
            .collect::<Result<_>>()?;
        tx.commit()?;
        Ok(stages)
    }

    pub fn has_resume_chunks(&self) -> Result<bool> {
        Ok(self
            .db
            .prepare_cached(
                "SELECT 1 FROM staging t JOIN sources s ON t.src=s.id JOIN chunks c ON c.src=t.src
             WHERE s.vault=? AND t.content_generation=s.content_generation AND c.idx>=0 LIMIT 1",
            )?
            .exists([self.vault])?)
    }

    pub fn resume_chunks(&self, dest: Destination, path: &Path, stamp: Stamp) -> Result<Vec<Hash>> {
        crate::journal::Journal::resume_chunks(
            &self.db,
            self.vault,
            dest,
            path,
            stamp,
            &self.authenticated,
        )
    }

    pub fn with_journal<T>(
        &mut self,
        workers: usize,
        work: impl FnOnce(&crate::journal::Journal) -> T,
    ) -> Result<T> {
        crate::journal::Journal::run(
            &mut self.db,
            self.vault,
            workers,
            self.authenticated.clone(),
            work,
        )
    }
}

#[cfg(test)]
mod kills;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undo_cannot_resurrect_an_invalidated_stage_without_any_old_receipt() {
        use crate::journal::Decision;
        let dir = tempfile::tempdir().unwrap();
        let key = LocalKey::from_bytes(&[3; 32]);
        let mut state = State::open(dir.path(), [1; 16], &key).unwrap();
        let first = Stamp {
            size: 1,
            ns: 1,
            change_ns: 1,
            dev: 1,
            ino: 1,
        };
        let lookup = |state: &mut State, stamp| {
            let mut stages = state
                .stages(
                    [(
                        Destination {
                            node: [0; 16],
                            route: [0; 32],
                        },
                        "/photo".into(),
                        stamp,
                    )],
                    false,
                )
                .unwrap();
            let Decision::Upload(stage) = stages.pop().unwrap() else {
                panic!("no completed receipt")
            };
            stage
        };
        let old = lookup(&mut state, first);
        let snapshot = state.snapshot(&key).unwrap();
        let changed = lookup(&mut state, Stamp { ino: 2, ..first });
        assert_ne!(old.key.as_bytes(), changed.key.as_bytes());
        state.restore_snapshot(&snapshot, &key).unwrap();
        let next = lookup(&mut state, first);
        assert!(
            !next.resumed,
            "undo resurrected a discarded key despite seeing the replacement"
        );
    }

    #[test]
    fn v16_upgrade_retains_v1_stage_and_uses_v2_for_new_keys() {
        use crate::journal::Decision;
        use ssync_format::blob::{WRITER_CHUNK_SIZE, WRITER_CHUNK_SIZE_8M};
        let dir = tempfile::tempdir().unwrap();
        let vault = [1; 16];
        let key = LocalKey::from_bytes(&[3; 32]);
        let mut state = State::open(dir.path(), vault, &key).unwrap();
        let dest = Destination {
            node: [0; 16],
            route: [0; 32],
        };
        let stamp = Stamp {
            size: 256 << 20,
            ns: 1,
            change_ns: 1,
            dev: 1,
            ino: 1,
        };
        let lookup = |state: &mut State, path: &str| {
            let Decision::Upload(stage) = state
                .stages([(dest, path.into(), stamp)], false)
                .unwrap()
                .pop()
                .unwrap()
            else {
                panic!("expected staged upload")
            };
            stage
        };
        let original = lookup(&mut state, "/legacy");
        state
            .db
            .execute_batch("DROP TABLE stage_encoding; PRAGMA user_version=16;")
            .unwrap();
        drop(state);

        let mut state = State::open(dir.path(), vault, &key).unwrap();
        let legacy = lookup(&mut state, "/legacy");
        assert!(legacy.resumed);
        assert_eq!((legacy.version, legacy.chunk_size), (0, WRITER_CHUNK_SIZE));
        assert_eq!(legacy.key.as_bytes(), original.key.as_bytes());
        let fresh = lookup(&mut state, "/new");
        assert!(!fresh.resumed);
        assert_eq!((fresh.version, fresh.chunk_size), (2, WRITER_CHUNK_SIZE_8M));
        drop(state);
        let mut state = State::open(dir.path(), vault, &key).unwrap();
        let resumed = lookup(&mut state, "/new");
        assert!(resumed.resumed);
        assert_eq!(
            (resumed.version, resumed.chunk_size),
            (2, WRITER_CHUNK_SIZE_8M)
        );
        assert_eq!(resumed.key.as_bytes(), fresh.key.as_bytes());
    }

    #[test]
    fn existing_incomplete_schema_and_partial_page_are_corrupt() {
        for partial in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let vault = random_id().unwrap();
            let key = LocalKey::from_bytes(&[7; 32]);
            let state = State::open(dir.path(), vault, &key).unwrap();
            if !partial {
                state.db.execute("DROP TABLE chunks", []).unwrap();
            }
            drop(state);
            if partial {
                File::options()
                    .write(true)
                    .open(dir.path().join("writer.db"))
                    .unwrap()
                    .set_len(4097)
                    .unwrap();
            }
            assert!(matches!(
                State::open(dir.path(), vault, &key),
                Err(Error::Corrupt)
            ));
        }
    }

    #[test]
    fn refuses_both_legacy_names() {
        for name in ["index.sqlite", "writer.sqlite"] {
            let dir = tempfile::tempdir().unwrap();
            File::create(dir.path().join(name)).unwrap();
            let result = State::open(dir.path(), [1; 16], &LocalKey::from_bytes(&[7; 32]));
            assert!(matches!(result, Err(Error::State(msg)) if msg.contains(name)));
            assert!(!dir.path().join("writer.db").exists());
        }
    }

    #[test]
    fn lock_is_exclusive_but_a_lingering_fd_cannot_block_restart() {
        let dir = tempfile::tempdir().unwrap();
        let vault = random_id().unwrap();
        let key = LocalKey::from_bytes(&[7; 32]);
        let state = State::open(dir.path(), vault, &key).unwrap();
        let inherited = state._lock.0.try_clone().unwrap();
        assert!(matches!(
            State::open(dir.path(), vault, &key),
            Err(Error::State(_))
        ));
        drop(state);
        let reopened = State::open(dir.path(), vault, &key).unwrap();
        drop(inherited);
        drop(reopened);
    }
}
