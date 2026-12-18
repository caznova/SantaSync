//! Shared soft-delete Trash and bounded File Version History (including purged nodes).
//!
//! Trash uses a deterministic root container (`TRASH_DIR_NAME` under `ROOT_ID`, with
//! fixed 16-byte `trash_root_id()`) and deterministic per-origin bucket folders
//! (`trash_bucket_id(&original_parent_id)`, named as 32-char lowercase hex of the
//! original parent ID). Because both use ordinary `PutNode` / `RemoveNode` log ops:
//! - the wire protocol and server remain zero-knowledge and unchanged;
//! - `CheckpointState` (`STATE_VERSION = 1`) and `publish_checkpoint` preserve Trash
//!   and origin parents across devices without reducer divergence;
//! - normal live browsing, search, pins, stats and Finder mounts exclude `trash_root_id()`.
//!
//! Version history lives in additive SQLCipher tables (`node_versions`, `version_frames`,
//! `deleted_meta`, `version_history_settings`, `version_index_state`) inside `store.db`
//! under `K_local`, leaving `STATE_ROWS` (`nodes`, `chunks`, `seen`, `counters`) intact.
use crate::{
    DEFAULT_VERSION_HISTORY_LIMIT, DeletedNode, FileReader, MAX_VERSION_HISTORY_LIMIT,
    MIN_VERSION_HISTORY_LIMIT, Node, NodeKind, NodeLifecycle, NodeVersion, Request, Result,
    SsyncError, TrashItem, Vault, browse, index, mutations, preflight, work,
};
use rusqlite::{Connection, OptionalExtension, params};
use ssync_format::{
    self as fmt, Id, LogKey, LogRecord, Op, PutNode, ROOT_ID,
    record::{FileInfo, op::Kind},
};
use std::{
    collections::{HashMap, HashSet},
    sync::atomic::AtomicBool,
};

pub const TRASH_DIR_NAME: &str = ".ssync-trash";

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS version_history_settings(
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    max_versions INTEGER NOT NULL DEFAULT 5
);
CREATE TABLE IF NOT EXISTS version_index_state(
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    seeded INTEGER NOT NULL DEFAULT 0,
    backfilled_from_seq INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS version_frames(
    seq INTEGER PRIMARY KEY,
    rid BLOB NOT NULL,
    payload BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS node_versions(
    node BLOB NOT NULL,
    ver_seq INTEGER NOT NULL,
    src_seq INTEGER NOT NULL,
    src_op INTEGER NOT NULL,
    parent BLOB NOT NULL,
    name TEXT NOT NULL,
    kind INTEGER NOT NULL,
    size INTEGER NOT NULL,
    mtime_ms INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL,
    device_name TEXT NOT NULL,
    content_hash BLOB,
    has_thumb INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(node, ver_seq)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS node_versions_src ON node_versions(src_seq);
CREATE TABLE IF NOT EXISTS deleted_meta(
    node BLOB PRIMARY KEY,
    deleted_seq INTEGER NOT NULL,
    deleted_at_ms INTEGER NOT NULL,
    device_name TEXT NOT NULL
) WITHOUT ROWID;
";

/// Deterministic 16-byte ID for the hidden root-level Trash container.
pub fn trash_root_id() -> Id {
    let digest = blake3::hash(b"sSync v1 trash root");
    let mut id = [0u8; 16];
    id.copy_from_slice(&digest.as_bytes()[..16]);
    id
}

/// Deterministic 16-byte ID for the bucket directory under `trash_root_id()` that holds
/// items moved to Trash from `original_parent`.
pub fn trash_bucket_id(original_parent: &Id) -> Id {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"sSync v1 trash origin");
    hasher.update(original_parent);
    let digest = hasher.finalize();
    let mut id = [0u8; 16];
    id.copy_from_slice(&digest.as_bytes()[..16]);
    id
}

pub(crate) fn has_history_tables(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='node_versions')",
        [],
        |r| r.get(0),
    )?)
}

/// True if `id` is `trash_root_id()` or an internal origin bucket directly under `trash_root_id()`.
pub(crate) fn is_trash_internal_dir(db: &Connection, id: &Id) -> Result<bool> {
    let root = trash_root_id();
    if *id == root {
        return Ok(true);
    }
    let row: Option<(Id, i32)> = db
        .prepare_cached("SELECT parent, kind FROM nodes WHERE id=?")?
        .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    Ok(matches!(row, Some((parent, 1)) if parent == root))
}

/// True if `id` is `trash_root_id()` or lies anywhere inside its directory subtree.
pub(crate) fn is_in_trash_tree(db: &Connection, id: &Id) -> Result<bool> {
    if *id == ROOT_ID {
        return Ok(false);
    }
    let trash = trash_root_id();
    if *id == trash {
        return Ok(true);
    }
    let mut seen = HashSet::new();
    let mut cursor = *id;
    let mut stmt = db.prepare_cached("SELECT parent FROM nodes WHERE id=?")?;
    while cursor != ROOT_ID {
        if cursor == trash {
            return Ok(true);
        }
        if !seen.insert(cursor) {
            return Err(index::corrupt("cycle in trash ancestor check"));
        }
        let Some(parent) = stmt
            .query_row([cursor], |r| r.get::<_, Id>(0))
            .optional()?
        else {
            return Ok(false);
        };
        cursor = parent;
    }
    Ok(false)
}

/// If `parent` is a Trash origin bucket (`parent.parent == trash_root_id()` and `parent.name`
/// is 32 lowercase hex digits), returns the decoded original parent ID.
pub(crate) fn decode_bucket_origin(db: &Connection, parent: &Id) -> Result<Option<Id>> {
    let trash = trash_root_id();
    if *parent == trash || *parent == ROOT_ID {
        return Ok(None);
    }
    let row: Option<(Id, String, i32)> = db
        .prepare_cached("SELECT parent, name, kind FROM nodes WHERE id=?")?
        .query_row([parent], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    let Some((grand, name, 1)) = row else {
        return Ok(None);
    };
    if grand != trash {
        return Ok(None);
    }
    let mut origin = [0u8; 16];
    if name.len() == 32
        && !name.bytes().any(|b| b.is_ascii_uppercase())
        && hex::decode_to_slice(&name, &mut origin).is_ok()
    {
        Ok(Some(origin))
    } else {
        Ok(None)
    }
}

/// Resolve the logical (pre-trash) parent ID for any node (live, trashed, or purged).
fn logical_parent_id(db: &Connection, node_id: &Id, raw_parent: &Id) -> Result<Id> {
    if let Some(origin) = decode_bucket_origin(db, raw_parent)? {
        return Ok(origin);
    }
    if *raw_parent == trash_root_id() {
        if let Some(recorded) = db
            .prepare_cached(
                "SELECT parent FROM node_versions WHERE node=? ORDER BY ver_seq DESC LIMIT 1",
            )?
            .query_row([node_id], |r| r.get::<_, Id>(0))
            .optional()?
            && !is_in_trash_tree(db, &recorded)?
        {
            return Ok(recorded);
        }
        return Ok(ROOT_ID);
    }
    Ok(*raw_parent)
}

/// Format a human-readable vault path (e.g. `"/"` or `"/Photos/Trip"`) for `folder_id`,
/// even if intermediate ancestors were later removed.
fn format_parent_path(db: &Connection, mut folder_id: Id) -> Result<String> {
    if folder_id == ROOT_ID {
        return Ok("/".into());
    }
    let trash = trash_root_id();
    let mut parts = Vec::new();
    let mut seen = HashSet::new();
    let mut stmt = db.prepare_cached("SELECT parent, display, name FROM nodes WHERE id=?")?;
    while folder_id != ROOT_ID && folder_id != trash {
        if !seen.insert(folder_id) {
            break;
        }
        if let Some(origin) = decode_bucket_origin(db, &folder_id)? {
            folder_id = origin;
            continue;
        }
        let Some((parent, display, name)): Option<(Id, String, String)> = stmt
            .query_row([folder_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?
        else {
            break;
        };
        let label = if display.is_empty() { name } else { display };
        parts.push(label);
        folder_id = parent;
    }
    if parts.is_empty() {
        Ok("/".into())
    } else {
        parts.reverse();
        Ok(format!("/{}", parts.join("/")))
    }
}

fn read_history_limit(db: &Connection) -> Result<u32> {
    if !has_history_tables(db)? {
        return Ok(DEFAULT_VERSION_HISTORY_LIMIT);
    }
    let val: Option<u32> = db
        .query_row(
            "SELECT max_versions FROM version_history_settings WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok(val
        .unwrap_or(DEFAULT_VERSION_HISTORY_LIMIT)
        .clamp(MIN_VERSION_HISTORY_LIMIT, MAX_VERSION_HISTORY_LIMIT))
}

/// Record version history metadata and encrypted source frame during log application.
pub(crate) fn observe_record(
    tx: &Connection,
    entry: &ssync_net::LogEntry,
    record: &LogRecord,
) -> Result<()> {
    let trash = trash_root_id();
    let mut frame_saved = false;
    let mut pruned = false;

    let save_frame = |tx: &Connection, saved: &mut bool| -> Result<()> {
        if !*saved {
            tx.prepare_cached(
                "INSERT OR REPLACE INTO version_frames(seq, rid, payload) VALUES(?1, ?2, ?3)",
            )?
            .execute(params![entry.seq, entry.record_id, entry.payload])?;
            *saved = true;
        }
        Ok(())
    };

    for (op_idx, op) in record.ops.iter().enumerate() {
        match &op.kind {
            Some(Kind::Put(put)) => {
                let Ok(id) = Id::try_from(put.id.as_slice()) else {
                    continue;
                };
                if id == ROOT_ID || id == trash {
                    continue;
                }
                let Ok(raw_parent) = Id::try_from(put.parent_id.as_slice()) else {
                    continue;
                };
                if raw_parent == trash {
                    // Internal trash origin bucket directory; skip history indexing.
                    continue;
                }
                // Confirm the reducer actually accepted and applied this op.
                let applied: Option<(Id, String, i32, i64, u64)> = tx
                    .prepare_cached(
                        "SELECT parent, name, kind, mtime, seq FROM nodes WHERE id=?",
                    )?
                    .query_row([id], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                    })
                    .optional()?;
                let Some((node_parent, node_name, node_kind, node_mtime, node_seq)) = applied
                else {
                    continue;
                };
                if node_seq != entry.seq {
                    continue;
                }

                // Also seed any conflict copy created by this op at `created = entry.seq`.
                if node_kind == 2 {
                    seed_conflict_copies_at_seq(tx, entry.seq, &id, record)?;
                }

                let in_trash = is_in_trash_tree(tx, &id)?;
                let eff_parent = logical_parent_id(tx, &id, &node_parent)?;

                if node_kind == 2 {
                    let Some(file) = &put.file else {
                        continue;
                    };
                    let has_thumb = i32::from(file.thumb.is_some());
                    let latest: Option<(u64, Option<Vec<u8>>, Id, String)> = tx
                        .prepare_cached(
                            "SELECT ver_seq, content_hash, parent, name FROM node_versions
                             WHERE node=? ORDER BY ver_seq DESC LIMIT 1",
                        )?
                        .query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                        .optional()?;

                    if let Some((ver_seq, Some(prev_hash), prev_parent, prev_name)) = latest
                        && prev_hash.as_slice() == file.content_hash.as_slice()
                    {
                        // Metadata-only move / rename / trash / restore of identical content:
                        // keep the version slot and refresh its authenticated source pointer.
                        let keep_parent = if in_trash { prev_parent } else { eff_parent };
                        let keep_name = if in_trash { prev_name } else { node_name };
                        save_frame(tx, &mut frame_saved)?;
                        tx.prepare_cached(
                            "UPDATE node_versions
                             SET src_seq=?1, src_op=?2, parent=?3, name=?4, mtime_ms=?5, has_thumb=?6
                             WHERE node=?7 AND ver_seq=?8",
                        )?
                        .execute(params![
                            entry.seq,
                            op_idx as u32,
                            keep_parent,
                            keep_name,
                            node_mtime,
                            has_thumb,
                            id,
                            ver_seq,
                        ])?;
                        pruned = true;
                    } else {
                        save_frame(tx, &mut frame_saved)?;
                        tx.prepare_cached(
                            "INSERT OR REPLACE INTO node_versions(
                                node, ver_seq, src_seq, src_op, parent, name, kind, size,
                                mtime_ms, created_at_ms, device_name, content_hash, has_thumb
                             ) VALUES(?1,?2,?3,?4,?5,?6,2,?7,?8,?9,?10,?11,?12)",
                        )?
                        .execute(params![
                            id,
                            entry.seq,
                            entry.seq,
                            op_idx as u32,
                            eff_parent,
                            node_name,
                            file.size,
                            node_mtime,
                            record.created_at_ms,
                            record.device_name,
                            file.content_hash,
                            has_thumb,
                        ])?;
                        let deleted = tx
                            .prepare_cached(
                                "DELETE FROM node_versions WHERE node=?1 AND ver_seq NOT IN (
                                    SELECT ver_seq FROM node_versions WHERE node=?1
                                    ORDER BY ver_seq DESC LIMIT ?2
                                 )",
                            )?
                            .execute(params![id, MAX_VERSION_HISTORY_LIMIT])?;
                        if deleted > 0 {
                            pruned = true;
                        }
                    }
                    tx.prepare_cached("DELETE FROM deleted_meta WHERE node=?")?
                        .execute([id])?;
                } else if node_kind == 1 {
                    let prev: Option<(Id, String)> = tx
                        .prepare_cached(
                            "SELECT parent, name FROM node_versions
                             WHERE node=? ORDER BY ver_seq DESC LIMIT 1",
                        )?
                        .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
                        .optional()?;
                    let (keep_parent, keep_name) = match (in_trash, prev) {
                        (true, Some((p, n))) => (p, n),
                        _ => (eff_parent, node_name),
                    };
                    tx.prepare_cached("DELETE FROM node_versions WHERE node=?")?
                        .execute([id])?;
                    tx.prepare_cached(
                        "INSERT INTO node_versions(
                            node, ver_seq, src_seq, src_op, parent, name, kind, size,
                            mtime_ms, created_at_ms, device_name, content_hash, has_thumb
                         ) VALUES(?1,?2,?2,?3,?4,?5,1,0,?6,?7,?8,NULL,0)",
                    )?
                    .execute(params![
                        id,
                        entry.seq,
                        op_idx as u32,
                        keep_parent,
                        keep_name,
                        node_mtime,
                        record.created_at_ms,
                        record.device_name,
                    ])?;
                    tx.prepare_cached("DELETE FROM deleted_meta WHERE node=?")?
                        .execute([id])?;
                }
            }
            Some(Kind::Remove(rem)) => {
                let Ok(id) = Id::try_from(rem.id.as_slice()) else {
                    continue;
                };
                if id == ROOT_ID || is_trash_internal_dir(tx, &id)? {
                    continue;
                }
                let removed_now: bool = tx
                    .prepare_cached("SELECT EXISTS(SELECT 1 FROM nodes WHERE id=? AND removed=1 AND seq=?)")?
                    .query_row(params![id, entry.seq], |r| r.get(0))?;
                if removed_now {
                    tx.prepare_cached(
                        "INSERT OR REPLACE INTO deleted_meta(node, deleted_seq, deleted_at_ms, device_name)
                         VALUES(?1, ?2, ?3, ?4)",
                    )?
                    .execute(params![id, entry.seq, record.created_at_ms, record.device_name])?;
                }
            }
            None => {}
        }
    }

    if pruned {
        prune_orphan_frames(tx)?;
    }
    Ok(())
}

