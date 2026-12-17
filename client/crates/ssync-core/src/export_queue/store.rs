//! Export journal tables inside the SQLCipher store (encrypted under `K_local`).
//! Created lazily; nothing here is plaintext file content. Rows hold node ids,
//! output names, destination path/identity, the bound vault version and the
//! BLAKE3 of the durably staged plaintext prefix.
use super::{ExportJob, ExportKind, valid_output_name};
use crate::{NodeKind, Result, SsyncError, TransferState, browse, index::corrupt, work};
use rusqlite::{Connection, OptionalExtension, params};
use ssync_format::{Hash, Id};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard};

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS export_jobs(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind INTEGER NOT NULL CHECK(kind IN (1,2)),
    state INTEGER NOT NULL CHECK(state IN (0,1,2,3,4)),
    node BLOB NOT NULL,
    dest TEXT NOT NULL,
    dest_dev INTEGER NOT NULL,
    dest_ino INTEGER NOT NULL,
    name TEXT NOT NULL,
    staging TEXT NOT NULL,
    published INTEGER NOT NULL DEFAULT 0,
    feeding INTEGER NOT NULL,
    error TEXT,
    created INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS export_dirs(
    job INTEGER NOT NULL,
    row INTEGER NOT NULL,
    parent_row INTEGER,
    node BLOB NOT NULL,
    name TEXT NOT NULL,
    dev INTEGER,
    ino INTEGER,
    walked INTEGER NOT NULL DEFAULT 0,
    after_kind INTEGER NOT NULL DEFAULT 0,
    after_name TEXT NOT NULL DEFAULT '',
    after_display TEXT NOT NULL DEFAULT '',
    after_id BLOB NOT NULL DEFAULT x'00000000000000000000000000000000',
    PRIMARY KEY(job,row)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS export_entries(
    job INTEGER NOT NULL,
    row INTEGER NOT NULL,
    dir_row INTEGER,
    node BLOB NOT NULL,
    src INTEGER NOT NULL,
    op INTEGER NOT NULL,
    name TEXT NOT NULL,
    alt TEXT NOT NULL,
    size INTEGER NOT NULL,
    state INTEGER NOT NULL DEFAULT 0 CHECK(state IN (0,1,2)),
    staged TEXT NOT NULL,
    staged_dev INTEGER,
    staged_ino INTEGER,
    chunks_done INTEGER NOT NULL DEFAULT 0,
    bytes_done INTEGER NOT NULL DEFAULT 0,
    prefix BLOB,
    error TEXT,
    PRIMARY KEY(job,row)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS export_pending ON export_entries(job,state,row);";

pub(super) fn state_code(s: TransferState) -> i64 {
    match s {
        TransferState::Queued => 0,
        TransferState::Running => 1,
        TransferState::Done => 2,
        TransferState::Failed => 3,
        TransferState::Cancelled => 4,
    }
}
fn state_of(code: i64) -> Result<TransferState> {
    Ok(match code {
        0 => TransferState::Queued,
        1 => TransferState::Running,
        2 => TransferState::Done,
        3 => TransferState::Failed,
        4 => TransferState::Cancelled,
        _ => return Err(corrupt("export job state")),
    })
}
fn conv<T>(r: Result<T>, i: usize) -> rusqlite::Result<T> {
    r.map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Integer, Box::new(e))
    })
}

pub(super) fn exists(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='export_jobs')",
        [],
        |r| r.get(0),
    )?)
}

pub(super) fn random_tag() -> Result<String> {
    Ok(hex::encode(ssync_format::random_id()?))
}

