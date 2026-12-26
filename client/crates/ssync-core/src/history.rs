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
    collections::{HashMap, HashSet, VecDeque},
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
    backfilled_from_seq INTEGER NOT NULL DEFAULT 0,
    blobs_repaired INTEGER NOT NULL DEFAULT 0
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
CREATE TABLE IF NOT EXISTS version_blobs(
    node BLOB NOT NULL,
    ver_seq INTEGER NOT NULL,
    blob BLOB NOT NULL,
    PRIMARY KEY(node, ver_seq, blob)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS version_blobs_id ON version_blobs(blob);
CREATE TABLE IF NOT EXISTS trash_meta(
    node BLOB PRIMARY KEY,
    trashed_seq INTEGER NOT NULL,
    trashed_at_ms INTEGER NOT NULL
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

pub(crate) fn has_version_blobs_table(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='version_blobs')",
        [],
        |r| r.get(0),
    )?)
}

fn record_version_blobs_into(
    tx: &Connection,
    table: &str,
    node: &Id,
    ver_seq: u64,
    file: &FileInfo,
) -> Result<()> {
    tx.prepare_cached(&format!(
        "DELETE FROM {table} WHERE node=?1 AND ver_seq=?2"
    ))?
    .execute(params![node, ver_seq])?;
    let mut stmt = tx.prepare_cached(&format!(
        "INSERT OR IGNORE INTO {table}(node, ver_seq, blob) VALUES(?1, ?2, ?3)"
    ))?;
    for blob in file.chunk_ids.as_chunks::<32>().0 {
        stmt.execute(params![node, ver_seq, blob])?;
    }
    if let Some(thumb) = &file.thumb {
        stmt.execute(params![node, ver_seq, &thumb.blob_id])?;
    }
    Ok(())
}

/// True if `id` lies under `trash_root_id()` and neither `id` nor any ancestor up to
/// `trash_root_id()` has `removed = 1` (i.e. currently in active soft-delete Trash).
fn is_in_active_trash_tree(db: &Connection, id: &Id) -> Result<bool> {
    if *id == ROOT_ID {
        return Ok(false);
    }
    let trash = trash_root_id();
    if *id == trash {
        let vis: Option<bool> = db
            .prepare_cached("SELECT NOT removed FROM nodes WHERE id=?")?
            .query_row([trash], |r| r.get(0))
            .optional()?;
        return Ok(vis == Some(true));
    }
    let mut seen = HashSet::new();
    let mut cursor = *id;
    let mut stmt = db.prepare_cached("SELECT parent, removed FROM nodes WHERE id=?")?;
    while cursor != ROOT_ID {
        if !seen.insert(cursor) {
            return Err(index::corrupt("cycle in trash ancestor check"));
        }
        let Some((parent, removed)) = stmt
            .query_row([cursor], |r| Ok((r.get::<_, Id>(0)?, r.get::<_, bool>(1)?)))
            .optional()?
        else {
            return Ok(false);
        };
        if removed {
            return Ok(false);
        }
        if cursor == trash {
            return Ok(true);
        }
        cursor = parent;
    }
    Ok(false)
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
                // Confirm the reducer actually accepted and applied this op to `id`.
                #[allow(clippy::type_complexity)]
                let applied: Option<(Id, String, i32, i64, u64, bool, Option<u64>, Option<u32>)> =
                    tx.prepare_cached(
                        "SELECT parent, name, kind, mtime, seq, removed, src, op
                         FROM nodes WHERE id=?",
                    )?
                    .query_row([id], |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                        ))
                    })
                    .optional()?;
                let Some((
                    node_parent,
                    node_name,
                    node_kind,
                    node_mtime,
                    node_seq,
                    node_removed,
                    node_src,
                    node_op,
                )) = applied
                else {
                    continue;
                };
                if node_seq != entry.seq {
                    continue;
                }
                if node_kind == 2
                    && (node_src, node_op) != (Some(entry.seq), Some(op_idx as u32))
                {
                    // Another op in this record won on `id`, or this Put was rejected / diverted
                    // to a conflict copy (`seed_conflict_copies_at_seq` handles conflict copies).
                    continue;
                }

                let in_trash = is_in_trash_tree(tx, &raw_parent)?;
                let eff_parent = logical_parent_id(tx, &id, &raw_parent)?;

                if !node_removed && is_in_active_trash_tree(tx, &id)? {
                    let trashed_at = if record.created_at_ms > 0 {
                        record.created_at_ms
                    } else {
                        put.mtime_ms
                    };
                    tx.prepare_cached(
                        "INSERT OR REPLACE INTO trash_meta(node, trashed_seq, trashed_at_ms)
                         VALUES(?1, ?2, ?3)",
                    )?
                    .execute(params![id, entry.seq, trashed_at])?;
                } else {
                    tx.prepare_cached("DELETE FROM trash_meta WHERE node=?")?
                        .execute([id])?;
                }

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
                        let keep_name = if in_trash {
                            prev_name
                        } else {
                            put.name.clone()
                        };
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
                            put.mtime_ms,
                            has_thumb,
                            id,
                            ver_seq,
                        ])?;
                        record_version_blobs_into(tx, "version_blobs", &id, ver_seq, file)?;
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
                            &put.name,
                            file.size,
                            put.mtime_ms,
                            record.created_at_ms,
                            record.device_name,
                            file.content_hash,
                            has_thumb,
                        ])?;
                        record_version_blobs_into(tx, "version_blobs", &id, entry.seq, file)?;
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
                    if !node_removed {
                        tx.prepare_cached("DELETE FROM deleted_meta WHERE node=?")?
                            .execute([id])?;
                    }
                } else if node_kind == 1 {
                    let cur_in_trash = is_in_trash_tree(tx, &node_parent)?;
                    let cur_eff_parent = logical_parent_id(tx, &id, &node_parent)?;
                    let prev: Option<(Id, String)> = tx
                        .prepare_cached(
                            "SELECT parent, name FROM node_versions
                             WHERE node=? ORDER BY ver_seq DESC LIMIT 1",
                        )?
                        .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
                        .optional()?;
                    let (keep_parent, keep_name) = match (cur_in_trash, prev) {
                        (true, Some((p, n))) => (p, n),
                        _ => (cur_eff_parent, node_name),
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
                    if !node_removed {
                        tx.prepare_cached("DELETE FROM deleted_meta WHERE node=?")?
                            .execute([id])?;
                    }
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
                    .prepare_cached(
                        "SELECT EXISTS(SELECT 1 FROM nodes WHERE id=? AND removed=1 AND seq=?)",
                    )?
                    .query_row(params![id, entry.seq], |r| r.get(0))?;
                if removed_now {
                    tx.prepare_cached(
                        "INSERT OR REPLACE INTO deleted_meta(node, deleted_seq, deleted_at_ms, device_name)
                         VALUES(?1, ?2, ?3, ?4)",
                    )?
                    .execute(params![id, entry.seq, record.created_at_ms, record.device_name])?;
                    tx.prepare_cached("DELETE FROM trash_meta WHERE node=?")?
                        .execute([id])?;
                }
            }
            None => {}
        }
    }

    seed_conflict_copies_at_seq(tx, entry, record)?;

    if pruned {
        prune_orphan_frames(tx)?;
    }
    Ok(())
}