fn seed_conflict_copies_at_seq(
    tx: &Connection,
    seq: u64,
    primary_id: &Id,
    record: &LogRecord,
) -> Result<()> {
    let mut stmt = tx.prepare_cached(
        "SELECT id, parent, name, mtime, src, op, size, thumb IS NOT NULL
         FROM nodes WHERE created=?1 AND kind=2 AND id!=?2",
    )?;
    let copies = stmt
        .query_map(params![seq, primary_id], |r| {
            Ok((
                r.get::<_, Id>(0)?,
                r.get::<_, Id>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Option<u64>>(4)?,
                r.get::<_, Option<u32>>(5)?,
                r.get::<_, u64>(6)?,
                r.get::<_, bool>(7)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (cid, parent, name, mtime, src, op, size, has_thumb) in copies {
        let Some((src_seq, src_op)) = src.zip(op) else {
            continue;
        };
        let exists: bool = tx
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM node_versions WHERE node=?)")?
            .query_row([cid], |r| r.get(0))?;
        if exists {
            continue;
        }
        let eff_parent = logical_parent_id(tx, &cid, &parent)?;
        tx.prepare_cached(
            "INSERT OR IGNORE INTO node_versions(
                node, ver_seq, src_seq, src_op, parent, name, kind, size,
                mtime_ms, created_at_ms, device_name, content_hash, has_thumb
             ) VALUES(?1,?2,?3,?4,?5,?6,2,?7,?8,?9,?10,NULL,?11)",
        )?
        .execute(params![
            cid,
            seq,
            src_seq,
            src_op,
            eff_parent,
            name,
            size,
            mtime,
            record.created_at_ms,
            record.device_name,
            i32::from(has_thumb),
        ])?;
        tx.prepare_cached(
            "INSERT OR IGNORE INTO version_frames(seq, rid, payload)
             SELECT seq, rid, payload FROM seen WHERE seq=? AND payload IS NOT NULL",
        )?
        .execute([src_seq])?;
    }
    Ok(())
}

fn prune_orphan_frames(tx: &Connection) -> Result<()> {
    tx.execute(
        "DELETE FROM version_frames WHERE seq NOT IN (
            SELECT DISTINCT src_seq FROM node_versions WHERE kind=2
         )",
        [],
    )?;
    Ok(())
}

/// Seed `node_versions` from the local `nodes` + `seen` tables if not yet initialized
/// (e.g. an existing store opened after upgrade or right after a checkpoint bootstrap).
fn seed_from_local_catalog(
    tx: &Connection,
    keys: &(LogKey, Id),
    stop: &AtomicBool,
) -> Result<u64> {
    let cursor: u64 = tx.query_row("SELECT cursor FROM config", [], |r| r.get(0))?;
    let state: Option<(i32, u64)> = tx
        .query_row(
            "SELECT seeded, backfilled_from_seq FROM version_index_state WHERE singleton=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((1, backfilled_from)) = state {
        return Ok(backfilled_from);
    }

    let trash = trash_root_id();
    let sources = index::Sources::default();
    let mut stmt = tx.prepare(
        "SELECT id, parent, name, kind, mtime, seq, src, op, size, thumb IS NOT NULL
         FROM nodes ORDER BY seq ASC",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        work::check(stop)?;
        let id: Id = r.get(0)?;
        let raw_parent: Id = r.get(1)?;
        if id == ROOT_ID || id == trash || raw_parent == trash {
            continue;
        }
        let name: String = r.get(2)?;
        let kind: i32 = r.get(3)?;
        let mtime: i64 = r.get(4)?;
        let seq: u64 = r.get(5)?;
        let src: Option<u64> = r.get(6)?;
        let op: Option<u32> = r.get(7)?;
        let size: u64 = r.get(8)?;
        let has_thumb: bool = r.get(9)?;
        let eff_parent = logical_parent_id(tx, &id, &raw_parent)?;

        let already: bool = tx
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM node_versions WHERE node=?)")?
            .query_row([id], |r| r.get(0))?;
        if already {
            continue;
        }

        if kind == 2 {
            let Some((src_seq, src_op)) = src.zip(op) else {
                continue;
            };
            let mut content_hash: Option<Vec<u8>> = None;
            let mut created_at_ms = mtime;
            let mut device_name = String::new();
            if let Some((rid, payload)) = tx
                .prepare_cached(
                    "SELECT rid, payload FROM seen WHERE seq=? AND payload IS NOT NULL",
                )?
                .query_row([src_seq], |r| {
                    Ok((r.get::<_, Id>(0)?, r.get::<_, Vec<u8>>(1)?))
                })
                .optional()?
            {
                if let Ok(rec) = fmt::open_record(&keys.0, &keys.1, &rid, &payload) {
                    created_at_ms = rec.created_at_ms;
                    device_name = rec.device_name.clone();
                    if let Ok(f) = index::record_file(&rec, src_op as usize) {
                        content_hash = Some(f.content_hash.clone());
                    }
                }
                tx.prepare_cached(
                    "INSERT OR IGNORE INTO version_frames(seq, rid, payload) VALUES(?1,?2,?3)",
                )?
                .execute(params![src_seq, rid, payload])?;
            } else if let Ok(mut f) =
                sources.file(tx, &keys.0, &keys.1, src_seq, src_op as usize)
            {
                content_hash = Some(std::mem::take(&mut f.content_hash));
            }
            tx.prepare_cached(
                "INSERT OR IGNORE INTO node_versions(
                    node, ver_seq, src_seq, src_op, parent, name, kind, size,
                    mtime_ms, created_at_ms, device_name, content_hash, has_thumb
                 ) VALUES(?1,?2,?3,?4,?5,?6,2,?7,?8,?9,?10,?11,?12)",
            )?
            .execute(params![
                id,
                src_seq,
                src_seq,
                src_op,
                eff_parent,
                name,
                size,
                mtime,
                created_at_ms,
                device_name,
                content_hash,
                i32::from(has_thumb),
            ])?;
        } else if kind == 1 {
            tx.prepare_cached(
                "INSERT OR IGNORE INTO node_versions(
                    node, ver_seq, src_seq, src_op, parent, name, kind, size,
                    mtime_ms, created_at_ms, device_name, content_hash, has_thumb
                 ) VALUES(?1,?2,?2,0,?3,?4,1,0,?5,?5,'',NULL,0)",
            )?
            .execute(params![id, seq, eff_parent, name, mtime])?;
        }
    }
    drop(rows);
    drop(stmt);

    // Determine whether there are historical frames in `seen` whose payload was cleared
    // (or skipped by checkpoint bootstrap) so online backfill can reconstruct full history.
    let has_missing_frames: bool = cursor > 0
        && tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM seen WHERE payload IS NULL)",
            [],
            |r| r.get(0),
        )?;
    let backfilled_from = if cursor == 0 || !has_missing_frames {
        1
    } else {
        cursor.saturating_add(1)
    };
    tx.execute(
        "INSERT OR REPLACE INTO version_index_state(singleton, seeded, backfilled_from_seq)
         VALUES(1, 1, ?1)",
        [backfilled_from],
    )?;
    Ok(backfilled_from)
}