/// The node's current bound version `(src, op)`, its display name and size.
pub(super) fn bound_version(db: &Connection, node: &Id) -> Result<(i64, i64, String, u64)> {
    db.prepare_cached(
        "SELECT src,op,display,size FROM nodes WHERE id=?1 AND visible=1 AND kind=2 AND src IS NOT NULL",
    )?
    .query_row([node], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
    .optional()?
    .ok_or(SsyncError::NotFound)
}

pub(super) fn create(
    db: &mut Connection,
    kind: ExportKind,
    node: &Id,
    want: NodeKind,
    dest: &str,
    (dev, ino): (u64, u64),
    name: Option<String>,
) -> Result<u64> {
    db.execute_batch(SCHEMA)?;
    let tx = db.transaction()?;
    browse::require(&tx, node, want)?;
    let display: String = if *node == ssync_format::ROOT_ID {
        "vault".into()
    } else {
        tx.prepare_cached("SELECT display FROM nodes WHERE id=?1")?
            .query_row([node], |r| r.get(0))?
    };
    let name = name.unwrap_or(display);
    if !valid_output_name(&name) {
        return Err(SsyncError::InvalidArgument("export output name".into()));
    }
    let tag = random_tag()?;
    let staging = match kind {
        ExportKind::File => format!(".ssync-export-{tag}.part"),
        ExportKind::Tree => format!(".ssync-export-{tag}"),
    };
    tx.prepare_cached(
        "INSERT INTO export_jobs(kind,state,node,dest,dest_dev,dest_ino,name,staging,feeding,created)
         VALUES(?1,0,?2,?3,?4,?5,?6,?7,?8,?9)",
    )?
    .execute(params![
        match kind {
            ExportKind::File => 1,
            ExportKind::Tree => 2,
        },
        node,
        dest,
        dev as i64,
        ino as i64,
        name,
        staging,
        matches!(kind, ExportKind::Tree),
        now_ms()
    ])?;
    let id = u64::try_from(tx.last_insert_rowid()).map_err(|_| corrupt("export job id"))?;
    match kind {
        ExportKind::File => {
            let (src, op, _, size) = bound_version(&tx, node)?;
            insert_entry(&tx, id, 0, None, node, src, op, &name, size, &staging)?;
        }
        ExportKind::Tree => {
            tx.prepare_cached(
                "INSERT INTO export_dirs(job,row,parent_row,node,name) VALUES(?1,0,NULL,?2,?3)",
            )?
            .execute(params![id, node, name])?;
        }
    }
    tx.commit()?;
    Ok(id)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn insert_entry(
    db: &Connection,
    job: u64,
    row: i64,
    dir_row: Option<i64>,
    node: &Id,
    src: i64,
    op: i64,
    name: &str,
    size: u64,
    staged: &str,
) -> Result<()> {
    let alt = format!("{name} [{}]", &hex::encode(node)[..8]);
    db.prepare_cached(
        "INSERT INTO export_entries(job,row,dir_row,node,src,op,name,alt,size,staged)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
    )?
    .execute(params![
        job, row, dir_row, node, src, op, name, alt, size, staged
    ])?;
    Ok(())
}

const PUBLIC: &str = "j.id,j.kind,j.state,j.node,j.dest,j.name,j.feeding,j.error,
    (SELECT count(*) FROM export_entries e WHERE e.job=j.id),
    (SELECT count(*) FROM export_entries e WHERE e.job=j.id AND e.state=1),
    (SELECT count(*) FROM export_entries e WHERE e.job=j.id AND e.state=2),
    (SELECT coalesce(sum(size),0) FROM export_entries e WHERE e.job=j.id),
    (SELECT coalesce(sum(bytes_done),0) FROM export_entries e WHERE e.job=j.id)";

fn public_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ExportJob> {
    let kind = match r.get::<_, i64>(1)? {
        1 => ExportKind::File,
        2 => ExportKind::Tree,
        _ => return conv(Err(corrupt("export kind")), 1),
    };
    Ok(ExportJob {
        id: r.get(0)?,
        kind,
        state: conv(state_of(r.get(2)?), 2)?,
        node_id: hex::encode(r.get::<_, Id>(3)?),
        dest_dir: r.get(4)?,
        name: r.get(5)?,
        feeding: r.get(6)?,
        error: r.get(7)?,
        files_total: r.get(8)?,
        files_done: r.get(9)?,
        files_failed: r.get(10)?,
        bytes_total: r.get(11)?,
        bytes_done: r.get(12)?,
    })
}

pub(super) fn list(
    db: &Connection,
    offset: u32,
    limit: u32,
    stop: &AtomicBool,
) -> Result<Vec<ExportJob>> {
    if limit == 0 || !exists(db)? {
        return Ok(Vec::new());
    }
    let sql = format!("SELECT {PUBLIC} FROM export_jobs j ORDER BY j.id DESC LIMIT ?1 OFFSET ?2");
    let mut stmt = db.prepare_cached(&sql)?;
    let mut out = Vec::new();
    for row in stmt.query_map(params![limit, offset], public_row)? {
        work::check(stop)?;
        out.push(row?);
    }
    Ok(out)
}

pub(super) fn state(db: &Connection, id: u64) -> Result<Option<TransferState>> {
    if !exists(db)? {
        return Ok(None);
    }
    let Ok(id) = i64::try_from(id) else {
        return Ok(None);
    };
    db.prepare_cached("SELECT state FROM export_jobs WHERE id=?1")?
        .query_row([id], |r| r.get::<_, i64>(0))
        .optional()?
        .map(state_of)
        .transpose()
}

/// `retry` re-queues entries that failed so a resumed job tries them again.
pub(super) fn set_state(
    db: &mut Connection,
    id: u64,
    to: TransferState,
    error: Option<&str>,
    retry: bool,
) -> Result<()> {
    let tx = db.transaction()?;
    tx.prepare_cached("UPDATE export_jobs SET state=?2, error=?3 WHERE id=?1")?
        .execute(params![id, state_code(to), error])?;
    if retry {
        tx.prepare_cached(
            "UPDATE export_entries SET state=0, error=NULL WHERE job=?1 AND state=2",
        )?
        .execute([id])?;
    }
    tx.commit()?;
    Ok(())
}

pub(super) fn remove(db: &mut Connection, id: u64) -> Result<bool> {
    if !exists(db)? {
        return Ok(false);
    }
    let Ok(id) = i64::try_from(id) else {
        return Ok(false);
    };
    let tx = db.transaction()?;
    tx.prepare_cached("DELETE FROM export_entries WHERE job=?1")?
        .execute([id])?;
    tx.prepare_cached("DELETE FROM export_dirs WHERE job=?1")?
        .execute([id])?;
    let n = tx
        .prepare_cached("DELETE FROM export_jobs WHERE id=?1")?
        .execute([id])?;
    tx.commit()?;
    Ok(n > 0)
}

/// Job metadata needed by the driver.
#[derive(Clone)]
pub(super) struct Job {
    pub id: u64,
    pub kind: ExportKind,
    pub node: Id,
    pub dest: String,
    pub dest_id: (u64, u64),
    pub name: String,
    pub staging: String,
    pub published: bool,
    pub feeding: bool,
}
pub(super) fn job(db: &Connection, id: u64) -> Result<Option<Job>> {
    if !exists(db)? {
        return Ok(None);
    }
    db.prepare_cached(
        "SELECT id,kind,node,dest,dest_dev,dest_ino,name,staging,published,feeding FROM export_jobs WHERE id=?1",
    )?
    .query_row([id], |r| {
        Ok(Job {
            id: r.get(0)?,
            kind: if r.get::<_, i64>(1)? == 1 {
                ExportKind::File
            } else {
                ExportKind::Tree
            },
            node: r.get(2)?,
            dest: r.get(3)?,
            dest_id: (r.get::<_, i64>(4)? as u64, r.get::<_, i64>(5)? as u64),
            name: r.get(6)?,
            staging: r.get(7)?,
            published: r.get(8)?,
            feeding: r.get(9)?,
        })
    })
    .optional()
    .map_err(Into::into)
}
/// Oldest ready job in the active subtree, then oldest ready job overall. A
/// tree row left `Done` but unpublished by an older build (settled before its
/// rename) is ready too, so a restart reconciles it instead of stranding it.
///
/// Ready jobs are read in creation order and each ancestry is checked the way
/// every other focus consumer checks it, so the cost follows the number of
/// jobs, never the size of the focused subtree (which holds most of a large
/// vault's rows). This runs for every job selected and at every boundary after
/// a focus change. Root focus covers every job: there the oldest is the answer.
pub(super) fn next_ready(db: &Connection, folder: Option<Id>) -> Result<Option<u64>> {
    if !exists(db)? {
        return Ok(None);
    }
    let mut stmt = db.prepare_cached(
        "SELECT id,node FROM export_jobs j
         WHERE j.state IN (0,1) OR (j.state=2 AND j.kind=2 AND j.published=0)
         ORDER BY j.created,j.id",
    )?;
    let mut rows = stmt.query([])?;
    let Some(first) = rows.next()? else {
        return Ok(None);
    };
    let (oldest, node): (u64, Id) = (first.get(0)?, first.get(1)?);
    if in_subtree(db, node, folder)? {
        return Ok(Some(oldest));
    }
    while let Some(row) = rows.next()? {
        let node: Id = row.get(1)?;
        if in_subtree(db, node, folder)? {
            return Ok(Some(row.get(0)?));
        }
    }
    Ok(Some(oldest))
}
/// Whether `node` is `folder` or lies under it through visible nodes. Without a
/// focus, or with the root as focus, every node qualifies.
fn in_subtree(db: &Connection, node: Id, folder: Option<Id>) -> Result<bool> {
    Ok(folder.is_none_or(|f| f == ssync_format::ROOT_ID)
        || crate::focus::foreground(db, node, folder)?)
}

#[derive(Clone)]
pub(super) struct Dir {
    pub row: i64,
    pub parent_row: Option<i64>,
    pub node: Id,
    pub name: String,
    pub ident: Option<(u64, u64)>,
}
pub(super) fn root_ident(db: &Connection, job: u64) -> Result<Option<(u64, u64)>> {
    Ok(db
        .prepare_cached("SELECT dev,ino FROM export_dirs WHERE job=?1 AND row=0")?
        .query_row([job], |r| {
            let dev: Option<i64> = r.get(0)?;
            let ino: Option<i64> = r.get(1)?;
            Ok(dev.zip(ino).map(|(d, i)| (d as u64, i as u64)))
        })?)
}

pub(super) fn missing_dirs(db: &Connection, job: u64, after: i64, limit: u32) -> Result<Vec<i64>> {
    let mut stmt = db.prepare_cached(
        "SELECT row FROM export_dirs WHERE job=?1 AND row>?2 AND dev IS NULL ORDER BY row LIMIT ?3",
    )?;
    Ok(stmt
        .query_map(params![job, after, limit], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}
pub(super) fn dir_chain(db: &Connection, job: u64, row: i64) -> Result<Vec<Dir>> {
    let mut chain = Vec::new();
    let mut at = Some(row);
    while let Some(r) = at {
        let d = db
            .prepare_cached(
                "SELECT row,parent_row,node,name,dev,ino FROM export_dirs WHERE job=?1 AND row=?2",
            )?
            .query_row(params![job, r], |r| {
                let dev: Option<i64> = r.get(4)?;
                let ino: Option<i64> = r.get(5)?;
                Ok(Dir {
                    row: r.get(0)?,
                    parent_row: r.get(1)?,
                    node: r.get(2)?,
                    name: r.get(3)?,
                    ident: dev.zip(ino).map(|(d, i)| (d as u64, i as u64)),
                })
            })?;
        at = d.parent_row;
        chain.push(d);
        if chain.len() > 4096 {
            return Err(corrupt("export directory chain"));
        }
    }
    chain.reverse();
    Ok(chain)
}
pub(super) fn set_dir_ident(db: &Connection, job: u64, row: i64, id: (u64, u64)) -> Result<()> {
    db.prepare_cached("UPDATE export_dirs SET dev=?3, ino=?4 WHERE job=?1 AND row=?2")?
        .execute(params![job, row, id.0 as i64, id.1 as i64])?;
    Ok(())
}
/// Pins the staging root: the staging name the root sits under and its
/// identity, in one write. The name moves to a fresh random one when the first
/// was found occupied, so a crash never leaves the journal pointing at an
/// object that is not the pinned root.
pub(super) fn set_root(db: &mut Connection, job: u64, staging: &str, id: (u64, u64)) -> Result<()> {
    let tx = db.transaction()?;
    tx.prepare_cached("UPDATE export_jobs SET staging=?2 WHERE id=?1")?
        .execute(params![job, staging])?;
    set_dir_ident(&tx, job, 0, id)?;
    tx.commit()?;
    Ok(())
}

#[derive(Clone)]
pub(super) struct Entry {
    pub row: i64,
    pub dir_row: Option<i64>,
    pub node: Id,
    pub src: u64,
    pub op: usize,
    pub name: String,
    pub alt: String,
    pub size: u64,
    pub staged: String,
    pub staged_id: Option<(u64, u64)>,
    pub chunks_done: u64,
    pub bytes_done: u64,
    pub prefix: Option<Hash>,
}
const ENTRY: &str = "row,dir_row,node,src,op,name,alt,size,staged,staged_dev,staged_ino,chunks_done,bytes_done,prefix";
fn entry_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Entry> {
    let dev: Option<i64> = r.get(9)?;
    let ino: Option<i64> = r.get(10)?;
    Ok(Entry {
        row: r.get(0)?,
        dir_row: r.get(1)?,
        node: r.get(2)?,
        src: r.get(3)?,
        op: r.get(4)?,
        name: r.get(5)?,
        alt: r.get(6)?,
        size: r.get(7)?,
        staged: r.get(8)?,
        staged_id: dev.zip(ino).map(|(d, i)| (d as u64, i as u64)),
        chunks_done: r.get(11)?,
        bytes_done: r.get(12)?,
        prefix: r.get(13)?,
    })
}
/// Next pending entries in feed order (bounded page).
pub(super) fn pending(db: &Connection, job: u64, limit: u32) -> Result<Vec<Entry>> {
    let sql = format!(
        "SELECT {ENTRY} FROM export_entries WHERE job=?1 AND state=0 ORDER BY row LIMIT ?2"
    );
    let mut stmt = db.prepare_cached(&sql)?;
    Ok(stmt
        .query_map(params![job, limit], entry_row)?
        .collect::<rusqlite::Result<_>>()?)
}
/// Every entry with a recorded staging identity (cleanup on remove).
pub(super) fn staged(db: &Connection, job: u64) -> Result<Vec<(Entry, i64)>> {
    let sql = format!(
        "SELECT {ENTRY},state FROM export_entries WHERE job=?1 AND staged_dev IS NOT NULL ORDER BY row"
    );
    let mut stmt = db.prepare_cached(&sql)?;
    Ok(stmt
        .query_map([job], |r| Ok((entry_row(r)?, r.get(14)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Records a (re)created staging file; resets the journaled prefix.
pub(super) fn stage(db: &Connection, job: u64, row: i64, id: (u64, u64), name: &str) -> Result<()> {
    db.prepare_cached(
        "UPDATE export_entries SET staged_dev=?3, staged_ino=?4, staged=?5,
            chunks_done=0, bytes_done=0, prefix=NULL WHERE job=?1 AND row=?2",
    )?
    .execute(params![job, row, id.0 as i64, id.1 as i64, name])?;
    Ok(())
}
/// Durable progress after the staged prefix was fsynced.
pub(super) fn advance(
    db: &Connection,
    job: u64,
    row: i64,
    chunks: u64,
    bytes: u64,
    prefix: &Hash,
) -> Result<()> {
    db.prepare_cached(
        "UPDATE export_entries SET chunks_done=?3, bytes_done=?4, prefix=?5 WHERE job=?1 AND row=?2",
    )?
    .execute(params![job, row, chunks, bytes, prefix])?;
    Ok(())
}
pub(super) fn finish_entry(db: &Connection, job: u64, row: i64, error: Option<&str>) -> Result<()> {
    db.prepare_cached(
        "UPDATE export_entries SET state=?3, error=?4, bytes_done=CASE WHEN ?3=1 THEN size ELSE bytes_done END
         WHERE job=?1 AND row=?2",
    )?
    .execute(params![job, row, if error.is_none() { 1 } else { 2 }, error])?;
    Ok(())
}
/// The tree's no-replace rename is durable: only now is the job `Done`. State
/// and publication flag change in one statement, so no reader ever sees a
/// `Done` tree whose output is not under its final name.
pub(super) fn publish_done(db: &Connection, job: u64) -> Result<()> {
    db.prepare_cached("UPDATE export_jobs SET state=2, error=NULL, published=1 WHERE id=?1")?
        .execute([job])?;
    Ok(())
}
pub(super) fn requeue_running(db: &mut Connection) -> Result<()> {
    if exists(db)? {
        db.execute("UPDATE export_jobs SET state=0 WHERE state=1", [])?;
    }
    Ok(())
}

/// Feeder cursor of the first directory row not fully walked.
#[derive(Clone)]
pub(super) struct Walk {
    pub row: i64,
    pub node: Id,
    pub after_kind: i64,
    pub after_name: String,
    pub after_display: String,
    pub after_id: Id,
}
pub(super) fn next_unwalked(db: &Connection, job: u64) -> Result<Option<Walk>> {
    if !exists(db)? {
        return Ok(None);
    }
    db.prepare_cached(
        "SELECT row,node,after_kind,after_name,after_display,after_id FROM export_dirs
         WHERE job=?1 AND walked=0 ORDER BY row LIMIT 1",
    )?
    .query_row([job], |r| {
        Ok(Walk {
            row: r.get(0)?,
            node: r.get(1)?,
            after_kind: r.get(2)?,
            after_name: r.get(3)?,
            after_display: r.get(4)?,
            after_id: r.get(5)?,
        })
    })
    .optional()
    .map_err(Into::into)
}
/// Durable keyset cursor after one fed page.
#[allow(clippy::too_many_arguments)]
pub(super) fn set_cursor(
    db: &Connection,
    job: u64,
    row: i64,
    kind: i64,
    name: &str,
    display: &str,
    id: &Id,
) -> Result<()> {
    db.prepare_cached(
        "UPDATE export_dirs SET after_kind=?3,after_name=?4,after_display=?5,after_id=?6
         WHERE job=?1 AND row=?2",
    )?
    .execute(params![job, row, kind, name, display, id])?;
    Ok(())
}
pub(super) fn set_walked(db: &Connection, job: u64, row: i64) -> Result<()> {
    db.prepare_cached("UPDATE export_dirs SET walked=1 WHERE job=?1 AND row=?2")?
        .execute(params![job, row])?;
    Ok(())
}
pub(super) fn set_feeding(db: &Connection, job: u64, feeding: bool) -> Result<()> {
    db.prepare_cached("UPDATE export_jobs SET feeding=?2 WHERE id=?1")?
        .execute(params![job, feeding])?;
    Ok(())
}
/// Next entry row number of a job (rows are assigned in feed order).
pub(super) fn next_row(db: &Connection, job: u64) -> Result<i64> {
    Ok(db
        .prepare_cached("SELECT coalesce(max(row),-1)+1 FROM export_entries WHERE job=?1")?
        .query_row([job], |r| r.get(0))?)
}
pub(super) fn insert_dir(
    db: &Connection,
    job: u64,
    row: i64,
    parent: i64,
    node: &Id,
    name: &str,
) -> Result<()> {
    db.prepare_cached(
        "INSERT INTO export_dirs(job,row,parent_row,node,name) VALUES(?1,?2,?3,?4,?5)",
    )?
    .execute(params![job, row, parent, node, name])?;
    Ok(())
}
/// Number of directory rows (the next row index).
pub(super) fn dir_count(db: &Connection, job: u64) -> Result<i64> {
    Ok(db
        .prepare_cached("SELECT count(*) FROM export_dirs WHERE job=?1")?
        .query_row([job], |r| r.get(0))?)
}
/// Journaled bytes of a job: (done, total).
pub(super) fn bytes(db: &Connection, job: u64) -> Result<(u64, u64)> {
    db.prepare_cached(
        "SELECT (SELECT coalesce(sum(bytes_done),0) FROM export_entries WHERE job=?1),
                (SELECT coalesce(sum(size),0) FROM export_entries WHERE job=?1)",
    )?
    .query_row([job], |r| Ok((r.get(0)?, r.get(1)?)))
    .map_err(Into::into)
}
/// Entry counts by state: (pending, published, failed).
pub(super) fn counts(db: &Connection, job: u64) -> Result<(u64, u64, u64)> {
    db.prepare_cached(
        "SELECT count(*) FILTER(WHERE state=0), count(*) FILTER(WHERE state=1), count(*) FILTER(WHERE state=2)
         FROM export_entries WHERE job=?1",
    )?
    .query_row([job], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
    .map_err(Into::into)
}
fn first_error(db: &Connection, job: u64) -> Result<Option<String>> {
    let found: Option<Option<String>> = db
        .prepare_cached("SELECT error FROM export_entries WHERE job=?1 AND state=2 AND error IS NOT NULL ORDER BY row LIMIT 1")?
        .query_row([job], |r| r.get::<_, Option<String>>(0))
        .optional()?;
    Ok(found.flatten())
}
/// Outcome once no entry is pending: `Failed` if any entry failed, else `Done`.
/// `Failed` is written. `Done` is written for a file job, whose entries were
/// each published by their own rename; a tree job stays `Running` until its
/// root rename is durable (`publish_done`), so a crash in between restarts
/// into publication rather than leaving a `Done` job with no output.
pub(super) fn settle(db: &mut Connection, job: u64, kind: ExportKind) -> Result<TransferState> {
    let tx = db.transaction()?;
    let (pending, _, failed) = counts(&tx, job)?;
    let state = if pending > 0 {
        return Err(corrupt("export settled with pending entries"));
    } else if failed > 0 {
        TransferState::Failed
    } else {
        TransferState::Done
    };
    let error = if failed > 0 {
        Some(format!(
            "{failed} file(s) failed: {}",
            first_error(&tx, job)?.unwrap_or_default()
        ))
    } else {
        None
    };
    if state == TransferState::Failed {
        tx.prepare_cached("UPDATE export_jobs SET state=?2, error=?3 WHERE id=?1")?
            .execute(params![job, state_code(state), error])?;
    } else if kind == ExportKind::File {
        publish_done(&tx, job)?;
    }
    tx.commit()?;
    Ok(state)
}
/// Forgets one entry's staging progress: it restarts from byte zero.
pub(super) fn reset_entry(db: &Connection, job: u64, row: i64) -> Result<()> {
    db.prepare_cached(
        "UPDATE export_entries SET chunks_done=0, bytes_done=0, prefix=NULL, staged_dev=NULL, staged_ino=NULL
         WHERE job=?1 AND row=?2",
    )?
    .execute(params![job, row])?;
    Ok(())
}
/// The staging tree vanished: every entry and directory starts over. The root
/// identity is forgotten in the same transaction, before a new root is made,
/// so the next root under that random name is never matched against the old one.
pub(super) fn reset_all(db: &mut Connection, job: u64) -> Result<()> {
    let tx = db.transaction()?;
    tx.prepare_cached(
        "UPDATE export_entries SET state=0, error=NULL, chunks_done=0, bytes_done=0, prefix=NULL,
            staged_dev=NULL, staged_ino=NULL WHERE job=?1",
    )?
    .execute([job])?;
    tx.prepare_cached("UPDATE export_dirs SET dev=NULL, ino=NULL WHERE job=?1")?
        .execute([job])?;
    tx.prepare_cached("UPDATE export_jobs SET published=0 WHERE id=?1")?
        .execute([job])?;
    tx.commit()?;
    Ok(())
}
/// Whether the node still is the version an entry was fed from: visible, same
/// size and source op, and (for a tree) at the same parent and display name.
pub(super) fn still_bound(db: &Connection, e: &Entry, parent: Option<&Id>) -> Result<bool> {
    Ok(db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM nodes WHERE id=?1 AND visible=1 AND kind=2
                AND size=?2 AND src=?3 AND op=?4 AND (?5 IS NULL OR (parent=?5 AND display=?6)))",
        )?
        .query_row(
            params![e.node, e.size, e.src, e.op as i64, parent, e.name],
            |r| r.get(0),
        )?)
}

/// One export driver per session.
pub(super) fn try_lane(lane: &Arc<Mutex<()>>) -> Result<MutexGuard<'_, ()>> {
    lane.try_lock().map_err(|_| {
        SsyncError::Conflict("an export driver is already running for this vault".into())
    })
}
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use ssync_format::ROOT_ID;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn id(n: u64) -> Id {
        u128::from(n).to_be_bytes()
    }
    /// The real schema in memory, so the planner sees the real indexes.
    fn store() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("../schema.sql")).unwrap();
        db
    }
    fn node(db: &Connection, n: u64, parent: u64, kind: i32, visible: bool) {
        db.execute(
            "INSERT INTO nodes(id,parent,name,display,folded,kind,mtime,seq,created,removed,visible,covered,src,op,size,mime,width,height,duration,taken)
             VALUES(?1,?2,?3,?3,'',?4,0,0,0,0,?5,0,?6,0,0,'',0,0,0,0)",
            params![
                id(n).to_vec(),
                id(parent).to_vec(),
                format!("n{n}"),
                kind,
                visible,
                (kind == 2).then_some(1i64)
            ],
        )
        .unwrap();
    }
    fn enqueue(db: &mut Connection, kind: ExportKind, n: u64) -> u64 {
        let want = if kind == ExportKind::File {
            NodeKind::File
        } else {
            NodeKind::Dir
        };
        create(db, kind, &id(n), want, "dest", (1, 1), None).unwrap()
    }
    /// VM instructions one selection takes.
    fn steps(db: &mut Connection, f: impl FnOnce(&Connection)) -> usize {
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        db.progress_handler(
            1,
            Some(move || {
                seen.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
        f(db);
        db.progress_handler(1, None::<fn() -> bool>).unwrap();
        count.load(Ordering::Relaxed)
    }

    /// One focused folder of 1,000 folders with 40 files each, an older job
    /// outside it and a newer one inside.
    fn wide() -> (Connection, u64, u64) {
        let mut db = store();
        db.execute_batch("BEGIN").unwrap();
        node(&db, 1, 0, 1, true);
        node(&db, 999_999, 0, 1, true);
        node(&db, 500_000, 999_999, 2, true);
        for d in 0..1000u64 {
            node(&db, 2 + d, 1, 1, true);
            for i in 0..40u64 {
                node(&db, 10_000 + d * 40 + i, 2 + d, 2, true);
            }
        }
        db.execute_batch("COMMIT").unwrap();
        let outside = enqueue(&mut db, ExportKind::File, 500_000);
        let inside = enqueue(&mut db, ExportKind::File, 10_000 + 999 * 40 + 39);
        (db, outside, inside)
    }

    /// Selection runs for every job picked and at every boundary after a focus
    /// change. It used to walk the whole focused subtree, files included:
    /// 1,066,087 VM instructions on this store, and about 1.4 s per call on a
    /// synthetic 500k-row store in plain SQLite (the real one is encrypted).
    #[test]
    fn next_ready_cost_follows_the_jobs_not_the_focused_subtree() {
        let (mut db, outside, inside) = wide();
        for (folder, expected) in [
            (Some(id(1)), inside),
            (Some(id(999_999)), outside),
            (Some(ROOT_ID), outside),
            (None, outside),
        ] {
            let taken = steps(&mut db, |db| {
                assert_eq!(next_ready(db, folder).unwrap(), Some(expected))
            });
            assert!(taken < 2_000, "{folder:?}: {taken} VM instructions");
        }
    }

    /// Oldest job in the focused subtree, else oldest overall. Root and no
    /// focus are one tier. The focused folder's own tree job, a file directly
    /// in it and a file below it all rank as inside; a path broken by an
    /// invisible node does not. A tree left `Done` but unpublished is ready.
    #[test]
    fn next_ready_prefers_the_oldest_job_in_the_subtree_then_the_oldest_overall() {
        let mut db = store();
        // a/ { nested/ { f1 }, f2 }, b/ { f3 }, with every folder at the root.
        for (n, parent, kind) in [
            (1, 0, 1),
            (2, 1, 1),
            (3, 0, 1),
            (11, 2, 2),
            (12, 1, 2),
            (13, 3, 2),
        ] {
            node(&db, n, parent, kind, true);
        }
        let f3 = enqueue(&mut db, ExportKind::File, 13);
        let f1 = enqueue(&mut db, ExportKind::File, 11);
        let nested = enqueue(&mut db, ExportKind::Tree, 2);
        let f2 = enqueue(&mut db, ExportKind::File, 12);
        let pick = |db: &Connection, folder: Option<u64>| next_ready(db, folder.map(id)).unwrap();
        let done = |db: &Connection, job: u64| {
            db.execute(
                "UPDATE export_jobs SET state=2, published=1 WHERE id=?1",
                [job],
            )
            .unwrap();
        };
        assert_eq!(pick(&db, None), Some(f3));
        assert_eq!(pick(&db, Some(0)), Some(f3), "root focus is one tier");
        assert_eq!(pick(&db, Some(3)), Some(f3));
        assert_eq!(
            pick(&db, Some(2)),
            Some(f1),
            "an older file inside outranks the folder's own job"
        );
        assert_eq!(
            pick(&db, Some(1)),
            Some(f1),
            "a file two levels down is inside"
        );
        // An invisible folder cuts its subtree off from the focus above it.
        db.execute("UPDATE nodes SET visible=0 WHERE id=?1", [id(2).to_vec()])
            .unwrap();
        assert_eq!(
            pick(&db, Some(1)),
            Some(f2),
            "only the direct child is inside now"
        );
        db.execute("UPDATE nodes SET visible=1 WHERE id=?1", [id(2).to_vec()])
            .unwrap();
        // The focused folder's own tree job ranks right after the older file in it.
        done(&db, f1);
        assert_eq!(pick(&db, Some(2)), Some(nested));
        assert_eq!(pick(&db, Some(1)), Some(nested));
        assert_eq!(
            pick(&db, None),
            Some(f3),
            "the folder's job is background without a focus"
        );
        done(&db, nested);
        assert_eq!(pick(&db, Some(1)), Some(f2));
        done(&db, f3);
        assert_eq!(
            pick(&db, None),
            Some(f2),
            "oldest overall once nothing is in the subtree"
        );
        done(&db, f2);
        // A tree row left `Done` but unpublished by an older build is ready again.
        db.execute("UPDATE export_jobs SET published=0 WHERE id=?1", [nested])
            .unwrap();
        assert_eq!(pick(&db, Some(3)), Some(nested));
        assert_eq!(pick(&db, Some(2)), Some(nested));
        db.execute("UPDATE export_jobs SET published=1 WHERE id=?1", [nested])
            .unwrap();
        assert_eq!(pick(&db, None), None);
    }
}