fn seed_conflict_copies_at_seq(
    tx: &Connection,
    entry: &ssync_net::LogEntry,
    record: &LogRecord,
) -> Result<()> {
    let seq = entry.seq;
    let mut stmt = tx.prepare_cached(
        "SELECT id, parent, name, mtime, src, op, size, thumb IS NOT NULL
         FROM nodes WHERE created=?1 AND kind=2",
    )?;
    let copies = stmt
        .query_map([seq], |r| {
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
        let inline_file = (src_seq == seq)
            .then(|| record.ops.get(src_op as usize))
            .flatten()
            .and_then(|o| match &o.kind {
                Some(Kind::Put(p)) => p.file.as_ref(),
                _ => None,
            });
        let content_hash = inline_file.map(|f| f.content_hash.as_slice());
        let eff_parent = logical_parent_id(tx, &cid, &parent)?;
        tx.prepare_cached(
            "INSERT OR IGNORE INTO node_versions(
                node, ver_seq, src_seq, src_op, parent, name, kind, size,
                mtime_ms, created_at_ms, device_name, content_hash, has_thumb
             ) VALUES(?1,?2,?3,?4,?5,?6,2,?7,?8,?9,?10,?11,?12)",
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
            content_hash,
            i32::from(has_thumb),
        ])?;
        if let Some(file) = inline_file {
            tx.prepare_cached(
                "INSERT OR IGNORE INTO version_frames(seq, rid, payload) VALUES(?1, ?2, ?3)",
            )?
            .execute(params![entry.seq, entry.record_id, entry.payload])?;
            record_version_blobs_into(tx, "version_blobs", &cid, seq, file)?;
        } else {
            tx.prepare_cached(
                "INSERT OR IGNORE INTO version_frames(seq, rid, payload)
                 SELECT seq, rid, payload FROM seen WHERE seq=? AND payload IS NOT NULL",
            )?
            .execute([src_seq])?;
            tx.prepare_cached(
                "INSERT OR IGNORE INTO version_blobs(node, ver_seq, blob)
                 SELECT ?1, ?2, blob FROM chunks WHERE node = ?1
                 UNION
                 SELECT ?1, ?2, thumb FROM nodes WHERE id = ?1 AND thumb IS NOT NULL",
            )?
            .execute(params![cid, seq])?;
        }
    }
    Ok(())
}

fn prune_orphan_frames(tx: &Connection) -> Result<()> {
    prune_orphan_frames_in(tx, "version_frames", "node_versions", "version_blobs")
}

fn prune_orphan_frames_in(
    tx: &Connection,
    frames_table: &str,
    versions_table: &str,
    blobs_table: &str,
) -> Result<()> {
    tx.execute(
        &format!(
            "DELETE FROM {frames_table} WHERE seq NOT IN (
                SELECT DISTINCT src_seq FROM {versions_table} WHERE kind=2
             )"
        ),
        [],
    )?;
    tx.execute(
        &format!(
            "DELETE FROM {blobs_table} WHERE NOT EXISTS (
                SELECT 1 FROM {versions_table} v
                WHERE v.node = {blobs_table}.node AND v.ver_seq = {blobs_table}.ver_seq
             )"
        ),
        [],
    )?;
    Ok(())
}

fn ensure_blobs_repaired_column(db: &Connection) -> Result<()> {
    let has_col: bool = db
        .prepare("PRAGMA table_info(version_index_state)")?
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .iter()
        .any(|c| c == "blobs_repaired");
    if !has_col {
        db.execute(
            "ALTER TABLE version_index_state ADD COLUMN blobs_repaired INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    Ok(())
}

fn mark_version_blobs_repaired(db: &Connection) -> Result<()> {
    db.execute(
        "INSERT INTO version_index_state(singleton, seeded, backfilled_from_seq, blobs_repaired)
         VALUES(1, 0, 0, 1)
         ON CONFLICT(singleton) DO UPDATE SET blobs_repaired = 1",
        [],
    )?;
    Ok(())
}

fn mark_version_blobs_pending(db: &Connection) -> Result<()> {
    db.execute(
        "INSERT INTO version_index_state(singleton, seeded, backfilled_from_seq, blobs_repaired)
         VALUES(1, 0, 0, 0)
         ON CONFLICT(singleton) DO UPDATE SET blobs_repaired = 0",
        [],
    )?;
    Ok(())
}

/// Populate any missing `version_blobs` entries for pre-existing `node_versions` rows so GC
/// retains historical version chunks on stores upgraded in place.
pub(crate) fn repair_missing_version_blobs(db: &Connection, keys: &(LogKey, Id)) -> Result<()> {
    if !has_history_tables(db)? || !has_version_blobs_table(db)? {
        return Ok(());
    }
    ensure_blobs_repaired_column(db)?;
    let repaired: Option<i32> = db
        .query_row(
            "SELECT blobs_repaired FROM version_index_state WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if repaired == Some(1) {
        return Ok(());
    }
    let has_versions: bool =
        db.query_row("SELECT EXISTS(SELECT 1 FROM node_versions)", [], |r| {
            r.get(0)
        })?;
    if !has_versions {
        mark_version_blobs_repaired(db)?;
        return Ok(());
    }
    let needs_repair: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM node_versions nv
            WHERE nv.kind = 2
              AND (nv.size > 0 OR nv.has_thumb != 0)
              AND NOT EXISTS (
                  SELECT 1 FROM version_blobs vb
                  WHERE vb.node = nv.node AND vb.ver_seq = nv.ver_seq
              )
         )",
        [],
        |r| r.get(0),
    )?;
    if !needs_repair {
        mark_version_blobs_repaired(db)?;
        return Ok(());
    }
    let missing: Vec<(Id, u64, u64, u32)> = {
        let mut stmt = db.prepare(
            "SELECT nv.node, nv.ver_seq, nv.src_seq, nv.src_op
             FROM node_versions nv
             WHERE nv.kind = 2
               AND (nv.size > 0 OR nv.has_thumb != 0)
               AND NOT EXISTS (
                   SELECT 1 FROM version_blobs vb
                   WHERE vb.node = nv.node AND vb.ver_seq = nv.ver_seq
               )",
        )?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    db.execute_batch("SAVEPOINT repair_version_blobs;")?;
    let outcome = (|| -> Result<()> {
        let sources = index::Sources::default();
        let mut all_repaired = true;
        for (node, ver_seq, src_seq, src_op) in missing {
            if let Ok(file) = load_file_info_in_tx(db, keys, &sources, src_seq, src_op as usize) {
                record_version_blobs_into(db, "version_blobs", &node, ver_seq, &file)?;
            } else {
                let is_current: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM nodes WHERE id=?1 AND src=?2 AND op=?3)",
                    params![node, src_seq, src_op],
                    |r| r.get(0),
                )?;
                if is_current {
                    db.execute(
                        "INSERT OR IGNORE INTO version_blobs(node, ver_seq, blob)
                         SELECT ?1, ?2, blob FROM chunks WHERE node = ?1
                         UNION
                         SELECT ?1, ?2, thumb FROM nodes WHERE id = ?1 AND thumb IS NOT NULL",
                        params![node, ver_seq],
                    )?;
                } else {
                    all_repaired = false;
                }
            }
        }
        if all_repaired {
            mark_version_blobs_repaired(db)?;
        } else {
            mark_version_blobs_pending(db)?;
        }
        Ok(())
    })();
    match outcome {
        Ok(()) => {
            db.execute_batch("RELEASE SAVEPOINT repair_version_blobs;")?;
            Ok(())
        }
        Err(e) => {
            let _ = db.execute_batch(
                "ROLLBACK TO SAVEPOINT repair_version_blobs;
                 RELEASE SAVEPOINT repair_version_blobs;",
            );
            Err(e)
        }
    }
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
        repair_missing_version_blobs(tx, keys)?;
        return Ok(backfilled_from);
    }

    let had_preexisting_versions: bool =
        tx.query_row("SELECT EXISTS(SELECT 1 FROM node_versions)", [], |r| {
            r.get(0)
        })?;
    let trash = trash_root_id();
    let sources = index::Sources::default();
    let mut stmt = tx.prepare(
        "SELECT id, parent, name, kind, mtime, seq, src, op, size, thumb IS NOT NULL, removed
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
        let removed: bool = r.get(10)?;
        let eff_parent = logical_parent_id(tx, &id, &raw_parent)?;

        if !removed && is_in_active_trash_tree(tx, &id)? {
            tx.prepare_cached(
                "INSERT OR IGNORE INTO trash_meta(node, trashed_seq, trashed_at_ms)
                 VALUES(?1, ?2, ?3)",
            )?
            .execute(params![id, seq, mtime])?;
        }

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
            let mut recorded_blobs = false;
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
                        record_version_blobs_into(tx, "version_blobs", &id, src_seq, f)?;
                        recorded_blobs = true;
                    }
                }
                tx.prepare_cached(
                    "INSERT OR IGNORE INTO version_frames(seq, rid, payload) VALUES(?1,?2,?3)",
                )?
                .execute(params![src_seq, rid, payload])?;
            } else if let Ok(mut f) =
                sources.file(tx, &keys.0, &keys.1, src_seq, src_op as usize)
            {
                record_version_blobs_into(tx, "version_blobs", &id, src_seq, &f)?;
                recorded_blobs = true;
                content_hash = Some(std::mem::take(&mut f.content_hash));
            }
            if !recorded_blobs {
                tx.prepare_cached(
                    "INSERT OR IGNORE INTO version_blobs(node, ver_seq, blob)
                     SELECT ?1, ?2, blob FROM chunks WHERE node = ?1
                     UNION
                     SELECT ?1, ?2, thumb FROM nodes WHERE id = ?1 AND thumb IS NOT NULL",
                )?
                .execute(params![id, src_seq])?;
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
    ensure_blobs_repaired_column(tx)?;
    tx.execute(
        "INSERT INTO version_index_state(singleton, seeded, backfilled_from_seq, blobs_repaired)
         VALUES(1, 1, ?1, 0)
         ON CONFLICT(singleton) DO UPDATE SET seeded = 1, backfilled_from_seq = excluded.backfilled_from_seq",
        [backfilled_from],
    )?;
    if !had_preexisting_versions {
        mark_version_blobs_repaired(tx)?;
    } else {
        repair_missing_version_blobs(tx, keys)?;
    }
    Ok(backfilled_from)
}