/// Replay a clean history pass over `1..=cursor` from the remote log when earlier frames
/// were not observed locally (e.g. after `--trust-checkpoint` bootstrap or pre-upgrade sync).
/// Best-effort on network errors: offline callers keep their locally seeded catalog versions.
fn backfill_history_from_remote(vault: &Vault, request: &Request) -> Result<()> {
    let (keys, cursor, backfilled_from) = vault.work(
        request,
        |g| Ok((g.master()?.log_key(), *g.header()?.vault_id())),
        |disk, keys, stop| {
            let tx = disk.db.transaction()?;
            let backfilled_from = seed_from_local_catalog(&tx, &keys, stop)?;
            let cursor = tx.query_row("SELECT cursor FROM config", [], |r| r.get::<_, u64>(0))?;
            tx.commit()?;
            Ok((keys, cursor, backfilled_from))
        },
        |_, v| Ok(v),
    )?;

    if cursor == 0 || backfilled_from <= 1 {
        return Ok(());
    }

    // Stream pages 1..=cursor from the server outside the DB lock, authenticating each frame
    // against `seen.rid` + AEAD, then rebuild `node_versions` in ascending `seq` order.
    let mut after = 0u64;
    let mut authenticated_pages: Vec<Vec<(ssync_net::LogEntry, LogRecord)>> = Vec::new();
    while after < cursor {
        let fetch_res = vault.remote_read(
            || vault.resume(request).map(drop),
            || {
                request
                    .remote
                    .read_log(after, ssync_net::MAX_LOG_LIMIT, index::LOG_PAGE_BYTES)
            },
        )?;
        let page = match fetch_res {
            Ok(p) => p,
            Err(
                ssync_net::RemoteError::Network(_)
                | ssync_net::RemoteError::RateLimited { .. },
            ) => {
                // Offline or rate-limited: keep local seed and try again when online.
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        };
        if page.entries.is_empty() {
            break;
        }
        let expected_rids: HashMap<u64, Id> = vault.query_for(request, |db, _| {
            let first = page.entries.first().map_or(0, |e| e.seq);
            let last = page.entries.last().map_or(0, |e| e.seq);
            let mut stmt =
                db.prepare_cached("SELECT seq, rid FROM seen WHERE seq BETWEEN ?1 AND ?2")?;
            let map = stmt
                .query_map(params![first, last], |r| {
                    Ok((r.get::<_, u64>(0)?, r.get::<_, Id>(1)?))
                })?
                .collect::<rusqlite::Result<HashMap<_, _>>>()?;
            Ok(map)
        })?;

        let mut decoded = Vec::with_capacity(page.entries.len());
        for entry in page.entries {
            if entry.seq > cursor {
                break;
            }
            after = entry.seq;
            let Some(&expected_rid) = expected_rids.get(&entry.seq) else {
                continue;
            };
            if expected_rid != entry.record_id {
                return Err(SsyncError::Corrupt(
                    "historical log record id mismatch".into(),
                ));
            }
            if let Ok(rec) = fmt::open_record(&keys.0, &keys.1, &entry.record_id, &entry.payload) {
                decoded.push((entry, rec));
            }
        }
        if !decoded.is_empty() {
            authenticated_pages.push(decoded);
        }
    }

    vault.work(
        request,
        |_| Ok(()),
        move |disk, (), stop| {
            let now_cursor: u64 =
                disk.db
                    .query_row("SELECT cursor FROM config", [], |r| r.get(0))?;
            if now_cursor != cursor {
                return Ok(());
            }
            let tx = disk.db.transaction()?;
            replay_history_entries(&tx, &authenticated_pages, stop)?;
            tx.execute(
                "INSERT OR REPLACE INTO version_index_state(singleton, seeded, backfilled_from_seq)
                 VALUES(1, 1, 1)",
                [],
            )?;
            tx.commit()?;
            Ok(())
        },
        |_, ()| Ok(()),
    )
}

/// Reconstruct `node_versions`, `version_frames` and `deleted_meta` deterministically from
/// authenticated `(LogEntry, LogRecord)` pages `1..=cursor` using a lightweight in-memory
/// reducer mirror so intermediate versions overwritten long ago are captured accurately.
fn replay_history_entries(
    tx: &Connection,
    pages: &[Vec<(ssync_net::LogEntry, LogRecord)>],
    stop: &AtomicBool,
) -> Result<()> {
    tx.execute("DELETE FROM node_versions", [])?;
    tx.execute("DELETE FROM version_frames", [])?;
    tx.execute("DELETE FROM deleted_meta", [])?;

    let trash = trash_root_id();
    let mut mem = fmt::MemoryStore::new();
    let mut bucket_origins: HashMap<Id, Id> = HashMap::new();

    for page in pages {
        for (entry, record) in page {
            work::check(stop)?;
            let mut frame_saved = false;
            for (op_idx, op) in record.ops.iter().enumerate() {
                let outcome = match fmt::apply_op(&mut mem, entry.seq, op) {
                    Ok(o) => o,
                    Err(_) => continue,
                };
                match (op.kind.as_ref(), outcome) {
                    (
                        Some(Kind::Put(put)),
                        fmt::index::OpOutcome::Created { id, .. }
                        | fmt::index::OpOutcome::Replaced { id, .. }
                        | fmt::index::OpOutcome::Conflict { id, .. },
                    ) => {
                        if id == ROOT_ID || id == trash {
                            continue;
                        }
                        let Some(cur) = fmt::NodeStore::get(&mem, &id).ok().flatten() else {
                            continue;
                        };
                        if cur.parent_id == trash && cur.kind == fmt::NodeKind::Dir {
                            let mut origin = [0u8; 16];
                            if cur.name.len() == 32
                                && !cur.name.bytes().any(|b| b.is_ascii_uppercase())
                                && hex::decode_to_slice(&cur.name, &mut origin).is_ok()
                            {
                                bucket_origins.insert(id, origin);
                            }
                            continue;
                        }
                        let in_trash = is_mem_in_trash(&mem, &id, &trash);
                        let eff_parent = bucket_origins
                            .get(&cur.parent_id)
                            .copied()
                            .unwrap_or(if cur.parent_id == trash {
                                ROOT_ID
                            } else {
                                cur.parent_id
                            });

                        if cur.kind == fmt::NodeKind::File {
                            let Some(file) = &put.file else {
                                continue;
                            };
                            if !frame_saved {
                                tx.prepare_cached(
                                    "INSERT OR REPLACE INTO version_frames(seq, rid, payload) VALUES(?1,?2,?3)",
                                )?
                                .execute(params![entry.seq, entry.record_id, entry.payload])?;
                                frame_saved = true;
                            }
                            let has_thumb = i32::from(file.thumb.is_some());
                            let latest: Option<(u64, Option<Vec<u8>>, Id, String)> = tx
                                .prepare_cached(
                                    "SELECT ver_seq, content_hash, parent, name FROM node_versions
                                     WHERE node=? ORDER BY ver_seq DESC LIMIT 1",
                                )?
                                .query_row([id], |r| {
                                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                                })
                                .optional()?;
                            if let Some((ver_seq, Some(prev_hash), prev_parent, prev_name)) = latest
                                && prev_hash.as_slice() == file.content_hash.as_slice()
                            {
                                let keep_parent = if in_trash { prev_parent } else { eff_parent };
                                let keep_name = if in_trash { prev_name } else { cur.name };
                                tx.prepare_cached(
                                    "UPDATE node_versions
                                     SET src_seq=?1, src_op=?2, parent=?3, name=?4, mtime_ms=?5, has_thumb=?6
                                     WHERE node=?7 AND ver_seq=?8",
                                )?
                                .execute(params![
                                    entry.seq,
                                    op_idx as u32,
                                    keep_parent,
                                    keep_name,
                                    cur.mtime_ms,
                                    has_thumb,
                                    id,
                                    ver_seq,
                                ])?;
                            } else {
                                tx.prepare_cached(
                                    "INSERT OR REPLACE INTO node_versions(
                                        node, ver_seq, src_seq, src_op, parent, name, kind, size,
                                        mtime_ms, created_at_ms, device_name, content_hash, has_thumb
                                     ) VALUES(?1,?2,?3,?4,?5,?6,2,?7,?8,?9,?10,?11,?12)",
                                )?
                                .execute(params![
                                    id,
                                    entry.seq,
                                    entry.seq,
                                    op_idx as u32,
                                    eff_parent,
                                    cur.name,
                                    file.size,
                                    cur.mtime_ms,
                                    record.created_at_ms,
                                    record.device_name,
                                    file.content_hash,
                                    has_thumb,
                                ])?;
                                tx.prepare_cached(
                                    "DELETE FROM node_versions WHERE node=?1 AND ver_seq NOT IN (
                                        SELECT ver_seq FROM node_versions WHERE node=?1
                                        ORDER BY ver_seq DESC LIMIT ?2
                                     )",
                                )?
                                .execute(params![id, MAX_VERSION_HISTORY_LIMIT])?;
                            }
                            tx.prepare_cached("DELETE FROM deleted_meta WHERE node=?")?
                                .execute([id])?;
                        } else if cur.kind == fmt::NodeKind::Dir {
                            let prev: Option<(Id, String)> = tx
                                .prepare_cached(
                                    "SELECT parent, name FROM node_versions
                                     WHERE node=? ORDER BY ver_seq DESC LIMIT 1",
                                )?
                                .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
                                .optional()?;
                            let (keep_parent, keep_name) = match (in_trash, prev) {
                                (true, Some((p, n))) => (p, n),
                                _ => (eff_parent, cur.name),
                            };
                            tx.prepare_cached("DELETE FROM node_versions WHERE node=?")?
                                .execute([id])?;
                            tx.prepare_cached(
                                "INSERT INTO node_versions(
                                    node, ver_seq, src_seq, src_op, parent, name, kind, size,
                                    mtime_ms, created_at_ms, device_name, content_hash, has_thumb
                                 ) VALUES(?1,?2,?2,?3,?4,?5,1,0,?6,?7,?8,NULL,0)",
                            )?
                            .execute(params![
                                id,
                                entry.seq,
                                op_idx as u32,
                                keep_parent,
                                keep_name,
                                cur.mtime_ms,
                                record.created_at_ms,
                                record.device_name,
                            ])?;
                            tx.prepare_cached("DELETE FROM deleted_meta WHERE node=?")?
                                .execute([id])?;
                        }
                    }
                    (Some(Kind::Remove(_)), fmt::index::OpOutcome::Removed { id })
                        if id != ROOT_ID && id != trash && !bucket_origins.contains_key(&id) =>
                    {
                        tx.prepare_cached(
                            "INSERT OR REPLACE INTO deleted_meta(node, deleted_seq, deleted_at_ms, device_name)
                             VALUES(?1, ?2, ?3, ?4)",
                        )?
                        .execute(params![
                            id,
                            entry.seq,
                            record.created_at_ms,
                            record.device_name,
                        ])?;
                    }
                    _ => {}
                }
            }
        }
    }
    prune_orphan_frames(tx)?;
    Ok(())
}

fn is_mem_in_trash(mem: &fmt::MemoryStore, id: &Id, trash: &Id) -> bool {
    let mut seen = HashSet::new();
    let mut cur = *id;
    while cur != ROOT_ID {
        if cur == *trash {
            return true;
        }
        if !seen.insert(cur) {
            break;
        }
        let Some(node) = fmt::NodeStore::get(mem, &cur).ok().flatten() else {
            break;
        };
        cur = node.parent_id;
    }
    false
}

/// Load an authenticated `FileInfo` for `(src_seq, src_op)` from `seen`, `version_frames`,
/// or on-demand from `remote.read_log` (verified against `seen.rid`).
fn load_version_file_info(
    vault: &Vault,
    request: &Request,
    src_seq: u64,
    src_op: usize,
) -> Result<FileInfo> {
    let keys = {
        let g = vault.resume(request)?;
        g.queries
            .track((g.master()?.log_key(), *g.header()?.vault_id()))
    };
    let local: Option<(Id, Vec<u8>)> = vault.query_for(request, |db, _| {
        if let Some(row) = db
            .prepare_cached("SELECT rid, payload FROM seen WHERE seq=? AND payload IS NOT NULL")?
            .query_row([src_seq], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?
        {
            return Ok(Some(row));
        }
        Ok(db
            .prepare_cached("SELECT rid, payload FROM version_frames WHERE seq=?")?
            .query_row([src_seq], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?)
    })?;

    if let Some((rid, payload)) = local {
        let rec = fmt::open_record(&keys.0, &keys.1, &rid, &payload)?;
        return index::record_file(&rec, src_op).cloned();
    }

    let expected_rid: Option<Id> = vault.query_for(request, |db, _| {
        Ok(db
            .prepare_cached("SELECT rid FROM seen WHERE seq=?")?
            .query_row([src_seq], |r| r.get(0))
            .optional()?)
    })?;

    let page = vault.remote_read(
        || vault.resume(request).map(drop),
        || {
            request.remote.read_log(
                src_seq.saturating_sub(1),
                1,
                fmt::record::MAX_RECORD_BYTES as u64,
            )
        },
    )??;
    let entry = page
        .entries
        .into_iter()
        .find(|e| e.seq == src_seq)
        .ok_or(SsyncError::NotFound)?;
    if let Some(expected) = expected_rid
        && expected != entry.record_id
    {
        return Err(SsyncError::Corrupt(
            "historical log record id mismatch".into(),
        ));
    }
    let rec = fmt::open_record(&keys.0, &keys.1, &entry.record_id, &entry.payload)?;
    let file = index::record_file(&rec, src_op)?.clone();

    let rid = entry.record_id;
    let payload = entry.payload;
    let _ = vault.queue_write(request, move |db| {
        db.execute(
            "INSERT OR REPLACE INTO version_frames(seq, rid, payload) VALUES(?1,?2,?3)",
            params![src_seq, rid, payload],
        )?;
        Ok(())
    });
    Ok(file)
}

fn load_file_info_in_tx(
    db: &Connection,
    keys: &(LogKey, Id),
    frames: &index::Sources,
    src_seq: u64,
    src_op: usize,
) -> Result<FileInfo> {
    if let Ok(f) = frames.file(db, &keys.0, &keys.1, src_seq, src_op) {
        return Ok(f);
    }
    let (rid, payload): (Id, Vec<u8>) = db
        .prepare_cached("SELECT rid, payload FROM version_frames WHERE seq=?")?
        .query_row([src_seq], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?
        .ok_or_else(|| index::corrupt("missing cached version frame"))?;
    let rec = fmt::open_record(&keys.0, &keys.1, &rid, &payload)?;
    index::record_file(&rec, src_op).cloned()
}

/// Choose a sibling name under `dest_parent` that does not collide with another visible sibling.
fn unique_live_name(
    db: &Connection,
    dest_parent: &Id,
    node_id: &Id,
    desired_name: &str,
    reserved: &HashSet<String>,
) -> Result<String> {
    let base_name = preflight::normalize(desired_name)?;
    let is_taken = |candidate: &str| -> Result<bool> {
        if reserved.contains(candidate) {
            return Ok(true);
        }
        Ok(db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM nodes
                 WHERE parent=?1 AND removed=0 AND visible=1 AND name=?2 AND id!=?3)",
            )?
            .query_row(params![dest_parent, candidate, node_id], |r| r.get(0))?)
    };
    if !is_taken(&base_name)? {
        return Ok(base_name);
    }
    let (stem, ext) = match base_name.rfind('.') {
        Some(pos) if pos > 0 => (&base_name[..pos], &base_name[pos..]),
        _ => (base_name.as_str(), ""),
    };
    for n in 1u32..=10_000 {
        let tag = if n == 1 {
            " (restored)".to_string()
        } else {
            format!(" (restored {n})")
        };
        let candidate = fit_filename(stem, &tag, ext)?;
        if !is_taken(&candidate)? {
            return Ok(candidate);
        }
    }
    Err(SsyncError::Conflict(
        "could not allocate unique restored name".into(),
    ))
}

fn fit_filename(stem: &str, tag: &str, ext: &str) -> Result<String> {
    let max_bytes = 255usize;
    let suffix = format!("{tag}{ext}");
    if suffix.len() >= max_bytes {
        let mut s = String::new();
        for ch in suffix.chars() {
            if s.len() + ch.len_utf8() > max_bytes {
                break;
            }
            s.push(ch);
        }
        return preflight::normalize(&s);
    }
    let budget = max_bytes - suffix.len();
    let mut prefix = String::new();
    for ch in stem.chars() {
        if prefix.len() + ch.len_utf8() > budget {
            break;
        }
        prefix.push(ch);
    }
    preflight::normalize(&format!("{prefix}{suffix}"))
}

/// Resolve destination live directory for restoring a trashed or purged node:
/// returns `desired_parent` if it is `ROOT_ID` or an active live non-trashed `Dir`,
/// otherwise `ROOT_ID`.
fn resolve_live_restore_parent(db: &Connection, desired_parent: &Id) -> Result<Id> {
    if *desired_parent == ROOT_ID {
        return Ok(ROOT_ID);
    }
    if is_in_trash_tree(db, desired_parent)? {
        return Ok(ROOT_ID);
    }
    let live_dir: bool = db
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM nodes WHERE id=? AND kind=1 AND visible=1)")?
        .query_row([desired_parent], |r| r.get(0))?;
    Ok(if live_dir { *desired_parent } else { ROOT_ID })
}

fn node_lifecycle(db: &Connection, id: &Id, removed: bool, visible: bool) -> Result<NodeLifecycle> {
    if removed || !visible {
        if is_in_trash_tree(db, id)? && !removed {
            Ok(NodeLifecycle::Trashed)
        } else {
            Ok(NodeLifecycle::Purged)
        }
    } else if is_in_trash_tree(db, id)? {
        Ok(NodeLifecycle::Trashed)
    } else {
        Ok(NodeLifecycle::Live)
    }
}

fn check_file_writer_limits(p: &mutations::Plan<'_>, file: &FileInfo) -> Result<()> {
    if file.is_v2() {
        if p.framed.is_none() {
            p.needs_capability.set(true);
        }
        fmt::blob::writer_chunk_count_v2(file.size, file.chunk_size, p.framed.unwrap_or(true))
    } else {
        fmt::blob::writer_chunk_count(file.size, file.chunk_size)
    }
    .map_err(mutations::writer_error)?;
    Ok(())
}

impl Vault {
    /// Maximum number of versions returned per node (`1..=50`, default `5`).
    pub fn version_history_limit(&self) -> Result<u32> {
        let request = self.unlocked()?.request()?;
        self.query_for(&request, |db, _| read_history_limit(db))
    }

    /// Update the vault's version history display limit (`1..=50`, default `5`), encrypted in `store.db`.
    pub fn set_version_history_limit(&self, limit: u32) -> Result<()> {
        let request = self.unlocked()?.request()?;
        if !(MIN_VERSION_HISTORY_LIMIT..=MAX_VERSION_HISTORY_LIMIT).contains(&limit) {
            return Err(SsyncError::InvalidArgument(format!(
                "version history limit must be between {MIN_VERSION_HISTORY_LIMIT} and {MAX_VERSION_HISTORY_LIMIT}"
            )));
        }
        self.queue_write(&request, move |db| {
            db.execute(
                "INSERT OR REPLACE INTO version_history_settings(singleton, max_versions) VALUES(1, ?1)",
                [limit],
            )?;
            Ok(())
        })
    }

    /// Move selected live nodes into the shared vault Trash (soft-delete).
    pub fn trash_nodes(&self, ids: Vec<String>) -> Result<u64> {
        let request = self.unlocked()?.request()?;
        let raw_ids = mutations::selection(ids)?;
        self.sync_request(&request)?;

        // Filter out descendants whose ancestor is also in `raw_ids`, and validate all targets exist live.
        let ids: Vec<Id> = self.query_for(&request, |db, stop| {
            let selected: HashSet<Id> = raw_ids.iter().copied().collect();
            let mut filtered = Vec::new();
            for &id in &raw_ids {
                browse::kind(db, &id)?;
                let ancestors = browse::ancestor_ids(db, stop, id)?;
                if !ancestors.iter().any(|a| selected.contains(a)) {
                    filtered.push(id);
                }
            }
            Ok(filtered)
        })?;

        if ids.is_empty() {
            return Ok(0);
        }

        // Clear local pins on any node moving into Trash before appending.
        let ids_for_unpin = ids.clone();
        self.work(
            &request,
            |_| Ok(()),
            move |disk, (), stop| {
                let tx = disk.db.transaction()?;
                for id in &ids_for_unpin {
                    tx.execute(
                        "WITH RECURSIVE tree(id) AS (
                            VALUES(?1) UNION ALL
                            SELECT n.id FROM nodes n JOIN tree t ON n.parent=t.id
                         ) DELETE FROM pins WHERE id IN (SELECT id FROM tree)",
                        [id],
                    )?;
                }
                crate::rank::flush(&tx, stop)?;
                tx.commit()?;
                Ok(())
            },
            |_, ()| Ok(()),
        )?;