const DROP_BACKFILL_STAGING: &str = "
DROP TABLE IF EXISTS backfill_version_frames;
DROP TABLE IF EXISTS backfill_node_versions;
DROP TABLE IF EXISTS backfill_version_blobs;
DROP TABLE IF EXISTS backfill_deleted_meta;
DROP TABLE IF EXISTS backfill_trash_meta;
";

const CREATE_BACKFILL_STAGING: &str = "
CREATE TABLE backfill_version_frames(
    seq INTEGER PRIMARY KEY,
    rid BLOB NOT NULL,
    payload BLOB NOT NULL
);
CREATE TABLE backfill_node_versions(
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
CREATE INDEX backfill_node_versions_src ON backfill_node_versions(src_seq);
CREATE TABLE backfill_version_blobs(
    node BLOB NOT NULL,
    ver_seq INTEGER NOT NULL,
    blob BLOB NOT NULL,
    PRIMARY KEY(node, ver_seq, blob)
) WITHOUT ROWID;
CREATE TABLE backfill_deleted_meta(
    node BLOB PRIMARY KEY,
    deleted_seq INTEGER NOT NULL,
    deleted_at_ms INTEGER NOT NULL,
    device_name TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE backfill_trash_meta(
    node BLOB PRIMARY KEY,
    trashed_seq INTEGER NOT NULL,
    trashed_at_ms INTEGER NOT NULL
) WITHOUT ROWID;
";

fn cleanup_backfill_staging(vault: &Vault, request: &Request) {
    let _ = vault.work(
        request,
        |_| Ok(()),
        |disk, (), _| {
            disk.db.execute_batch(DROP_BACKFILL_STAGING)?;
            Ok(())
        },
        |_, ()| Ok(()),
    );
}

/// Ensure `version_blobs` and `node_versions` are seeded and fully backfilled from `seq = 1`
/// before authorizing a `history-and-reservations` GC sweep declaration. Fails closed if the
/// store has `cursor > 0` and remote history backfill could not complete.
pub(crate) fn ensure_history_complete_for_sweep(vault: &Vault, request: &Request) -> Result<()> {
    vault.work(
        request,
        |_| Ok(()),
        |disk, (), _| {
            disk.db.execute_batch(SCHEMA)?;
            Ok(())
        },
        |_, ()| Ok(()),
    )?;
    backfill_history_from_remote(vault, request)?;
    vault.query_for(request, |db, _| {
        let cursor: u64 = db.query_row("SELECT cursor FROM config", [], |r| r.get(0))?;
        if cursor == 0 {
            return Ok(());
        }
        let state: Option<(i32, u64)> = db
            .query_row(
                "SELECT seeded, backfilled_from_seq FROM version_index_state WHERE singleton=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if state != Some((1, 1)) {
            return Err(SsyncError::Conflict(
                "version history backfill incomplete; sync online before GC sweep".into(),
            ));
        }
        let unindexed_versions: bool = db.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM node_versions nv
                WHERE nv.kind = 2
                  AND (nv.size > 0 OR nv.has_thumb != 0)
                  AND NOT EXISTS (
                      SELECT 1 FROM version_blobs vb
                      WHERE vb.node = nv.node AND vb.ver_seq = nv.ver_seq
                  )
             )",
            [],
            |r| r.get(0),
        )?;
        if unindexed_versions {
            return Err(SsyncError::Conflict(
                "version history blob inventory incomplete; cannot authorize GC sweep".into(),
            ));
        }
        Ok(())
    })
}

/// Replay a clean history pass over `1..=cursor` from the remote log when earlier frames
/// were not observed locally (e.g. after `--trust-checkpoint` bootstrap or pre-upgrade sync).
/// Processes one page at a time into encrypted SQLCipher staging tables so memory usage stays
/// bounded regardless of vault log length. Best-effort on network errors: offline callers keep
/// their locally seeded catalog versions.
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

    let ready = vault.work(
        request,
        |_| Ok(()),
        move |disk, (), _| {
            let now_cursor: u64 =
                disk.db
                    .query_row("SELECT cursor FROM config", [], |r| r.get(0))?;
            if now_cursor != cursor {
                return Ok(false);
            }
            let tx = disk.db.transaction()?;
            tx.execute_batch(DROP_BACKFILL_STAGING)?;
            tx.execute_batch(CREATE_BACKFILL_STAGING)?;
            tx.commit()?;
            Ok(true)
        },
        |_, ok| Ok(ok),
    )?;
    if !ready {
        return Ok(());
    }

    let mut after = 0u64;
    let mut mem = fmt::MemoryStore::new();
    let mut bucket_origins: HashMap<Id, Id> = HashMap::new();

    while after < cursor {
        let fetch_res = match vault.remote_read(
            || vault.resume(request).map(drop),
            || {
                request
                    .remote
                    .read_log(after, ssync_net::MAX_LOG_LIMIT, index::LOG_PAGE_BYTES)
            },
        ) {
            Ok(res) => res,
            Err(e) => {
                cleanup_backfill_staging(vault, request);
                return Err(e);
            }
        };
        let page = match fetch_res {
            Ok(p) => p,
            Err(
                ssync_net::RemoteError::Network(_)
                | ssync_net::RemoteError::RateLimited { .. },
            ) => {
                // Offline or rate-limited: drop staging and keep local seed.
                cleanup_backfill_staging(vault, request);
                return Ok(());
            }
            Err(e) => {
                cleanup_backfill_staging(vault, request);
                return Err(e.into());
            }
        };
        if page.entries.is_empty() {
            break;
        }
        let expected_rids: HashMap<u64, Id> = match vault.query_for(request, |db, _| {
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
        }) {
            Ok(m) => m,
            Err(e) => {
                cleanup_backfill_staging(vault, request);
                return Err(e);
            }
        };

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
                cleanup_backfill_staging(vault, request);
                return Err(SsyncError::Corrupt(
                    "historical log record id mismatch".into(),
                ));
            }
            if let Ok(rec) = fmt::open_record(&keys.0, &keys.1, &entry.record_id, &entry.payload) {
                decoded.push((entry, rec));
            }
        }
        if decoded.is_empty() {
            continue;
        }

        let step = vault.work(
            request,
            |_| Ok(()),
            move |disk, (), stop| {
                let now_cursor: u64 =
                    disk.db
                        .query_row("SELECT cursor FROM config", [], |r| r.get(0))?;
                if now_cursor != cursor {
                    disk.db.execute_batch(DROP_BACKFILL_STAGING)?;
                    return Ok((mem, bucket_origins, false));
                }
                let tx = disk.db.transaction()?;
                replay_history_page_into_staging(
                    &tx,
                    &decoded,
                    &mut mem,
                    &mut bucket_origins,
                    stop,
                )?;
                tx.commit()?;
                Ok((mem, bucket_origins, true))
            },
            |_, out| Ok(out),
        );
        match step {
            Ok((next_mem, next_buckets, true)) => {
                mem = next_mem;
                bucket_origins = next_buckets;
            }
            Ok((_, _, false)) => return Ok(()),
            Err(e) => {
                cleanup_backfill_staging(vault, request);
                return Err(e);
            }
        }
    }

    drop(mem);
    drop(bucket_origins);

    let finish = vault.work(
        request,
        |_| Ok(()),
        move |disk, (), _| {
            let tx = disk.db.transaction()?;
            ensure_blobs_repaired_column(&tx)?;
            let now_cursor: u64 = tx.query_row("SELECT cursor FROM config", [], |r| r.get(0))?;
            if now_cursor == cursor {
                tx.execute_batch(
                    "DELETE FROM node_versions;
                     DELETE FROM version_frames;
                     DELETE FROM version_blobs;
                     DELETE FROM deleted_meta;
                     DELETE FROM trash_meta;
                     INSERT INTO node_versions SELECT * FROM backfill_node_versions;
                     INSERT INTO version_frames SELECT * FROM backfill_version_frames;
                     INSERT INTO version_blobs SELECT * FROM backfill_version_blobs;
                     INSERT INTO deleted_meta SELECT * FROM backfill_deleted_meta;
                     INSERT INTO trash_meta SELECT * FROM backfill_trash_meta;
                     INSERT OR REPLACE INTO version_index_state(singleton, seeded, backfilled_from_seq, blobs_repaired)
                     VALUES(1, 1, 1, 1);",
                )?;
            }
            tx.execute_batch(DROP_BACKFILL_STAGING)?;
            tx.commit()?;
            Ok(())
        },
        |_, ()| Ok(()),
    );
    if finish.is_err() {
        cleanup_backfill_staging(vault, request);
    }
    finish
}

/// Apply a single authenticated `(LogEntry, LogRecord)` page into the `backfill_*` staging
/// tables using the running in-memory reducer mirror, pruning evicted frames/blobs per page.
fn replay_history_page_into_staging(
    tx: &Connection,
    page: &[(ssync_net::LogEntry, LogRecord)],
    mem: &mut fmt::MemoryStore,
    bucket_origins: &mut HashMap<Id, Id>,
    stop: &AtomicBool,
) -> Result<()> {
    let trash = trash_root_id();

    for (entry, record) in page {
        work::check(stop)?;
        let mut frame_saved = false;
        for (op_idx, op) in record.ops.iter().enumerate() {
            let outcome = match fmt::apply_op(mem, entry.seq, op) {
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
                    let Some(cur) = fmt::NodeStore::get(mem, &id).ok().flatten() else {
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
                    let in_trash = is_mem_in_trash(mem, &id, &trash);
                    if in_trash {
                        let trashed_at = if record.created_at_ms > 0 {
                            record.created_at_ms
                        } else {
                            cur.mtime_ms
                        };
                        tx.prepare_cached(
                            "INSERT OR REPLACE INTO backfill_trash_meta(node, trashed_seq, trashed_at_ms)
                             VALUES(?1, ?2, ?3)",
                        )?
                        .execute(params![id, entry.seq, trashed_at])?;
                    } else {
                        tx.prepare_cached("DELETE FROM backfill_trash_meta WHERE node=?")?
                            .execute([id])?;
                    }
                    let eff_parent = bucket_origins
                        .get(&cur.parent_id)
                        .copied()
                        .unwrap_or(if cur.parent_id == trash {
                            ROOT_ID
                        } else {
                            cur.parent_id
                        });

                    if cur.kind == fmt::NodeKind::File {
                        let Some(file) = cur.file.as_ref().or(put.file.as_ref()) else {
                            continue;
                        };
                        if !frame_saved {
                            tx.prepare_cached(
                                "INSERT OR REPLACE INTO backfill_version_frames(seq, rid, payload) VALUES(?1,?2,?3)",
                            )?
                            .execute(params![entry.seq, entry.record_id, entry.payload])?;
                            frame_saved = true;
                        }
                        let has_thumb = i32::from(file.thumb.is_some());
                        let latest: Option<(u64, Option<Vec<u8>>, Id, String)> = tx
                            .prepare_cached(
                                "SELECT ver_seq, content_hash, parent, name FROM backfill_node_versions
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
                                "UPDATE backfill_node_versions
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
                            record_version_blobs_into(
                                tx,
                                "backfill_version_blobs",
                                &id,
                                ver_seq,
                                file,
                            )?;
                        } else {
                            tx.prepare_cached(
                                "INSERT OR REPLACE INTO backfill_node_versions(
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
                            record_version_blobs_into(
                                tx,
                                "backfill_version_blobs",
                                &id,
                                entry.seq,
                                file,
                            )?;
                            tx.prepare_cached(
                                "DELETE FROM backfill_node_versions WHERE node=?1 AND ver_seq NOT IN (
                                    SELECT ver_seq FROM backfill_node_versions WHERE node=?1
                                    ORDER BY ver_seq DESC LIMIT ?2
                                 )",
                            )?
                            .execute(params![id, MAX_VERSION_HISTORY_LIMIT])?;
                        }
                        tx.prepare_cached("DELETE FROM backfill_deleted_meta WHERE node=?")?
                            .execute([id])?;
                    } else if cur.kind == fmt::NodeKind::Dir {
                        let prev: Option<(Id, String)> = tx
                            .prepare_cached(
                                "SELECT parent, name FROM backfill_node_versions
                                 WHERE node=? ORDER BY ver_seq DESC LIMIT 1",
                            )?
                            .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
                            .optional()?;
                        let (keep_parent, keep_name) = match (in_trash, prev) {
                            (true, Some((p, n))) => (p, n),
                            _ => (eff_parent, cur.name),
                        };
                        tx.prepare_cached("DELETE FROM backfill_node_versions WHERE node=?")?
                            .execute([id])?;
                        tx.prepare_cached(
                            "INSERT INTO backfill_node_versions(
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
                        tx.prepare_cached("DELETE FROM backfill_deleted_meta WHERE node=?")?
                            .execute([id])?;
                    }
                }
                (Some(Kind::Remove(_)), fmt::index::OpOutcome::Removed { id })
                    if id != ROOT_ID && id != trash && !bucket_origins.contains_key(&id) =>
                {
                    tx.prepare_cached(
                        "INSERT OR REPLACE INTO backfill_deleted_meta(node, deleted_seq, deleted_at_ms, device_name)
                         VALUES(?1, ?2, ?3, ?4)",
                    )?
                    .execute(params![
                        id,
                        entry.seq,
                        record.created_at_ms,
                        record.device_name,
                    ])?;
                    tx.prepare_cached("DELETE FROM backfill_trash_meta WHERE node=?")?
                        .execute([id])?;
                }
                _ => {}
            }
        }
    }
    prune_orphan_frames_in(
        tx,
        "backfill_version_frames",
        "backfill_node_versions",
        "backfill_version_blobs",
    )?;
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
        if *dest_parent == ROOT_ID && candidate == TRASH_DIR_NAME {
            return Ok(true);
        }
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
        if !removed && is_in_active_trash_tree(db, id)? {
            Ok(NodeLifecycle::Trashed)
        } else {
            Ok(NodeLifecycle::Purged)
        }
    } else if is_in_active_trash_tree(db, id)? {
        Ok(NodeLifecycle::Trashed)
    } else {
        Ok(NodeLifecycle::Live)
    }
}