        let trash_id = trash_root_id();
        let mut start = 0usize;
        while start < ids.len() {
            start += self.mutation(
                &request,
                || Ok(()),
                |p| {
                    let mut ops = Vec::new();
                    let mut used = 0usize;
                    let mut v2 = false;
                    let mut consumed = 0usize;
                    let mut ensured_trash = false;
                    let mut ensured_buckets: HashSet<Id> = HashSet::new();

                    // Ensure `.ssync-trash` root container exists and is visible.
                    let trash_row: Option<(u64, bool)> = p
                        .db
                        .query_row(
                            "SELECT seq, visible FROM nodes WHERE id=?",
                            [trash_id],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .optional()?;
                    if !matches!(trash_row, Some((_, true))) {
                        let base_seq = trash_row.map_or(0, |(seq, _)| seq);
                        let op = Op::put(PutNode {
                            id: trash_id.to_vec(),
                            parent_id: ROOT_ID.to_vec(),
                            name: TRASH_DIR_NAME.into(),
                            kind: fmt::NodeKind::Dir as i32,
                            mtime_ms: now_ms(),
                            base_seq,
                            file: None,
                        });
                        used += prost::encoding::message::encoded_len(5, &op);
                        ops.push(op);
                        ensured_trash = true;
                    }

                    for &id in &ids[start..] {
                        work::check(p.stop)?;
                        let (base, _, _) = preflight::base(p.db, id)?;
                        let src = if base.kind == NodeKind::File {
                            p.source(id)?
                        } else {
                            base
                        };
                        if let Some(file) = &src.file {
                            check_file_writer_limits(p, file)?;
                        }
                        let bucket_id = trash_bucket_id(&src.parent_id);
                        let mut extra_ops = Vec::new();
                        if !ensured_buckets.contains(&bucket_id) {
                            let bucket_row: Option<(u64, bool, Id)> = p
                                .db
                                .query_row(
                                    "SELECT seq, visible, parent FROM nodes WHERE id=?",
                                    [bucket_id],
                                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                                )
                                .optional()?;
                            if !matches!(bucket_row, Some((_, true, par)) if par == trash_id)
                                || ensured_trash
                            {
                                let b_seq = bucket_row.map_or(0, |(seq, _, _)| seq);
                                extra_ops.push(Op::put(PutNode {
                                    id: bucket_id.to_vec(),
                                    parent_id: trash_id.to_vec(),
                                    name: hex::encode(src.parent_id),
                                    kind: fmt::NodeKind::Dir as i32,
                                    mtime_ms: now_ms(),
                                    base_seq: b_seq,
                                    file: None,
                                }));
                            }
                        }

                        let is_v2 = src.file.as_ref().is_some_and(FileInfo::is_v2);
                        let item_op = Op::put(PutNode {
                            parent_id: bucket_id.to_vec(),
                            ..src.into()
                        });
                        let batch_len: usize = extra_ops
                            .iter()
                            .chain(std::iter::once(&item_op))
                            .map(|o| prost::encoding::message::encoded_len(5, o))
                            .sum();
                        let room = if v2 || is_v2 {
                            p.op_budget_v2()
                        } else {
                            p.op_budget()
                        };
                        if ops.len() + extra_ops.len() + 1 > fmt::record::MAX_OPS_PER_RECORD
                            || used + batch_len > room
                        {
                            if consumed == 0 {
                                return Err(SsyncError::InvalidArgument(
                                    "file manifest does not fit in a writer record".into(),
                                ));
                            }
                            break;
                        }
                        ensured_buckets.insert(bucket_id);
                        ops.extend(extra_ops);
                        ops.push(item_op);
                        used += batch_len;
                        v2 |= is_v2;
                        consumed += 1;
                    }
                    Ok((ops, consumed))
                },
            )?;
        }
        Ok(ids.len() as u64)
    }

    /// Number of top-level items currently in Trash.
    pub fn trash_count(&self) -> Result<u64> {
        let trash = trash_root_id();
        self.query(|db, _| {
            Ok(db.query_row(
                "SELECT count(*) FROM nodes n
                 JOIN nodes b ON n.parent = b.id
                 WHERE b.parent = ?1 AND b.visible = 1 AND b.kind = 1 AND n.visible = 1",
                [trash],
                |r| r.get(0),
            )?)
        })
    }