/// Verify that all encrypted content chunks (and optional thumbnail blob) referenced by `file`
/// still exist on the remote server before restoring `file` as a live Head manifest.
fn ensure_file_blobs_present(vault: &Vault, request: &Request, file: &FileInfo) -> Result<()> {
    let mut unique: HashSet<fmt::Hash> = HashSet::new();
    for chunk in file.chunk_ids.as_chunks::<32>().0 {
        unique.insert(*chunk);
    }
    if let Some(thumb) = &file.thumb
        && let Ok(blob_id) = fmt::Hash::try_from(thumb.blob_id.as_slice())
    {
        unique.insert(blob_id);
    }
    if unique.is_empty() {
        return Ok(());
    }
    let ids: Vec<fmt::Hash> = unique.into_iter().collect();
    for batch in ids.chunks(ssync_net::MAX_MISSING_IDS) {
        let check = || vault.resume(request).map(drop);
        match vault.remote_read(check, || request.remote.missing_blobs(batch))? {
            Ok(missing) => {
                if !missing.is_empty() {
                    return Err(SsyncError::NotFound);
                }
            }
            Err(ssync_net::RemoteError::NotFound) => {
                for id in batch {
                    if !vault.remote_read(check, || request.remote.has_blob(id))?? {
                        return Err(SsyncError::NotFound);
                    }
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Find the nearest removed ancestor's `(seq, deleted_at_ms, device_name)` for a node that became
/// hidden (`removed = 0, visible = 0`) because an ancestor directory was removed directly.
#[allow(clippy::type_complexity)]
fn nearest_removed_ancestor_meta(
    db: &Connection,
    mut parent: Id,
) -> Result<Option<(u64, Option<i64>, Option<String>)>> {
    let trash = trash_root_id();
    let mut seen = HashSet::new();
    let mut stmt = db.prepare_cached(
        "SELECT n.parent, n.removed, n.seq, d.deleted_at_ms, d.device_name
         FROM nodes n
         LEFT JOIN deleted_meta d ON d.node = n.id
         WHERE n.id = ?1",
    )?;
    while parent != ROOT_ID && parent != trash && seen.insert(parent) {
        let Some((next_parent, removed, seq, deleted_at, device)): Option<(
            Id,
            bool,
            u64,
            Option<i64>,
            Option<String>,
        )> = stmt
            .query_row([parent], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .optional()?
        else {
            break;
        };
        if removed {
            return Ok(Some((seq, deleted_at, device)));
        }
        parent = next_parent;
    }
    Ok(None)
}

fn check_file_writer_limits(p: &mutations::Plan<'_>, file: &FileInfo) -> Result<()> {
    if file.uses_v2_envelope() {
        if p.framed.is_none() {
            p.needs_capability.set(true);
        }
        file.check_writer_limits(Some(p.framed.unwrap_or(true)))
    } else {
        file.check_writer_limits(None)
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

                        let is_v2 = src.file.as_ref().is_some_and(FileInfo::uses_v2_envelope);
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
            let has_trash_meta: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='trash_meta')",
                [],
                |r| r.get(0),
            )?;
            let sql = if has_trash_meta {
                format!(
                    "SELECT {}, n.seq, b.name, tm.trashed_seq, tm.trashed_at_ms FROM nodes n
                     JOIN nodes b ON n.parent = b.id
                     LEFT JOIN trash_meta tm ON tm.node = n.id
                     WHERE b.parent = ?1 AND b.visible = 1 AND b.kind = 1 AND n.visible = 1
                     ORDER BY n.seq DESC, n.display ASC, n.id ASC
                     LIMIT ?2 OFFSET ?3",
                    browse::FIELDS
                )
            } else {
                format!(
                    "SELECT {}, n.seq, b.name, NULL, NULL FROM nodes n
                     JOIN nodes b ON n.parent = b.id
                     WHERE b.parent = ?1 AND b.visible = 1 AND b.kind = 1 AND n.visible = 1
                     ORDER BY n.seq DESC, n.display ASC, n.id ASC
                     LIMIT ?2 OFFSET ?3",
                    browse::FIELDS
                )
            };
            let mut stmt = db.prepare_cached(&sql)?;
            let mut rows = stmt.query(params![trash, limit, offset])?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                work::check(stop)?;
                let node = browse::decode_node(r)?;
                let trashed_seq: u64 = r.get(16)?;
                let bucket_name: String = r.get(17)?;
                let meta_seq: Option<u64> = r.get(18)?;
                let meta_at_ms: Option<i64> = r.get(19)?;
                let trashed_at_ms = match (meta_seq, meta_at_ms) {
                    (Some(s), Some(ts)) if s == trashed_seq && ts > 0 => ts,
                    _ => node.mtime_ms,
                };
                let mut orig_parent = ROOT_ID;
                if bucket_name.len() == 32
                    && !bucket_name.bytes().any(|b| b.is_ascii_uppercase())
                {
                    let _ = hex::decode_to_slice(&bucket_name, &mut orig_parent);
                }
                let orig_path = format_parent_path(db, orig_parent)?;
                out.push(TrashItem {
                    trashed_at_ms,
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
        self.sync_request(&request)?;
    let trash = trash_root_id();

        let file_sources: Vec<(Id, u64, usize)> = self.query_for(&request, |db, _| {
            let mut out = Vec::new();
            for &id in &ids {
                let row = db
                    .query_row(
                        "SELECT parent, kind, src, op, visible FROM nodes WHERE id=?",
                        [id],
                        |r| {
                            Ok((
                                r.get::<_, Id>(0)?,
                                r.get::<_, i32>(1)?,
                                r.get::<_, Option<u64>>(2)?,
                                r.get::<_, Option<usize>>(3)?,
                                r.get::<_, bool>(4)?,
                            ))
                        },
                    )
                    .optional()?;
                let Some((bucket_id, kind_raw, src, op, true)) = row else {
                    return Err(SsyncError::NotFound);
                };
                if id == trash || bucket_id == trash || !is_in_active_trash_tree(db, &id)? {
                    return Err(SsyncError::InvalidArgument(
                        "node is not a restorable trash item".into(),
                    ));
                }
                if kind_raw == 2 {
                    let (s_seq, s_op) = src
                        .zip(op)
                        .ok_or_else(|| index::corrupt("missing trashed file source"))?;
                    out.push((id, s_seq, s_op));
                }
            }
            Ok(out)
        })?;

        let mut preloaded_files: HashMap<Id, FileInfo> = HashMap::with_capacity(file_sources.len());
        for (id, s_seq, s_op) in file_sources {
            let f = load_version_file_info(self, &request, s_seq, s_op)?;
            ensure_file_blobs_present(self, &request, &f)?;
            preloaded_files.insert(id, f);
        }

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
                        if id == trash
                            || bucket_id == trash
                            || !is_in_active_trash_tree(p.db, &id)?
                        {
                            return Err(SsyncError::InvalidArgument(
                                "node is not a restorable trash item".into(),
                            ));
                        }
                        let orig_parent = logical_parent_id(p.db, &id, &bucket_id)?;
                        let dest_parent = resolve_live_restore_parent(p.db, &orig_parent)?;
                        let taken = reserved_names.entry(dest_parent).or_default();
                        let dest_name = unique_live_name(p.db, &dest_parent, &id, &name, taken)?;

                        let file = if kind_raw == 2 {
                            let f = if let Some(cached) = preloaded_files.get(&id) {
                                cached.clone()
                            } else {
                                let (s_seq, s_op) = src
                                    .zip(op)
                                    .ok_or_else(|| index::corrupt("missing trashed file source"))?;
                                load_file_info_in_tx(p.db, p.keys, &p.frames, s_seq, s_op)?
                            };
                            check_file_writer_limits(p, &f)?;
                            Some(f)
                        } else {
                            None
                        };
                        let is_v2 = file.as_ref().is_some_and(FileInfo::uses_v2_envelope);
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

    /// Count permanently deleted / Empty-Trashed nodes (`removed = 1` or hidden under a removed
    /// directory), optionally scoped to an original parent directory.
    pub fn deleted_node_count(&self, parent_id: Option<String>) -> Result<u64> {
        let request = self.unlocked()?.request()?;
        let filter_parent = parent_id.as_deref().map(browse::parse).transpose()?;
    let trash = trash_root_id();
        self.query_for(&request, |db, stop| {
            let mut stmt = db.prepare_cached(
                "SELECT id, parent, removed FROM nodes WHERE (removed = 1 OR visible = 0) AND id != ?1",
            )?;
            let mut rows = stmt.query([trash])?;
            let mut count = 0u64;
            while let Some(r) = rows.next()? {
                work::check(stop)?;
                let id: Id = r.get(0)?;
                let raw_parent: Id = r.get(1)?;
                let removed: bool = r.get(2)?;
                if raw_parent == trash || is_trash_internal_dir(db, &id)? {
                    continue;
                }
                if !removed && is_in_active_trash_tree(db, &id)? {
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

    /// List permanently deleted / Empty-Trashed nodes (`removed = 1` or hidden under a removed
    /// directory) so their versions can be viewed and restored back to Head.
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
                "SELECT n.id, n.parent, n.name, n.folded, n.kind, n.size, n.mtime, n.seq, n.removed,
                        d.deleted_at_ms, d.device_name,
                        (SELECT count(*) FROM node_versions v WHERE v.node = n.id)
                 FROM nodes n
                 LEFT JOIN deleted_meta d ON d.node = n.id
                 WHERE (n.removed = 1 OR n.visible = 0) AND n.id != ?1
                 ORDER BY n.seq DESC, n.name ASC, n.id ASC",
            )?;
            let mut rows = stmt.query([trash])?;
            let mut skip = offset;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                work::check(stop)?;
                let id: Id = r.get(0)?;
                let raw_parent: Id = r.get(1)?;
                let removed: bool = r.get(8)?;
                if raw_parent == trash || is_trash_internal_dir(db, &id)? {
                    continue;
                }
                if !removed && is_in_active_trash_tree(db, &id)? {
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
                let node_seq: u64 = r.get(7)?;
                let own_deleted_at: Option<i64> = r.get(9)?;
                let own_device: Option<String> = r.get(10)?;
                let raw_ver_count: u32 = r.get(11)?;
                let (deleted_seq, deleted_at_ms, device_name) = if removed {
                    (node_seq, own_deleted_at, own_device)
                } else if let Some((anc_seq, anc_at, anc_dev)) =
                    nearest_removed_ancestor_meta(db, raw_parent)?
                {
                    (
                        anc_seq.max(node_seq),
                        own_deleted_at.or(anc_at),
                        own_device.or(anc_dev),
                    )
                } else {
                    (node_seq, own_deleted_at, own_device)
                };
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
        let (
            node_kind,
            resolved_src,
            ver_mtime,
            ver_name,
            ver_parent,
            root_was_removed,
            root_last_put_seq,
            root_deleted_seq,
            root_deleted_at_ms,
        ) = self.query_for(&request, |db, _| {
            if is_trash_internal_dir(db, &node_id)? {
                return Err(SsyncError::NotFound);
            }
            let cur = db
                .prepare_cached(
                    "SELECT n.parent, n.name, n.kind, n.mtime, n.src, n.op, n.removed, n.seq,
                            d.deleted_at_ms,
                            COALESCE((SELECT MAX(ver_seq) FROM node_versions WHERE node = n.id), 0)
                     FROM nodes n
                     LEFT JOIN deleted_meta d ON d.node = n.id
                     WHERE n.id = ?1",
                )?
                .query_row([node_id], |r| {
                    Ok((
                        r.get::<_, Id>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i32>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, Option<u64>>(4)?,
                        r.get::<_, Option<u32>>(5)?,
                        r.get::<_, bool>(6)?,
                        r.get::<_, u64>(7)?,
                        r.get::<_, Option<i64>>(8)?,
                        r.get::<_, u64>(9)?,
                    ))
                })
                .optional()?;
            let Some((
                cur_parent,
                cur_name,
                kind_raw,
                cur_mtime,
                cur_src,
                cur_op,
                cur_removed,
                cur_seq,
                cur_deleted_at_ms,
                last_put_seq,
            )) = cur
            else {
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
                Ok((
                    kind,
                    Some((s_seq, s_op as usize)),
                    v_mtime,
                    v_name,
                    v_par,
                    cur_removed,
                    last_put_seq,
                    cur_seq,
                    cur_deleted_at_ms,
                ))
            } else if kind == NodeKind::Dir {
                let eff = logical_parent_id(db, &node_id, &cur_parent)?;
                Ok((
                    kind,
                    None,
                    cur_mtime,
                    cur_name,
                    eff,
                    cur_removed,
                    last_put_seq,
                    cur_seq,
                    cur_deleted_at_ms,
                ))
            } else if let Some((s_seq, s_op)) = cur_src.zip(cur_op)
                && s_seq == version_seq
            {
                let eff = logical_parent_id(db, &node_id, &cur_parent)?;
                Ok((
                    kind,
                    Some((s_seq, s_op as usize)),
                    cur_mtime,
                    cur_name,
                    eff,
                    cur_removed,
                    last_put_seq,
                    cur_seq,
                    cur_deleted_at_ms,
                ))
            } else {
                Err(SsyncError::NotFound)
            }
        })?;

        let target_file = if node_kind == NodeKind::File {
            let (s_seq, s_op) =
                resolved_src.ok_or_else(|| index::corrupt("missing version source"))?;
            let file = load_version_file_info(self, &request, s_seq, s_op)?;
            ensure_file_blobs_present(self, &request, &file)?;
            Some(file)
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
                let mut reserved_by_parent: HashMap<Id, HashSet<String>> = HashMap::new();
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
                        // If desired_parent or its ancestors were also purged, revive them in
                        // top-down order so the node lands at its original path.
                        let revived_parent = revive_purged_ancestors(
                            p,
                            desired_parent,
                            &mut ops,
                            &mut reserved_by_parent,
                        )?;
                        let desired_name = if !is_in_trash_tree(p.db, &cur_parent)? {
                            cur_name.as_str()
                        } else {
                            ver_name.as_str()
                        };
                        let taken = reserved_by_parent.entry(revived_parent).or_default();
                        let safe_name = unique_live_name(
                            p.db,
                            &revived_parent,
                            &node_id,
                            desired_name,
                            taken,
                        )?;
                        taken.insert(safe_name.clone());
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

        // Only when restoring a purged directory (`root_was_removed`), revive descendants that
        // belonged to the directory's purge cohort and still have intact server blobs.
        if node_kind == NodeKind::Dir && root_was_removed {
            self.revive_purged_descendants(
                &request,
                node_id,
                root_last_put_seq,
                root_deleted_seq,
                root_deleted_at_ms,
            )?;
        }

        self.result_node(&request, node_id)
    }

    fn revive_purged_descendants(
        &self,
        request: &Request,
        root_dir: Id,
        root_last_put_seq: u64,
        root_deleted_seq: u64,
        root_deleted_at_ms: Option<i64>,
    ) -> Result<()> {
        #[allow(clippy::type_complexity)]
        let candidates: Vec<(Id, i32, Option<(u64, usize)>)> =
            self.query_for(request, |db, stop| {
                let mut queue = VecDeque::from([root_dir]);
                let mut seen = HashSet::from([root_dir]);
                let mut out = Vec::new();
                let mut stmt = db.prepare_cached(
                    "SELECT n.id, n.kind, n.name, n.seq, n.src, n.op, d.deleted_at_ms
                     FROM nodes n
                     LEFT JOIN deleted_meta d ON d.node = n.id
                     WHERE n.parent = ?1 AND n.removed = 1
                     ORDER BY n.kind ASC, n.id ASC",
                )?;
                let mut superseded_stmt = db.prepare_cached(
                    "SELECT EXISTS(
                         SELECT 1 FROM nodes s
                         WHERE s.parent = ?1 AND s.name = ?2 AND s.id != ?3 AND s.seq > ?4
                     )",
                )?;
                while let Some(dir) = queue.pop_front() {
                    work::check(stop)?;
                    #[allow(clippy::type_complexity)]
                    let children: Vec<(
                        Id,
                        i32,
                        String,
                        u64,
                        Option<u64>,
                        Option<usize>,
                        Option<i64>,
                    )> = stmt
                        .query_map([dir], |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                                r.get(5)?,
                                r.get(6)?,
                            ))
                        })?
                        .collect::<rusqlite::Result<_>>()?;
                    for (cid, ckind, cname, cseq, csrc, cop, c_deleted_at) in children {
                        if cid == trash_root_id() || !seen.insert(cid) {
                            continue;
                        }
                        // Exclude children purged before the directory's last Put (e.g. deleted
                        // prior to moving the directory into Trash) or after the directory's purge.
                        if cseq < root_last_put_seq || cseq > root_deleted_seq {
                            continue;
                        }
                        // Exclude children purged more than 60s before the directory itself.
                        if cseq < root_deleted_seq
                            && let (Some(r_ms), Some(c_ms)) = (root_deleted_at_ms, c_deleted_at)
                            && r_ms > 0
                            && c_ms > 0
                            && r_ms.saturating_sub(c_ms) > 60_000
                        {
                            continue;
                        }
                        // Exclude an older deleted file that was already superseded by a newer
                        // same-named sibling before the directory was purged.
                        if cseq < root_deleted_seq {
                            let superseded: bool = superseded_stmt.query_row(
                                params![dir, cname, cid, cseq],
                                |r| r.get(0),
                            )?;
                            if superseded {
                                continue;
                            }
                        }
                        let file_src = if ckind == 2 { csrc.zip(cop) } else { None };
                        if ckind == 2 && file_src.is_none() {
                            continue;
                        }
                        out.push((cid, ckind, file_src));
                        if ckind == 1 {
                            queue.push_back(cid);
                        }
                    }
                }
                Ok(out)
            })?;
        if candidates.is_empty() {
            return Ok(());
        }

        // Preload file manifests (from local cache or remote log) and confirm all referenced
        // blobs still exist on the server before reviving them into the live tree.
        let mut verified_files: HashMap<Id, FileInfo> = HashMap::new();
        let mut descendants: Vec<Id> = Vec::with_capacity(candidates.len());
        for (cid, ckind, file_src) in candidates {
            if ckind == 2 {
                let Some((s_seq, s_op)) = file_src else {
                    continue;
                };
                let file = match load_version_file_info(self, request, s_seq, s_op) {
                    Ok(f) => f,
                    Err(SsyncError::NotFound) => continue,
                    Err(e) => return Err(e),
                };
                match ensure_file_blobs_present(self, request, &file) {
                    Ok(()) => {
                        verified_files.insert(cid, file);
                        descendants.push(cid);
                    }
                    Err(SsyncError::NotFound) => continue,
                    Err(e) => return Err(e),
                }
            } else {
                descendants.push(cid);
            }
        }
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
                    let mut reserved_names: HashMap<Id, HashSet<String>> = HashMap::new();
                    let mut revived_dirs_in_batch: HashSet<Id> = HashSet::new();

                    for &cid in &descendants[start..] {
                        work::check(p.stop)?;
                        let row = p
                            .db
                            .query_row(
                                "SELECT parent, name, kind, mtime, seq, removed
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
                                    ))
                                },
                            )
                            .optional()?;
                        let Some((parent, name, kind_raw, mtime, seq, true)) = row else {
                            consumed += 1;
                            continue;
                        };
                        let parent_live = revived_dirs_in_batch.contains(&parent)
                            || p.db.query_row(
                                "SELECT EXISTS(SELECT 1 FROM nodes WHERE id=? AND kind=1 AND removed=0 AND visible=1)",
                                [parent],
                                |r| r.get::<_, bool>(0),
                            )?;
                        if !parent_live {
                            consumed += 1;
                            continue;
                        }
                        let file = if kind_raw == 2 {
                            let Some(f) = verified_files.get(&cid).cloned() else {
                                consumed += 1;
                                continue;
                            };
                            check_file_writer_limits(p, &f)?;
                            Some(f)
                        } else {
                            None
                        };
                        let taken = reserved_names.entry(parent).or_default();
                        let safe_name = unique_live_name(p.db, &parent, &cid, &name, taken)?;
                        let is_v2 = file.as_ref().is_some_and(FileInfo::uses_v2_envelope);
                        let put_op = Op::put(PutNode {
                            id: cid.to_vec(),
                            parent_id: parent.to_vec(),
                            name: safe_name.clone(),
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
                        taken.insert(safe_name);
                        if kind_raw == 1 {
                            revived_dirs_in_batch.insert(cid);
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
    reserved_by_parent: &mut HashMap<Id, HashSet<String>>,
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
        if !removed && is_in_active_trash_tree(p.db, &cursor)? {
            // Ancestor is currently inside active Trash; do not implicitly untrash it.
            return Ok(ROOT_ID);
        }
        if visible && !is_in_trash_tree(p.db, &cursor)? {
            break;
        }
        let eff_parent = logical_parent_id(p.db, &cursor, &raw_parent)?;
        chain.push((cursor, eff_parent, name, mtime, seq));
        cursor = eff_parent;
    }
    chain.reverse();
    let mut active_parent = cursor;
    for (dir_id, _, name, mtime, seq) in chain {
        let taken = reserved_by_parent.entry(active_parent).or_default();
        let safe_name = unique_live_name(p.db, &active_parent, &dir_id, &name, taken)?;
        taken.insert(safe_name.clone());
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

    #[test]
    fn reserved_trash_dir_name_is_rejected_at_root_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().display().to_string();
        let remote = MemoryRemote::new();
        let v = Vault::open_with_remote(path.clone(), path, Box::new(remote)).unwrap();
        v.create_vault("memory".into(), "token".into(), "Mac".into(), "pw".into())
            .unwrap();

        assert!(matches!(
            v.create_folder(ROOT.into(), TRASH_DIR_NAME.into()),
            Err(SsyncError::InvalidArgument(_))
        ));
        assert!(matches!(
            v.upload_stream(
                UploadRequest {
                    parent_id: ROOT.into(),
                    name: TRASH_DIR_NAME.into(),
                    mime: "text/plain".into(),
                    size: 2,
                    mtime_ms: 1000,
                    taken_at_ms: 0,
                    width: 0,
                    height: 0,
                    duration_ms: 0,
                    thumb: None,
                    conflict_policy: ConflictPolicy::Overwrite,
                },
                &MemSource(b"hi".to_vec()),
                &NoProgress,
                &CancelToken::new(),
            ),
            Err(SsyncError::InvalidArgument(_))
        ));

        let sub = v.create_folder(ROOT.into(), "Sub".into()).unwrap();
        assert!(matches!(
            v.rename_node(sub.id.clone(), TRASH_DIR_NAME.into()),
            Err(SsyncError::InvalidArgument(_))
        ));

        // Inside a non-root folder, `.ssync-trash` is permitted, but moving it to root is rejected.
        let nested = v.create_folder(sub.id, TRASH_DIR_NAME.into()).unwrap();
        assert!(matches!(
            v.move_nodes(vec![nested.id], ROOT.into()),
            Err(SsyncError::InvalidArgument(_))
        ));
    }

    #[test]
    fn gc_declares_retained_version_blobs_and_restore_rejects_missing_server_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().display().to_string();
        let remote = MemoryRemote::new();
        remote.set_storage_features(Some(ssync_net::StorageFeatures {
            checkpoint: true,
            max_checkpoint_bytes: Some(16 * 1024 * 1024),
            gc: Some(ssync_net::GcMode::Plan),
        }));
        let v = Vault::open_with_remote(path.clone(), path, Box::new(remote.clone())).unwrap();
        v.create_vault("memory".into(), "token".into(), "Mac".into(), "pw".into())
            .unwrap();

        let n1 = upload(&v, ROOT, "notes.txt", b"first revision", 1000);
        let v1_blobs = remote.blob_ids();
        assert_eq!(v1_blobs.len(), 1);
        let v1_blob = v1_blobs[0];

        let _ = upload(&v, ROOT, "notes.txt", b"second revision", 2000);
        let _ = upload(&v, ROOT, "notes.txt", b"third revision", 3000);
        assert_eq!(remote.blob_ids().len(), 3);

        // GC live preview & declaration must cover all 3 retained versions' blobs, not only Head.
        let preview = v.gc_live_preview().unwrap();
        assert_eq!(preview.live_ids, 3);
        let crate::GcInspection::Done(report) = v.gc_declare().unwrap() else {
            panic!("expected GcInspection::Done");
        };
        assert_eq!(report.declared_ids, 3);
        assert_eq!(report.candidate_count, 0);

        let versions = v.list_node_versions(n1.id.clone()).unwrap();
        assert_eq!(versions.len(), 3);
        let v1_seq = versions[2].version_seq;
        let v2_seq = versions[1].version_seq;

        // Simulate v1's blob missing on the server (e.g. swept earlier): restore_node_version
        // must fail cleanly with NotFound and leave current Head ("third revision") intact.
        remote.remove_blob(&v1_blob);
        assert!(matches!(
            v.restore_node_version(n1.id.clone(), v1_seq),
            Err(SsyncError::NotFound)
        ));
        assert_eq!(v.read_file(n1.id.clone(), 0, 1024).unwrap(), b"third revision");

        // Version 2 still has its server blob and restores cleanly.
        let restored = v.restore_node_version(n1.id.clone(), v2_seq).unwrap();
        assert_eq!(restored.id, n1.id);
        assert_eq!(v.read_file(n1.id, 0, 1024).unwrap(), b"second revision");
    }

    #[test]
    fn trash_records_trashed_timestamp_and_failed_trash_preserves_pins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().display().to_string();
        let remote = MemoryRemote::new();
        let v = Vault::open_with_remote(path.clone(), path, Box::new(remote.clone())).unwrap();
        v.create_vault("memory".into(), "token".into(), "Mac".into(), "pw".into())
            .unwrap();

        let old_mtime = 123_456i64;
        let f = upload(&v, ROOT, "pinned.txt", b"important", old_mtime);
        v.set_pinned(f.id.clone(), true).unwrap();
        assert_eq!(v.pin_count().unwrap(), 1);

        // Force remote failure during trash_nodes: local pin must remain intact!
        remote.fail_after(0, 10, ssync_net::RemoteError::Network("offline".into()));
        assert!(v.trash_nodes(vec![f.id.clone()]).is_err());
        remote.fail_after(0, 0, ssync_net::RemoteError::Network("clear".into()));
        assert_eq!(v.pin_count().unwrap(), 1);

        // Now trash succeeds: pin is cleared atomically and trashed_at_ms reflects wall-clock trash time.
        let before_ms = now_ms();
        assert_eq!(v.trash_nodes(vec![f.id.clone()]).unwrap(), 1);
        assert_eq!(v.pin_count().unwrap(), 0);
        let items = v.list_trash(0, 10).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].node.mtime_ms, old_mtime);
        assert!(
            items[0].trashed_at_ms >= before_ms.saturating_sub(1_000),
            "expected trashed_at_ms ({}) >= {before_ms}, not old mtime {old_mtime}",
            items[0].trashed_at_ms
        );
    }

    #[test]
    fn directory_revival_cohort_and_direct_delete_hidden_descendants() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().display().to_string();
        let remote = MemoryRemote::new();
        let v = Vault::open_with_remote(path.clone(), path, Box::new(remote)).unwrap();
        v.create_vault("memory".into(), "token".into(), "Mac".into(), "pw".into())
            .unwrap();

        // Part A: Folder moved to Trash after `early_purged.txt` was already permanently deleted.
        let proj = v.create_folder(ROOT.into(), "Project".into()).unwrap();
        let early = upload(&v, &proj.id, "early_purged.txt", b"do not resurrect", 1000);
        let keep = upload(&v, &proj.id, "keep.txt", b"restore me", 2000);
        v.delete_nodes(vec![early.id.clone()]).unwrap();

        v.trash_nodes(vec![proj.id.clone()]).unwrap();
        v.empty_trash().unwrap();

        let proj_versions = v.list_node_versions(proj.id.clone()).unwrap();
        v.restore_node_version(proj.id.clone(), proj_versions[0].version_seq)
            .unwrap();
        let children = v
            .list_children(proj.id.clone(), SortKey::Name, false, 0, 50)
            .unwrap();
        let child_names: Vec<&str> = children.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(child_names, vec!["keep.txt"]);
        assert_eq!(v.read_file(keep.id, 0, 1024).unwrap(), b"restore me");

        // Part B: Direct `delete_nodes` on a folder containing `nested.txt` (child stays removed=0, visible=0).
        let direct_dir = v.create_folder(ROOT.into(), "DirectRemoved".into()).unwrap();
        let nested = upload(&v, &direct_dir.id, "nested.txt", b"nested payload", 3000);
        v.delete_nodes(vec![direct_dir.id.clone()]).unwrap();

        let deleted_under_dir = v
            .list_deleted_nodes(Some(direct_dir.id.clone()), None, 0, 50)
            .unwrap();
        assert_eq!(deleted_under_dir.len(), 1);
        assert_eq!(deleted_under_dir[0].id, nested.id);
        assert_eq!(
            v.deleted_node_count(Some(direct_dir.id.clone())).unwrap(),
            1
        );

        let nested_versions = v.list_node_versions(nested.id.clone()).unwrap();
        let revived_nested = v
            .restore_node_version(nested.id.clone(), nested_versions[0].version_seq)
            .unwrap();
        assert_eq!(revived_nested.parent_id, direct_dir.id);
        assert_eq!(v.read_file(nested.id, 0, 1024).unwrap(), b"nested payload");
    }

    #[test]
    fn checkpoint_bootstrap_restores_trash_and_backfills_history_cleanly() {
        let dir_a = tempfile::tempdir().unwrap();
        let path_a = dir_a.path().display().to_string();
        let remote = MemoryRemote::new();
        remote.set_storage_features(Some(ssync_net::StorageFeatures {
            checkpoint: true,
            max_checkpoint_bytes: Some(16 * 1024 * 1024),
            gc: Some(ssync_net::GcMode::Plan),
        }));
        let va = Vault::open_with_remote(path_a.clone(), path_a, Box::new(remote.clone())).unwrap();
        let rk = va
            .create_vault("memory".into(), "token".into(), "Mac".into(), "pw".into())
            .unwrap();

        let mut doc = None;
        for i in 1..=4 {
            doc = Some(upload(
                &va,
                ROOT,
                "history.txt",
                format!("rev-{i}").as_bytes(),
                i * 1000,
            ));
        }
        let doc = doc.unwrap();
        let trashed_file = upload(&va, ROOT, "in_trash.txt", b"trashed before ckpt", 5000);
        va.trash_nodes(vec![trashed_file.id.clone()]).unwrap();

        // Publish checkpoint on Device A.
        assert!(matches!(
            va.publish_checkpoint().unwrap(),
            crate::PublishOutcome::Published { .. }
        ));

        // Device B bootstraps from checkpoint (`seen.payload` is NULL for pre-checkpoint records).
        let dir_b = tempfile::tempdir().unwrap();
        let path_b = dir_b.path().display().to_string();
        let vb = Vault::open_with_remote(path_b.clone(), path_b, Box::new(remote)).unwrap();
        vb.configure("memory".into(), "token".into(), "iPad".into())
            .unwrap();
        vb.unlock_with_recovery_key(rk).unwrap();
        vb.set_checkpoint_trust(true);
        vb.sync_now().unwrap();

        // Restoring the pre-checkpoint trashed file fetches its historical frame seamlessly.
        let restored = vb.restore_trash_nodes(vec![trashed_file.id.clone()]).unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(
            vb.read_file(trashed_file.id, 0, 1024).unwrap(),
            b"trashed before ckpt"
        );

        // Listing versions backfills all 4 revisions page-by-page via staging tables.
        let versions = vb.list_node_versions(doc.id.clone()).unwrap();
        assert_eq!(versions.len(), 4);
        assert_eq!(
            vb.read_node_version_range(doc.id, versions[3].version_seq, 0, 1024)
                .unwrap(),
            b"rev-1"
        );
    }
}