    /// List items currently in Trash, most recently trashed first.
    pub fn list_trash(&self, offset: u32, limit: u32) -> Result<Vec<TrashItem>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let trash = trash_root_id();
        self.query(|db, stop| {
            let sql = format!(
                "SELECT {}, n.seq, b.name FROM nodes n
                 JOIN nodes b ON n.parent = b.id
                 WHERE b.parent = ?1 AND b.visible = 1 AND b.kind = 1 AND n.visible = 1
                 ORDER BY n.seq DESC, n.display ASC, n.id ASC
                 LIMIT ?2 OFFSET ?3",
                browse::FIELDS
            );
            let mut stmt = db.prepare_cached(&sql)?;
            let mut rows = stmt.query(params![trash, limit, offset])?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                work::check(stop)?;
                let node = browse::decode_node(r)?;
                let trashed_seq: u64 = r.get(16)?;
                let bucket_name: String = r.get(17)?;
                let mut orig_parent = ROOT_ID;
                if bucket_name.len() == 32
                    && !bucket_name.bytes().any(|b| b.is_ascii_uppercase())
                {
                    let _ = hex::decode_to_slice(&bucket_name, &mut orig_parent);
                }
                let orig_path = format_parent_path(db, orig_parent)?;
                out.push(TrashItem {
                    trashed_at_ms: node.mtime_ms,
                    node,
                    original_parent_id: hex::encode(orig_parent),
                    original_parent_path: orig_path,
                    trashed_seq,
                });
            }
            Ok(out)
        })
    }

    /// Restore selected items from Trash back to their original folder (or root if gone).
    pub fn restore_trash_nodes(&self, ids: Vec<String>) -> Result<Vec<Node>> {
        let request = self.unlocked()?.request()?;
        let ids = mutations::selection(ids)?;
        let trash = trash_root_id();
        let mut start = 0usize;
        while start < ids.len() {
            start += self.mutation(
                &request,
                || Ok(()),
                |p| {
                    let mut ops = Vec::new();
                    let mut used = 0usize;
                    let mut v2 = false;
                    let mut consumed = 0usize;
                    let mut reserved_names: HashMap<Id, HashSet<String>> = HashMap::new();

                    for &id in &ids[start..] {
                        work::check(p.stop)?;
                        let row = p
                            .db
                            .query_row(
                                "SELECT parent, name, kind, mtime, seq, src, op, visible
                                 FROM nodes WHERE id=?",
                                [id],
                                |r| {
                                    Ok((
                                        r.get::<_, Id>(0)?,
                                        r.get::<_, String>(1)?,
                                        r.get::<_, i32>(2)?,
                                        r.get::<_, i64>(3)?,
                                        r.get::<_, u64>(4)?,
                                        r.get::<_, Option<u64>>(5)?,
                                        r.get::<_, Option<usize>>(6)?,
                                        r.get::<_, bool>(7)?,
                                    ))
                                },
                            )
                            .optional()?;
                        let Some((bucket_id, name, kind_raw, mtime_ms, seq, src, op, true)) = row
                        else {
                            return Err(SsyncError::NotFound);
                        };
                        if id == trash || bucket_id == trash || !is_in_trash_tree(p.db, &id)? {
                            return Err(SsyncError::InvalidArgument(
                                "node is not a restorable trash item".into(),
                            ));
                        }
                        let orig_parent = logical_parent_id(p.db, &id, &bucket_id)?;
                        let dest_parent = resolve_live_restore_parent(p.db, &orig_parent)?;
                        let taken = reserved_names.entry(dest_parent).or_default();
                        let dest_name = unique_live_name(p.db, &dest_parent, &id, &name, taken)?;

                        let file = if kind_raw == 2 {
                            let (s_seq, s_op) = src
                                .zip(op)
                                .ok_or_else(|| index::corrupt("missing trashed file source"))?;
                            let f = load_file_info_in_tx(p.db, p.keys, &p.frames, s_seq, s_op)?;
                            check_file_writer_limits(p, &f)?;
                            Some(f)
                        } else {
                            None
                        };
                        let is_v2 = file.as_ref().is_some_and(FileInfo::is_v2);
                        let put_op = Op::put(PutNode {
                            id: id.to_vec(),
                            parent_id: dest_parent.to_vec(),
                            name: dest_name.clone(),
                            kind: if kind_raw == 1 {
                                fmt::NodeKind::Dir
                            } else {
                                fmt::NodeKind::File
                            } as i32,
                            mtime_ms,
                            base_seq: seq,
                            file,
                        });
                        let len = prost::encoding::message::encoded_len(5, &put_op);
                        let room = if v2 || is_v2 {
                            p.op_budget_v2()
                        } else {
                            p.op_budget()
                        };
                        if ops.len() >= fmt::record::MAX_OPS_PER_RECORD || used + len > room {
                            if consumed == 0 {
                                return Err(SsyncError::InvalidArgument(
                                    "file manifest does not fit in a writer record".into(),
                                ));
                            }
                            break;
                        }
                        taken.insert(dest_name);
                        ops.push(put_op);
                        used += len;
                        v2 |= is_v2;
                        consumed += 1;
                    }
                    Ok((ops, consumed))
                },
            )?;
        }
        ids.into_iter()
            .map(|id| self.result_node(&request, id))
            .collect()
    }

    /// Permanently delete selected items from Trash (`RemoveNode`, children before parents).
    pub fn purge_trash_nodes(&self, ids: Vec<String>) -> Result<u64> {
        let request = self.unlocked()?.request()?;
        let top_ids = mutations::selection(ids)?;
        let trash = trash_root_id();
        self.sync_request(&request)?;

        let ordered: Vec<Id> = self.query_for(&request, |db, stop| {
            let mut targets = Vec::new();
            let mut seen = HashSet::new();
            for &id in &top_ids {
                work::check(stop)?;
                if id == trash || is_trash_internal_dir(db, &id)? || !is_in_trash_tree(db, &id)? {
                    return Err(SsyncError::NotFound);
                }
                let vis: Option<bool> = db
                    .query_row("SELECT visible FROM nodes WHERE id=?", [id], |r| r.get(0))
                    .optional()?;
                if vis != Some(true) {
                    return Err(SsyncError::NotFound);
                }
                collect_visible_subtree_postorder(db, stop, id, &mut seen, &mut targets)?;
            }
            Ok(targets)
        })?;

        self.remove_ordered_ids(&request, &ordered)?;
        Ok(top_ids.len() as u64)
    }

    /// Empty the entire Trash (`RemoveNode` for every item and bucket under `trash_root_id()`).
    /// Returns the number of top-level user items permanently removed.
    pub fn empty_trash(&self) -> Result<u64> {
        let request = self.unlocked()?.request()?;
        let trash = trash_root_id();
        self.sync_request(&request)?;

        let (item_count, ordered): (u64, Vec<Id>) = self.query_for(&request, |db, stop| {
            let vis: Option<bool> = db
                .query_row("SELECT visible FROM nodes WHERE id=?", [trash], |r| r.get(0))
                .optional()?;
            if vis != Some(true) {
                return Ok((0, Vec::new()));
            }
            let item_count: u64 = db.query_row(
                "SELECT count(*) FROM nodes n
                 JOIN nodes b ON n.parent = b.id
                 WHERE b.parent = ?1 AND b.visible = 1 AND b.kind = 1 AND n.visible = 1",
                [trash],
                |r| r.get(0),
            )?;
            if item_count == 0 {
                return Ok((0, Vec::new()));
            }
            let mut seen = HashSet::new();
            let mut targets = Vec::new();
            let mut stmt =
                db.prepare_cached("SELECT id FROM nodes WHERE parent=? AND visible=1")?;
            let buckets: Vec<Id> = stmt
                .query_map([trash], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for b in buckets {
                collect_visible_subtree_postorder(db, stop, b, &mut seen, &mut targets)?;
            }
            Ok((item_count, targets))
        })?;

        if !ordered.is_empty() {
            self.remove_ordered_ids(&request, &ordered)?;
        }
        Ok(item_count)
    }

    fn remove_ordered_ids(&self, request: &Request, ordered: &[Id]) -> Result<()> {
        for batch in ordered.chunks(fmt::record::MAX_OPS_PER_RECORD) {
            self.mutation(
                request,
                || Ok(()),
                |p| {
                    let mut ops = Vec::with_capacity(batch.len());
                    for &id in batch {
                        let row: Option<(u64, bool)> = p
                            .db
                            .query_row(
                                "SELECT seq, removed FROM nodes WHERE id=?",
                                [id],
                                |r| Ok((r.get(0)?, r.get(1)?)),
                            )
                            .optional()?;
                        if let Some((seq, false)) = row {
                            ops.push(Op::remove(id, seq));
                        }
                    }
                    Ok((ops, ()))
                },
            )?;
        }
        Ok(())
    }

    /// List up to `version_history_limit()` (default `5`) versions of `id` (newest first).
    /// Works for Live, Trashed, and Purged (`removed = 1` / Emptied from Trash) nodes.
    pub fn list_node_versions(&self, id: String) -> Result<Vec<NodeVersion>> {
        let request = self.unlocked()?.request()?;
        let node_id = browse::parse(&id)?;
        if node_id == ROOT_ID || node_id == trash_root_id() {
            return Err(SsyncError::InvalidArgument(
                "cannot list versions of root or trash container".into(),
            ));
        }
        backfill_history_from_remote(self, &request)?;

        self.query_for(&request, |db, _| {
            if is_trash_internal_dir(db, &node_id)? {
                return Err(SsyncError::NotFound);
            }
            let cur_row = db
                .prepare_cached(
                    "SELECT parent, name, kind, mtime, seq, removed, visible, src, op, size, thumb IS NOT NULL
                     FROM nodes WHERE id=?",
                )?
                .query_row([node_id], |r| {
                    Ok((
                        r.get::<_, Id>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i32>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, u64>(4)?,
                        r.get::<_, bool>(5)?,
                        r.get::<_, bool>(6)?,
                        r.get::<_, Option<u64>>(7)?,
                        r.get::<_, Option<u32>>(8)?,
                        r.get::<_, u64>(9)?,
                        r.get::<_, bool>(10)?,
                    ))
                })
                .optional()?;
            let Some((
                cur_parent,
                cur_name,
                cur_kind_raw,
                cur_mtime,
                cur_seq,
                cur_removed,
                cur_visible,
                cur_src,
                cur_op,
                cur_size,
                cur_has_thumb,
            )) = cur_row
            else {
                return Err(SsyncError::NotFound);
            };

            let limit = read_history_limit(db)?;
            let lifecycle = node_lifecycle(db, &node_id, cur_removed, cur_visible)?;
            let cur_kind = if cur_kind_raw == 1 {
                NodeKind::Dir
            } else {
                NodeKind::File
            };

            let mut stmt = db.prepare_cached(
                "SELECT ver_seq, src_seq, src_op, parent, name, kind, size, mtime_ms,
                        created_at_ms, device_name, content_hash, has_thumb
                 FROM node_versions
                 WHERE node=?1
                 ORDER BY ver_seq DESC
                 LIMIT ?2",
            )?;
            let mut rows = stmt.query(params![node_id, limit])?;
            let mut out = Vec::new();
            let mut first = true;
            while let Some(r) = rows.next()? {
                let ver_seq: u64 = r.get(0)?;
                let src_seq: u64 = r.get(1)?;
                let src_op: u32 = r.get(2)?;
                let ver_parent: Id = r.get(3)?;
                let ver_name: String = r.get(4)?;
                let kind_num: i32 = r.get(5)?;
                let size: u64 = r.get(6)?;
                let mtime_ms: i64 = r.get(7)?;
                let created_at_ms: i64 = r.get(8)?;
                let device_name: String = r.get(9)?;
                let hash_bytes: Option<Vec<u8>> = r.get(10)?;
                let has_thumb: bool = r.get::<_, i32>(11)? != 0;

                let is_current_head = lifecycle == NodeLifecycle::Live
                    && (first
                        && (cur_kind == NodeKind::Dir
                            || cur_src.zip(cur_op) == Some((src_seq, src_op))));
                first = false;
                let parent_path = format_parent_path(db, ver_parent)?;
                out.push(NodeVersion {
                    node_id: id.clone(),
                    version_seq: ver_seq,
                    source_seq: src_seq,
                    source_op: src_op,
                    name: ver_name,
                    parent_id: hex::encode(ver_parent),
                    parent_path,
                    kind: if kind_num == 1 {
                        NodeKind::Dir
                    } else {
                        NodeKind::File
                    },
                    size,
                    mtime_ms,
                    created_at_ms,
                    device_name,
                    content_hash_hex: hash_bytes.map_or_else(String::new, hex::encode),
                    has_thumb,
                    is_current_head,
                    lifecycle,
                });
            }

            if out.is_empty() {
                let eff_parent = logical_parent_id(db, &node_id, &cur_parent)?;
                let parent_path = format_parent_path(db, eff_parent)?;
                let (src_seq, src_op) = cur_src.zip(cur_op).unwrap_or((cur_seq, 0));
                out.push(NodeVersion {
                    node_id: id,
                    version_seq: src_seq,
                    source_seq: src_seq,
                    source_op: src_op,
                    name: cur_name,
                    parent_id: hex::encode(eff_parent),
                    parent_path,
                    kind: cur_kind,
                    size: cur_size,
                    mtime_ms: cur_mtime,
                    created_at_ms: cur_mtime,
                    device_name: String::new(),
                    content_hash_hex: String::new(),
                    has_thumb: cur_has_thumb,
                    is_current_head: lifecycle == NodeLifecycle::Live,
                    lifecycle,
                });
            }
            Ok(out)
        })
    }

    /// Count permanently deleted / Empty-Trashed nodes (`removed = 1`), optionally scoped to
    /// an original parent directory.
    pub fn deleted_node_count(&self, parent_id: Option<String>) -> Result<u64> {
        let request = self.unlocked()?.request()?;
        let filter_parent = parent_id.as_deref().map(browse::parse).transpose()?;
        let trash = trash_root_id();
        self.query_for(&request, |db, stop| {
            let mut stmt = db.prepare_cached(
                "SELECT id, parent FROM nodes WHERE removed = 1 AND id != ?1",
            )?;
            let mut rows = stmt.query([trash])?;
            let mut count = 0u64;
            while let Some(r) = rows.next()? {
                work::check(stop)?;
                let id: Id = r.get(0)?;
                let raw_parent: Id = r.get(1)?;
                if raw_parent == trash {
                    continue;
                }
                if let Some(target_parent) = filter_parent {
                    let orig = logical_parent_id(db, &id, &raw_parent)?;
                    if orig != target_parent {
                        continue;
                    }
                }
                count += 1;
            }
            Ok(count)
        })
    }

    /// List permanently deleted / Empty-Trashed nodes (`removed = 1`) so their versions can
    /// be viewed and restored back to Head.
    pub fn list_deleted_nodes(
        &self,
        parent_id: Option<String>,
        query: Option<String>,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<DeletedNode>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let request = self.unlocked()?.request()?;
        let filter_parent = parent_id.as_deref().map(browse::parse).transpose()?;
        backfill_history_from_remote(self, &request)?;

        let terms: Vec<String> = query
            .as_deref()
            .map(index::fold)
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_owned)
            .collect();

        let trash = trash_root_id();
        self.query_for(&request, |db, stop| {
            let history_cap = read_history_limit(db)?;
            let mut stmt = db.prepare_cached(
                "SELECT n.id, n.parent, n.name, n.folded, n.kind, n.size, n.mtime, n.seq,
                        d.deleted_at_ms, d.device_name,
                        (SELECT count(*) FROM node_versions v WHERE v.node = n.id)
                 FROM nodes n
                 LEFT JOIN deleted_meta d ON d.node = n.id
                 WHERE n.removed = 1 AND n.id != ?1
                 ORDER BY n.seq DESC, n.name ASC, n.id ASC",
            )?;
            let mut rows = stmt.query([trash])?;
            let mut skip = offset;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                work::check(stop)?;
                let id: Id = r.get(0)?;
                let raw_parent: Id = r.get(1)?;
                if raw_parent == trash {
                    continue;
                }
                let folded: String = r.get(3)?;
                if !terms.is_empty() && !terms.iter().all(|t| folded.contains(t.as_str())) {
                    continue;
                }
                let orig_parent = logical_parent_id(db, &id, &raw_parent)?;
                if let Some(target_parent) = filter_parent
                    && orig_parent != target_parent
                {
                    continue;
                }
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                let name: String = r.get(2)?;
                let kind_raw: i32 = r.get(4)?;
                let size: u64 = r.get(5)?;
                let mtime_ms: i64 = r.get(6)?;
                let deleted_seq: u64 = r.get(7)?;
                let deleted_at_ms: Option<i64> = r.get(8)?;
                let device_name: Option<String> = r.get(9)?;
                let raw_ver_count: u32 = r.get(10)?;
                let orig_path = format_parent_path(db, orig_parent)?;

                out.push(DeletedNode {
                    id: hex::encode(id),
                    name,
                    kind: if kind_raw == 1 {
                        NodeKind::Dir
                    } else {
                        NodeKind::File
                    },
                    size,
                    mtime_ms,
                    deleted_seq,
                    deleted_at_ms: deleted_at_ms.unwrap_or(mtime_ms),
                    device_name: device_name.unwrap_or_default(),
                    original_parent_id: hex::encode(orig_parent),
                    original_parent_path: orig_path,
                    version_count: raw_ver_count.max(1).min(history_cap),
                });
                if out.len() == limit as usize {
                    break;
                }
            }
            Ok(out)
        })
    }

    /// Restore a chosen version (`version_seq`) of `id` to become the new live Head.
    /// Works seamlessly for Live files (reverting to an older revision), Trashed nodes,
    /// and Purged (`removed = 1` / Empty-Trashed) files or folders.
    pub fn restore_node_version(&self, id: String, version_seq: u64) -> Result<Node> {
        let request = self.unlocked()?.request()?;
        let node_id = browse::parse(&id)?;
        if node_id == ROOT_ID || node_id == trash_root_id() {
            return Err(SsyncError::InvalidArgument(
                "cannot restore root or trash container".into(),
            ));
        }
        backfill_history_from_remote(self, &request)?;
        self.sync_request(&request)?;

        // Resolve the target version's authenticated FileInfo (for files) or directory info
        // before opening the mutation transaction (in case the historical frame needs a fetch).
        let (node_kind, resolved_src, ver_mtime, ver_name, ver_parent) =
            self.query_for(&request, |db, _| {
                if is_trash_internal_dir(db, &node_id)? {
                    return Err(SsyncError::NotFound);
                }
                let cur = db
                    .prepare_cached(
                        "SELECT parent, name, kind, mtime, src, op FROM nodes WHERE id=?",
                    )?
                    .query_row([node_id], |r| {
                        Ok((
                            r.get::<_, Id>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i32>(2)?,
                            r.get::<_, i64>(3)?,
                            r.get::<_, Option<u64>>(4)?,
                            r.get::<_, Option<u32>>(5)?,
                        ))
                    })
                    .optional()?;
                let Some((cur_parent, cur_name, kind_raw, cur_mtime, cur_src, cur_op)) = cur else {
                    return Err(SsyncError::NotFound);
                };
                let kind = if kind_raw == 1 {
                    NodeKind::Dir
                } else {
                    NodeKind::File
                };
                let ver_row: Option<(u64, u32, Id, String, i64)> = db
                    .prepare_cached(
                        "SELECT src_seq, src_op, parent, name, mtime_ms
                         FROM node_versions WHERE node=?1 AND ver_seq=?2",
                    )?
                    .query_row(params![node_id, version_seq], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                    })
                    .optional()?;
                if let Some((s_seq, s_op, v_par, v_name, v_mtime)) = ver_row {
                    Ok((kind, Some((s_seq, s_op as usize)), v_mtime, v_name, v_par))
                } else if kind == NodeKind::Dir {
                    let eff = logical_parent_id(db, &node_id, &cur_parent)?;
                    Ok((kind, None, cur_mtime, cur_name, eff))
                } else if let Some((s_seq, s_op)) = cur_src.zip(cur_op)
                    && s_seq == version_seq
                {
                    let eff = logical_parent_id(db, &node_id, &cur_parent)?;
                    Ok((kind, Some((s_seq, s_op as usize)), cur_mtime, cur_name, eff))
                } else {
                    Err(SsyncError::NotFound)
                }
            })?;

        let target_file = if node_kind == NodeKind::File {
            let (s_seq, s_op) =
                resolved_src.ok_or_else(|| index::corrupt("missing version source"))?;
            Some(load_version_file_info(self, &request, s_seq, s_op)?)
        } else {
            None
        };

        self.mutation(
            &request,
            || Ok(()),
            |p| {
                let row: Option<(Id, String, i32, u64, bool, bool)> = p
                    .db
                    .query_row(
                        "SELECT parent, name, kind, seq, removed, visible FROM nodes WHERE id=?",
                        [node_id],
                        |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                                r.get(5)?,
                            ))
                        },
                    )
                    .optional()?;
                let Some((cur_parent, cur_name, kind_raw, cur_seq, cur_removed, cur_visible)) = row
                else {
                    return Err(SsyncError::NotFound);
                };
                let lifecycle = node_lifecycle(p.db, &node_id, cur_removed, cur_visible)?;
                if let Some(f) = &target_file {
                    check_file_writer_limits(p, f)?;
                }

                let mut ops = Vec::new();
                let (dest_parent, dest_name) = match lifecycle {
                    NodeLifecycle::Live => (cur_parent, cur_name),
                    NodeLifecycle::Trashed | NodeLifecycle::Purged => {
                        let desired_parent = if ver_parent != ROOT_ID
                            && !is_trash_internal_dir(p.db, &ver_parent)?
                        {
                            ver_parent
                        } else {
                            logical_parent_id(p.db, &node_id, &cur_parent)?
                        };
                        // If desired_parent or its ancestors were also purged (`removed = 1`),
                        // revive them in top-down order so the node lands at its original path.
                        let revived_parent =
                            revive_purged_ancestors(p, desired_parent, &mut ops)?;
                        let desired_name = if !is_in_trash_tree(p.db, &cur_parent)? {
                            cur_name.as_str()
                        } else {
                            ver_name.as_str()
                        };
                        let safe_name = unique_live_name(
                            p.db,
                            &revived_parent,
                            &node_id,
                            desired_name,
                            &HashSet::new(),
                        )?;
                        (revived_parent, safe_name)
                    }
                };

                ops.push(Op::put(PutNode {
                    id: node_id.to_vec(),
                    parent_id: dest_parent.to_vec(),
                    name: dest_name,
                    kind: if kind_raw == 1 {
                        fmt::NodeKind::Dir
                    } else {
                        fmt::NodeKind::File
                    } as i32,
                    mtime_ms: ver_mtime,
                    base_seq: cur_seq,
                    file: target_file.clone(),
                }));
                Ok((ops, ()))
            },
        )?;

        // If we restored a purged directory, also revive any purged descendants that fit cleanly.
        if node_kind == NodeKind::Dir {
            self.revive_purged_descendants(&request, node_id)?;
        }

        self.result_node(&request, node_id)
    }

    fn revive_purged_descendants(&self, request: &Request, root_dir: Id) -> Result<()> {
        let descendants: Vec<Id> = self.query_for(request, |db, stop| {
            let mut queue = vec![root_dir];
            let mut seen = HashSet::from([root_dir]);
            let mut out = Vec::new();
            let mut stmt = db.prepare_cached(
                "SELECT id, kind FROM nodes WHERE parent=? AND removed=1 ORDER BY kind ASC, id ASC",
            )?;
            while let Some(dir) = queue.pop() {
                work::check(stop)?;
                let children: Vec<(Id, i32)> = stmt
                    .query_map([dir], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()?;
                for (cid, ckind) in children {
                    if cid != trash_root_id() && seen.insert(cid) {
                        out.push(cid);
                        if ckind == 1 {
                            queue.push(cid);
                        }
                    }
                }
            }
            Ok(out)
        })?;
        if descendants.is_empty() {
            return Ok(());
        }

        let mut start = 0usize;
        while start < descendants.len() {
            let step = self.mutation(
                request,
                || Ok(()),
                |p| {
                    let mut ops = Vec::new();
                    let mut used = 0usize;
                    let mut v2 = false;
                    let mut consumed = 0usize;
                    for &cid in &descendants[start..] {
                        work::check(p.stop)?;
                        let row = p
                            .db
                            .query_row(
                                "SELECT parent, name, kind, mtime, seq, removed, src, op
                                 FROM nodes WHERE id=?",
                                [cid],
                                |r| {
                                    Ok((
                                        r.get::<_, Id>(0)?,
                                        r.get::<_, String>(1)?,
                                        r.get::<_, i32>(2)?,
                                        r.get::<_, i64>(3)?,
                                        r.get::<_, u64>(4)?,
                                        r.get::<_, bool>(5)?,
                                        r.get::<_, Option<u64>>(6)?,
                                        r.get::<_, Option<usize>>(7)?,
                                    ))
                                },
                            )
                            .optional()?;
                        let Some((parent, name, kind_raw, mtime, seq, true, src, op)) = row else {
                            consumed += 1;
                            continue;
                        };
                        let file = if kind_raw == 2 {
                            let Some((s_seq, s_op)) = src.zip(op) else {
                                consumed += 1;
                                continue;
                            };
                            let Ok(f) =
                                load_file_info_in_tx(p.db, p.keys, &p.frames, s_seq, s_op)
                            else {
                                consumed += 1;
                                continue;
                            };
                            check_file_writer_limits(p, &f)?;
                            Some(f)
                        } else {
                            None
                        };
                        let is_v2 = file.as_ref().is_some_and(FileInfo::is_v2);
                        let put_op = Op::put(PutNode {
                            id: cid.to_vec(),
                            parent_id: parent.to_vec(),
                            name,
                            kind: if kind_raw == 1 {
                                fmt::NodeKind::Dir
                            } else {
                                fmt::NodeKind::File
                            } as i32,
                            mtime_ms: mtime,
                            base_seq: seq,
                            file,
                        });
                        let len = prost::encoding::message::encoded_len(5, &put_op);
                        let room = if v2 || is_v2 {
                            p.op_budget_v2()
                        } else {
                            p.op_budget()
                        };
                        if ops.len() >= fmt::record::MAX_OPS_PER_RECORD || used + len > room {
                            if consumed == 0 {
                                return Err(SsyncError::InvalidArgument(
                                    "file manifest does not fit in a writer record".into(),
                                ));
                            }
                            break;
                        }
                        ops.push(put_op);
                        used += len;
                        v2 |= is_v2;
                        consumed += 1;
                    }
                    Ok((ops, consumed))
                },
            )?;
            if step == 0 {
                break;
            }
            start += step;
        }
        Ok(())
    }

    /// Open a sequential/random-access `FileReader` pinned to a specific version (`version_seq`)
    /// of `id` (live, trashed, or purged).
    pub fn open_node_version(&self, id: String, version_seq: u64) -> Result<FileReader> {
        let mut request = self.unlocked()?.request()?;
        request.scope = crate::RequestScope::FixedReader;
        let node_id = browse::parse(&id)?;
        let (src_seq, src_op) = self.resolve_file_version_source(&request, node_id, version_seq)?;
        let file = load_version_file_info(self, &request, src_seq, src_op)?;
        self.reader_from_version(&request, node_id, src_seq, src_op, file)
    }

    /// Read a byte slice from a specific version (`version_seq`) of `id` in memory only.
    pub fn read_node_version_range(
        &self,
        id: String,
        version_seq: u64,
        offset: u64,
        len: u32,
    ) -> Result<Vec<u8>> {
        let reader = self.open_node_version(id, version_seq)?;
        reader.read(offset, len)
    }

    /// Read the optional decrypted JPEG thumbnail of a specific version (`version_seq`) of `id`.
    pub fn node_version_thumbnail(&self, id: String, version_seq: u64) -> Result<Option<Vec<u8>>> {
        let reader = self.open_node_version(id, version_seq)?;
        self.read_reader_thumb(&reader)
    }

    /// Export a verified whole-file copy of a specific version (`version_seq`) of `id` to `dest_path`.
    pub fn export_node_version(
        &self,
        id: String,
        version_seq: u64,
        dest_path: String,
    ) -> Result<()> {
        let reader = self.open_node_version(id, version_seq)?;
        self.export_reader(reader, dest_path, 4)
    }

    fn resolve_file_version_source(
        &self,
        request: &Request,
        node_id: Id,
        version_seq: u64,
    ) -> Result<(u64, usize)> {
        if node_id == ROOT_ID || node_id == trash_root_id() {
            return Err(SsyncError::InvalidArgument("expected file node".into()));
        }
        backfill_history_from_remote(self, request)?;
        self.query_for(request, |db, _| {
            let row: Option<(i32, Option<u64>, Option<u32>, u64)> = db
                .prepare_cached("SELECT kind, src, op, seq FROM nodes WHERE id=?")?
                .query_row([node_id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })
                .optional()?;
            let Some((kind_raw, cur_src, cur_op, cur_seq)) = row else {
                return Err(SsyncError::NotFound);
            };
            if kind_raw != 2 {
                return Err(SsyncError::InvalidArgument("expected file node".into()));
            }
            if let Some((s_seq, s_op)) = db
                .prepare_cached(
                    "SELECT src_seq, src_op FROM node_versions WHERE node=?1 AND ver_seq=?2",
                )?
                .query_row(params![node_id, version_seq], |r| {
                    Ok((r.get::<_, u64>(0)?, r.get::<_, u32>(1)?))
                })
                .optional()?
            {
                return Ok((s_seq, s_op as usize));
            }
            if let Some((s_seq, s_op)) = cur_src.zip(cur_op)
                && (version_seq == s_seq || version_seq == cur_seq || version_seq == 0)
            {
                return Ok((s_seq, s_op as usize));
            }
            Err(SsyncError::NotFound)
        })
    }
}

fn revive_purged_ancestors(
    p: &mutations::Plan<'_>,
    desired_parent: Id,
    ops: &mut Vec<Op>,
) -> Result<Id> {
    if desired_parent == ROOT_ID || is_trash_internal_dir(p.db, &desired_parent)? {
        return Ok(ROOT_ID);
    }
    let mut chain = Vec::new();
    let mut cursor = desired_parent;
    let mut seen = HashSet::new();
    while cursor != ROOT_ID {
        if !seen.insert(cursor) || chain.len() > 64 || is_trash_internal_dir(p.db, &cursor)? {
            return Ok(ROOT_ID);
        }
        let row: Option<(Id, String, i32, i64, u64, bool, bool)> = p
            .db
            .query_row(
                "SELECT parent, name, kind, mtime, seq, removed, visible FROM nodes WHERE id=?",
                [cursor],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .optional()?;
        let Some((raw_parent, name, 1, mtime, seq, removed, visible)) = row else {
            return Ok(ROOT_ID);
        };
        if visible && !is_in_trash_tree(p.db, &cursor)? {
            break;
        }
        if !removed {
            // Ancestor is currently inside active Trash; do not implicitly untrash it.
            return Ok(ROOT_ID);
        }
        let eff_parent = logical_parent_id(p.db, &cursor, &raw_parent)?;
        chain.push((cursor, eff_parent, name, mtime, seq));
        cursor = eff_parent;
    }
    chain.reverse();
    let mut active_parent = cursor;
    for (dir_id, _, name, mtime, seq) in chain {
        let safe_name = unique_live_name(p.db, &active_parent, &dir_id, &name, &HashSet::new())?;
        ops.push(Op::put(PutNode {
            id: dir_id.to_vec(),
            parent_id: active_parent.to_vec(),
            name: safe_name,
            kind: fmt::NodeKind::Dir as i32,
            mtime_ms: mtime,
            base_seq: seq,
            file: None,
        }));
        active_parent = dir_id;
    }
    Ok(desired_parent)
}

fn collect_visible_subtree_postorder(
    db: &Connection,
    stop: &AtomicBool,
    root: Id,
    seen: &mut HashSet<Id>,
    out: &mut Vec<Id>,
) -> Result<()> {
    work::check(stop)?;
    if !seen.insert(root) {
        return Ok(());
    }
    let kind: Option<i32> = db
        .prepare_cached("SELECT kind FROM nodes WHERE id=? AND visible=1")?
        .query_row([root], |r| r.get(0))
        .optional()?;
    if kind == Some(1) {
        let mut stmt =
            db.prepare_cached("SELECT id FROM nodes WHERE parent=? AND visible=1 ORDER BY id")?;
        let children: Vec<Id> = stmt
            .query_map([root], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for child in children {
            collect_visible_subtree_postorder(db, stop, child, seen, out)?;
        }
    }
    if kind.is_some() {
        out.push(root);
    }
    Ok(())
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
    use crate::{
        ByteSource, CancelToken, ConflictPolicy, SortKey, TransferProgress, UploadRequest,
        ROOT_ID as ROOT,
    };
    use ssync_net::MemoryRemote;

    struct MemSource(Vec<u8>);
    impl ByteSource for MemSource {
        fn len(&self) -> Result<u64> {
            Ok(self.0.len() as u64)
        }
        fn read(&self, offset: u64, len: u32) -> Result<Vec<u8>> {
            let start = (offset as usize).min(self.0.len());
            let end = start.saturating_add(len as usize).min(self.0.len());
            Ok(self.0[start..end].to_vec())
        }
    }
    struct NoProgress;
    impl TransferProgress for NoProgress {
        fn on_progress(&self, _: u64, _: u64) {}
    }

    fn upload(vault: &Vault, parent_id: &str, name: &str, bytes: &[u8], mtime_ms: i64) -> Node {
        vault
            .upload_stream(
                UploadRequest {
                    parent_id: parent_id.to_owned(),
                    name: name.to_owned(),
                    mime: "text/plain".into(),
                    size: bytes.len() as u64,
                    mtime_ms,
                    taken_at_ms: 0,
                    width: 0,
                    height: 0,
                    duration_ms: 0,
                    thumb: None,
                    conflict_policy: ConflictPolicy::Overwrite,
                },
                &MemSource(bytes.to_vec()),
                &NoProgress,
                &CancelToken::new(),
            )
            .unwrap()
            .node
    }

    #[test]
    fn trash_version_history_limit_and_empty_trash_restore_to_head() {
        let dir_a = tempfile::tempdir().unwrap();
        let path_a = dir_a.path().display().to_string();
        let remote = MemoryRemote::new();
        let va = Vault::open_with_remote(path_a.clone(), path_a, Box::new(remote.clone())).unwrap();
        let rk = va
            .create_vault("memory".into(), "token".into(), "MacBook".into(), "pw".into())
            .unwrap();

        // Default version limit is 5.
        assert_eq!(va.version_history_limit().unwrap(), 5);
        assert!(va.set_version_history_limit(0).is_err());
        assert!(va.set_version_history_limit(51).is_err());

        let docs = va.create_folder(ROOT.into(), "Docs".into()).unwrap();
        // Write 7 distinct versions of report.txt.
        let mut last_node = None;
        for i in 1..=7 {
            let content = format!("report version {i}");
            last_node = Some(upload(&va, &docs.id, "report.txt", content.as_bytes(), i * 1000));
        }
        let report = last_node.unwrap();

        // Default limit (5) returns versions 7, 6, 5, 4, 3.
        let v_default = va.list_node_versions(report.id.clone()).unwrap();
        assert_eq!(v_default.len(), 5);
        assert!(v_default[0].is_current_head);
        assert_eq!(v_default[0].lifecycle, NodeLifecycle::Live);
        assert_eq!(v_default[0].parent_path, "/Docs");
        assert_eq!(v_default[0].device_name, "MacBook");

        // Changing setting to 3 returns newest 3; setting to 10 returns all 7.
        va.set_version_history_limit(3).unwrap();
        assert_eq!(va.version_history_limit().unwrap(), 3);
        assert_eq!(va.list_node_versions(report.id.clone()).unwrap().len(), 3);

        va.set_version_history_limit(10).unwrap();
        let all_seven = va.list_node_versions(report.id.clone()).unwrap();
        assert_eq!(all_seven.len(), 7);
        // Read version #2 directly without restoring yet.
        let v2_entry = &all_seven[5]; // index 5 = version 2 (newest-first: 7,6,5,4,3,2,1)
        let v2_bytes = va
            .read_node_version_range(report.id.clone(), v2_entry.version_seq, 0, 1024)
            .unwrap();
        assert_eq!(v2_bytes, b"report version 2");

        // Reset limit back to default 5.
        va.set_version_history_limit(5).unwrap();

        // Move report.txt to Trash: hidden from live browse/search/stats, shown in Trash,
        // and does NOT consume a version slot!
        assert_eq!(va.trash_nodes(vec![report.id.clone()]).unwrap(), 1);
        assert!(
            va.list_children(docs.id.clone(), SortKey::Name, false, 0, 50)
                .unwrap()
                .is_empty()
        );
        assert!(va.search("report".into(), 0, 50).unwrap().is_empty());
        assert_eq!(va.folder_stats(ROOT.into()).unwrap().file_count, 0);
        assert_eq!(va.trash_count().unwrap(), 1);
        let trashed = va.list_trash(0, 50).unwrap();
        assert_eq!(trashed.len(), 1);
        assert_eq!(trashed[0].node.id, report.id);
        assert_eq!(trashed[0].original_parent_path, "/Docs");

        // Restore from Trash with a colliding sibling created meanwhile -> gets " (restored)" suffix.
        let newcomer = upload(&va, &docs.id, "report.txt", b"new sibling", 9000);
        let restored = va.restore_trash_nodes(vec![report.id.clone()]).unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].name, "report (restored).txt");
        assert_eq!(va.trash_count().unwrap(), 0);
        va.delete_nodes(vec![newcomer.id.clone()]).unwrap();
        va.rename_node(report.id.clone(), "report.txt".into())
            .unwrap();

        // Now move the ENTIRE /Docs folder to Trash and EMPTY TRASH!
        assert_eq!(va.trash_nodes(vec![docs.id.clone()]).unwrap(), 1);
        assert_eq!(va.trash_count().unwrap(), 1);
        assert_eq!(va.empty_trash().unwrap(), 1);
        assert_eq!(va.trash_count().unwrap(), 0);

        // Both report.txt (via Empty Trash) and newcomer (via direct delete) are discoverable!
        let deleted = va
            .list_deleted_nodes(None, Some("report".into()), 0, 50)
            .unwrap();
        assert_eq!(deleted.len(), 2);
        let deleted_report = deleted.iter().find(|d| d.id == report.id).unwrap();
        assert_eq!(deleted_report.original_parent_path, "/Docs");
        assert_eq!(deleted_report.version_count, 5);
        let deleted_newcomer = deleted.iter().find(|d| d.id == newcomer.id).unwrap();
        assert_eq!(deleted_newcomer.version_count, 1);

        // Even after Empty Trash, viewing versions of report.txt shows 5 versions (Purged)
        // and restoring an older version (e.g. version #4) revives /Docs AND makes v4 the new Head!
        let purged_versions = va.list_node_versions(report.id.clone()).unwrap();
        assert_eq!(purged_versions.len(), 5);
        assert_eq!(purged_versions[0].lifecycle, NodeLifecycle::Purged);
        let v4_seq = purged_versions[3].version_seq; // 7, 6, 5, 4, 3 -> index 3 is v4

        let revived = va.restore_node_version(report.id.clone(), v4_seq).unwrap();
        assert_eq!(revived.name, "report.txt");
        assert_eq!(revived.parent_id, docs.id);
        assert_eq!(va.read_file(report.id.clone(), 0, 1024).unwrap(), b"report version 4");

        // Second device joins (and backfills history from remote) and sees identical Head + versions!
        let dir_b = tempfile::tempdir().unwrap();
        let path_b = dir_b.path().display().to_string();
        let vb = Vault::open_with_remote(path_b.clone(), path_b, Box::new(remote)).unwrap();
        vb.configure("memory".into(), "token".into(), "iPhone".into())
            .unwrap();
        vb.unlock_with_recovery_key(rk).unwrap();
        vb.sync_now().unwrap();
        assert_eq!(vb.read_file(report.id.clone(), 0, 1024).unwrap(), b"report version 4");
        let vb_versions = vb.list_node_versions(report.id.clone()).unwrap();
        assert_eq!(vb_versions.len(), 5);
        assert!(vb_versions[0].is_current_head);
    }
}
