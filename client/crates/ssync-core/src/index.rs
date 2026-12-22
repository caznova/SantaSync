mod batch;

use crate::{Result, SsyncError, SyncResult, Vault};
use caseless::Caseless;
use rusqlite::{Connection, OptionalExtension, params};
use ssync_format::{
    self as fmt, Id, LogKey, LogRecord, Node, NodeKind, NodeStore, ROOT_ID,
    index::{ApplyError, CounterCheck, OpOutcome},
    record::{FileInfo, op::Kind},
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
};
use unicode_normalization::UnicodeNormalization;

pub(super) fn fold(name: &str) -> String {
    name.nfc().default_case_fold().nfc().collect()
}
pub(super) fn corrupt(msg: &str) -> SsyncError {
    SsyncError::Corrupt(msg.into())
}
pub(super) fn record_file(record: &LogRecord, op: usize) -> Result<&FileInfo> {
    match record.ops.get(op).and_then(|o| o.kind.as_ref()) {
        Some(Kind::Put(p)) => p
            .file
            .as_ref()
            .ok_or_else(|| corrupt("source op has no file")),
        _ => Err(corrupt("invalid file source op")),
    }
}
/// File keys stay in authenticated source frames. A conflict copy can point to the original
/// file op regardless of what later happens to its original node. Never persist a decoded key.
#[derive(Default)]
pub(super) struct Sources(RefCell<Option<(u64, LogRecord)>>);
impl Sources {
    pub(super) fn file(
        &self,
        db: &Connection,
        key: &LogKey,
        vault: &Id,
        seq: u64,
        op: usize,
    ) -> Result<FileInfo> {
        let mut last = self.0.borrow_mut();
        if last.as_ref().is_none_or(|(s, _)| *s != seq) {
            let (rid, bytes): (Id, Vec<u8>) = db
                .prepare_cached("SELECT rid,payload FROM seen WHERE seq=?")?
                .query_row([seq], |r| Ok((r.get(0)?, r.get(1)?)))?;
            *last = Some((seq, fmt::open_record(key, vault, &rid, &bytes)?));
        }
        let (_, record) = last
            .as_ref()
            .ok_or_else(|| corrupt("missing source record"))?;
        Ok(record_file(record, op)?.clone())
    }
}
pub(super) fn explicit(db: &Connection, id: &Id) -> Result<bool> {
    Ok(db
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM pins WHERE id=?)")?
        .query_row([id], |r| r.get(0))?)
}
pub(super) fn flags(db: &Connection, id: &Id) -> Result<(bool, bool)> {
    if *id == ROOT_ID {
        return Ok((true, explicit(db, id)?));
    }
    let (visible, covered): (bool, bool) = db
        .prepare_cached("SELECT visible,covered FROM nodes WHERE id=?")?
        .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    if *id == crate::history::trash_root_id() {
        return Ok((visible, false));
    }
    Ok((visible, covered))
}
/// Only moves, remove/restore and pin changes on existing folders can affect descendants.
/// The normal append path computes flags just for the new node. Keep protection even when a
/// removed ancestor hides a pinned file (removing/restoring metadata must not evict its bytes).
pub(super) fn cascade(db: &Connection, parent: &Id, visible: bool, covered: bool) -> Result<()> {
    let trash = crate::history::trash_root_id();
    db.prepare_cached("WITH RECURSIVE tree(id,v,p) AS MATERIALIZED (
        SELECT id, ?2 AND NOT removed, CASE WHEN id=?4 THEN 0 ELSE ?3 OR id IN (SELECT id FROM pins) END FROM nodes WHERE parent=?1
        UNION ALL SELECT n.id,t.v AND NOT n.removed,CASE WHEN n.id=?4 OR t.id=?4 THEN 0 ELSE t.p OR n.id IN (SELECT id FROM pins) END FROM tree t JOIN nodes n ON n.parent=t.id
    ) UPDATE nodes AS n SET visible=t.v,covered=t.p FROM tree t WHERE n.id=t.id AND (n.visible!=t.v OR n.covered!=t.p)")?.execute(params![parent,visible,covered,trash])?;
    Ok(())
}
struct Store<'a> {
    db: &'a Connection,
    vault: &'a Id,
    key: &'a LogKey,
    sources: &'a Sources,
    seq: u64,
    record: &'a LogRecord,
    op: usize,
    dirty_names: &'a mut HashSet<(Id, String)>,
}
impl NodeStore for Store<'_> {
    type Error = SsyncError;
    fn get(&self, id: &Id) -> Result<Option<Node>> {
        let row = self
            .db
            .prepare_cached(
                "SELECT parent,name,kind,mtime,seq,created,removed,src,op FROM nodes WHERE id=?",
            )?
            .query_row([id], |r| {
                Ok((
                    Node {
                        id: *id,
                        parent_id: r.get(0)?,
                        name: r.get(1)?,
                        kind: if r.get::<_, i32>(2)? == 1 {
                            NodeKind::Dir
                        } else {
                            NodeKind::File
                        },
                        mtime_ms: r.get(3)?,
                        seq: r.get(4)?,
                        created_seq: r.get(5)?,
                        removed: r.get(6)?,
                        file: None,
                    },
                    r.get::<_, Option<u64>>(7)?,
                    r.get::<_, Option<usize>>(8)?,
                ))
            })
            .optional()?;
        let Some((mut node, src, op)) = row else {
            return Ok(None);
        };
        if node.kind == NodeKind::File {
            let (seq, op) = src.zip(op).ok_or_else(|| corrupt("missing file source"))?;
            node.file = Some(if seq == self.seq {
                record_file(self.record, op)?.clone()
            } else {
                self.sources.file(self.db, self.key, self.vault, seq, op)?
            });
        }
        Ok(Some(node))
    }
    fn put(&mut self, n: Node) -> Result<()> {
        let db = self.db;
        let old = db
            .prepare_cached(
                "SELECT parent,name,visible,covered,removed,display FROM nodes WHERE id=?",
            )?
            .query_row([n.id], |r| {
                Ok((
                    r.get::<_, Id>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, bool>(2)?,
                    r.get::<_, bool>(3)?,
                    r.get::<_, bool>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })
            .optional()?;
        let in_trash = n.id == crate::history::trash_root_id()
            || crate::history::is_in_trash_tree(db, &n.parent_id)?;
        if in_trash {
            db.execute(
                "WITH RECURSIVE tree(id) AS (VALUES(?1) UNION ALL SELECT c.id FROM nodes c JOIN tree t ON c.parent=t.id)
                 DELETE FROM pins WHERE id IN (SELECT id FROM tree)",
                [n.id],
            )?;
        }
        let (parent_live, parent_pin) = flags(db, &n.parent_id)?;
        let visible = parent_live && !n.removed;
        let covered = !in_trash && (parent_pin || explicit(db, &n.id)?);
        let mut display = &n.name;
        if let Some((parent, name, _, _, removed, old_display)) = &old {
            if !removed && (n.removed || name != &n.name || *parent != n.parent_id) {
                self.dirty_names.insert((*parent, name.clone()));
            } else if !removed && !n.removed {
                display = old_display;
            }
        }
        let file = n.file.as_ref();
        let source: Option<(u64, usize)> = if file.is_some() {
            let source_id = match self.record.ops[self.op].kind.as_ref() {
                Some(Kind::Put(p)) if p.id == n.id => None,
                Some(Kind::Put(p)) => Some(&p.id), // conflict copy of the current version
                Some(Kind::Remove(r)) => Some(&r.id),
                None => return Err(corrupt("missing op")),
            };
            Some(if let Some(original) = source_id {
                db.prepare_cached("SELECT src,op FROM nodes WHERE id=?")?
                    .query_row([original], |r| Ok((r.get(0)?, r.get(1)?)))?
            } else {
                (self.seq, self.op)
            })
        } else {
            None
        };
        const UPSERT: &str = "INSERT INTO nodes(
            id,parent,name,display,folded,kind,mtime,seq,created,removed,visible,covered,
            src,op,size,mime,width,height,duration,taken,thumb
        ) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET
            parent=excluded.parent,name=excluded.name,display=excluded.display,folded=excluded.folded,
            mtime=excluded.mtime,seq=excluded.seq,removed=excluded.removed,visible=excluded.visible,
            covered=excluded.covered,src=excluded.src,op=excluded.op,size=excluded.size,
            mime=excluded.mime,width=excluded.width,height=excluded.height,duration=excluded.duration,
            taken=excluded.taken,thumb=excluded.thumb";
        write_fields(
            &mut *db.prepare_cached(UPSERT)?,
            &n,
            display,
            visible,
            covered,
            source,
        )?;
        let trash = crate::history::trash_root_id();
        const DUPLICATE: &str =
            "SELECT EXISTS(SELECT 1 FROM nodes WHERE removed=0 AND parent=?1 AND name=?2 AND id!=?3 AND id!=?4)";
        if !n.removed
            && n.id != trash
            && db
                .prepare_cached(DUPLICATE)?
                .query_row(params![n.parent_id, n.name, n.id, trash], |r| {
                    r.get::<_, bool>(0)
                })?
        {
            self.dirty_names.insert((n.parent_id, n.name));
        }
        let moved_covered_dir = n.kind == NodeKind::Dir
            && old.as_ref().is_some_and(|(parent, _, _, pin, _, _)| {
                *parent != n.parent_id && (*pin || covered)
            });
        if n.kind == NodeKind::Dir
            && old.is_some_and(|(_, _, v, p, _, _)| (v, p) != (visible, covered))
        {
            cascade(db, &n.id, visible, covered)?;
        }
        if moved_covered_dir {
            // Moving between two covered parents changes explicit membership
            // without necessarily changing the child's boolean covered flag.
            db.prepare_cached("WITH RECURSIVE tree(id) AS (SELECT id FROM nodes WHERE parent=? AND visible=1 UNION ALL SELECT n.id FROM nodes n JOIN tree t ON n.parent=t.id WHERE n.visible=1) INSERT INTO refresh_member SELECT n.id FROM tree t JOIN nodes n ON n.id=t.id WHERE n.kind=2 AND n.covered=1")?.execute([n.id])?;
        }
        if let Some(f) = file {
            db.prepare_cached("DELETE FROM chunks WHERE node=?")?
                .execute([n.id])?;
            let mut ins =
                db.prepare_cached("INSERT INTO chunks(node,idx,blob,plain_len) VALUES(?,?,?,?)")?;
            write_chunks(&mut ins, &n.id, f)?;
        }
        Ok(())
    }
}
fn write_fields(
    stmt: &mut rusqlite::Statement<'_>,
    n: &Node,
    display: &str,
    visible: bool,
    covered: bool,
    source: Option<(u64, usize)>,
) -> Result<()> {
    let file = n.file.as_ref();
    let media = file.and_then(|f| f.media.as_ref());
    stmt.execute(params![
        n.id,
        n.parent_id,
        n.name,
        display,
        fold(&n.name),
        n.kind as i32,
        n.mtime_ms,
        n.seq,
        n.created_seq,
        n.removed,
        visible,
        covered,
        source.map(|s| s.0),
        source.map(|s| s.1),
        file.map_or(0, |f| f.size),
        media.map_or("", |m| &m.mime),
        media.map_or(0, |m| m.width),
        media.map_or(0, |m| m.height),
        // Preserve all 64 bits of the unsigned wire value.
        media.map_or(0, |m| m.duration_ms) as i64,
        media.map_or(0, |m| m.taken_at_ms),
        file.and_then(|f| f.thumb.as_ref()).map(|t| &t.blob_id),
    ])?;
    Ok(())
}
fn write_chunks(stmt: &mut rusqlite::Statement<'_>, node: &Id, file: &FileInfo) -> Result<()> {
    // The op already passed the reducer's manifest checks, so each chunk length is valid
    // under its format version (v1/v2 fixed chunks or v3 variable FastCDC chunks).
    for (i, id) in file.chunk_ids.as_chunks::<32>().0.iter().enumerate() {
        stmt.execute(params![node, i, id, file.chunk_len(i as u64)?])?;
    }
    Ok(())
}
fn rank_names(db: &Connection, groups: HashSet<(Id, String)>) -> Result<()> {
    let trash = crate::history::trash_root_id();
    let mut rank = db.prepare_cached("WITH ranked AS MATERIALIZED (
        SELECT id,name,row_number() OVER (ORDER BY created,id) AS rank FROM nodes WHERE removed=0 AND parent=?1 AND name=?2 AND id!=?3
    ) UPDATE nodes AS n SET display=CASE WHEN r.rank=1 THEN r.name ELSE r.name||' ('||r.rank||')' END FROM ranked r WHERE r.id=n.id")?;
    for (parent, name) in groups {
        rank.execute(params![parent, name, trash])?;
    }
    Ok(())
}
// Collect only non-secret diagnostics, at most one per op plus one per frame
// in a single log page. Tracing (including subscriber filters) runs after work
// has released the transaction, writer lane, close fence and key leases.
pub(super) enum Warning {
    InvalidOp(u64, usize, fmt::index::InvalidOp),
    Counter(u64, CounterCheck),
    InvalidFrame(u64, fmt::Error),
    Replay(u64),
}
impl Warning {
    fn seq(&self) -> u64 {
        match *self {
            Self::InvalidOp(seq, ..)
            | Self::Counter(seq, _)
            | Self::InvalidFrame(seq, _)
            | Self::Replay(seq) => seq,
        }
    }
    fn report(self) {
        match self {
            Self::InvalidOp(seq, op, reason) => {
                tracing::warn!(seq, op, ?reason, "skipping invalid op")
            }
            Self::Counter(seq, check) => {
                tracing::warn!(seq, ?check, "device counter discontinuity")
            }
            Self::InvalidFrame(seq, e) => tracing::warn!(seq, %e, "skipping invalid log frame"),
            Self::Replay(seq) => tracing::warn!(seq, "replayed record id"),
        }
    }
}
fn apply(
    warnings: &mut Vec<Warning>,
    store: &mut impl NodeStore<Error = SsyncError>,
    seq: u64,
    i: usize,
    op: &fmt::Op,
) -> Result<bool> {
    match fmt::apply_op(store, seq, op).map_err(|e| match e {
        ApplyError::Store(e) => e,
        ApplyError::CorruptCycle(_) => corrupt("cycle in index"),
    })? {
        OpOutcome::RemoveIgnored { .. } => Ok(false),
        OpOutcome::Invalid(reason) => {
            warnings.push(Warning::InvalidOp(seq, i, reason));
            Ok(false)
        }
        _ => Ok(true),
    }
}
#[derive(Default)]
struct DeviceCounters(HashMap<Vec<u8>, (Option<u64>, u64)>);
impl DeviceCounters {
    fn observe(
        &mut self,
        warnings: &mut Vec<Warning>,
        db: &Connection,
        record: &LogRecord,
        seq: u64,
    ) -> Result<()> {
        let device = &record.device_id;
        let incoming = record.device_counter;
        let last = if let Some((_, current)) = self.0.get_mut(device.as_slice()) {
            let last = *current;
            *current = last.max(incoming);
            Some(last)
        } else {
            // Use big-endian blobs for the full protobuf uint64 range.
            let old = db
                .prepare_cached("SELECT highest FROM counters WHERE device=?")?
                .query_row([device], |r| r.get::<_, [u8; 8]>(0))
                .optional()?
                .map(u64::from_be_bytes);
            self.0.insert(
                device.clone(),
                (old, old.map_or(incoming, |n| n.max(incoming))),
            );
            old
        };
        let check = fmt::index::check_device_counter(last, incoming);
        if check != CounterCheck::Next {
            warnings.push(Warning::Counter(seq, check));
        }
        Ok(())
    }

    fn commit(self, db: &Connection) -> Result<()> {
        let mut stmt = db.prepare_cached("INSERT INTO counters VALUES(?,?) ON CONFLICT(device) DO UPDATE SET highest=excluded.highest")?;
        for (device, (before, after)) in self.0 {
            if before != Some(after) {
                stmt.execute(params![device, after.to_be_bytes()])?;
            }
        }
        Ok(())
    }
}
// Two in-flight pages at most; byte bound is independent of the record count.
pub(super) const LOG_PAGE_BYTES: u64 = 8 * 1024 * 1024;

type PageReply = Result<ssync_net::RemoteResult<ssync_net::LogPage>>;

fn join_page(worker: std::thread::ScopedJoinHandle<'_, PageReply>) -> PageReply {
    worker
        .join()
        .map_err(|_| SsyncError::Io("log fetch worker panicked".into()))?
}

impl Vault {
    pub fn sync_now(&self) -> Result<SyncResult> {
        let request = self.unlocked()?.request()?;
        let result = self.pull(&request, true, &|| Ok(()))?;
        self.stamp_last_sync(&request)?;
        Ok(result)
    }
    pub fn sync_interruptible(
        &self,
        stop: std::sync::Arc<ssync_net::TransportInterrupt>,
    ) -> Result<SyncResult> {
        let mut request = self.unlocked()?.request()?;
        if let Some(remote) = request.remote.disposable(stop.clone()) {
            request.remote = remote;
        }
        let result = self.pull(&request, true, &|| {
            if stop.is_interrupted() {
                Err(SsyncError::Cancelled)
            } else {
                Ok(())
            }
        })?;
        self.stamp_last_sync(&request)?;
        Ok(result)
    }
    fn stamp_last_sync(&self, request: &crate::Request) -> Result<()> {
        let g = self.resume(request)?;
        g.db.execute(
            "UPDATE config SET last_sync_at_ms=?1",
            [crate::mutations::now_ms()],
        )?;
        Ok(())
    }
    /// An internal refresh must not consume the UI's next SyncResult. A concurrent sync can
    /// overtake a page; retry only if the original session and endpoint are still current.
    pub(super) fn sync_request(&self, request: &crate::Request) -> Result<()> {
        self.sync_checked(request, &|| Ok(()))
    }
    pub(super) fn sync_checked(
        &self,
        request: &crate::Request,
        check: &(dyn Fn() -> Result<()> + Sync),
    ) -> Result<()> {
        for _ in 0..3 {
            check()?;
            match self.pull(request, false, check) {
                Err(SsyncError::Cancelled) => drop(self.resume(request)?),
                result => return result.map(drop),
            }
        }
        Err(SsyncError::Cancelled)
    }
    pub(super) fn pull(
        &self,
        request: &crate::Request,
        report: bool,
        check: &(dyn Fn() -> Result<()> + Sync),
    ) -> Result<SyncResult> {
        let (before, start) = {
            let g = self.resume(request)?;
            (g.0.configured.clone(), g.cursor()?)
        };
        let check_position = |cursor, header: &Option<Vec<u8>>| {
            check()?;
            let g = self.resume(request)?;
            if g.cursor()? != cursor || &g.0.configured != header {
                return Err(SsyncError::Cancelled);
            }
            Ok(())
        };
        let fetched = self.remote_read(
            || check_position(start, &before),
            || request.remote.get_vault(),
        )?;
        let header_lane = self.lane()?;
        let mut g = self.resume(request)?;
        if g.0.configured != before || g.cursor()? != start {
            return Err(SsyncError::Cancelled);
        }
        let bytes = fetched?.ok_or(SsyncError::NotFound)?.bytes;
        let header = fmt::VaultHeader::from_json(&bytes)?;
        header.verify_with_master_key(g.master()?, g.header()?.vault_id())?;
        let bytes = header.to_json()?;
        let etag = blake3::hash(&bytes).to_hex().to_string();
        if before.as_ref() != Some(&bytes)
            || crate::read_header(&g.0.data)?.as_ref() != Some(&bytes)
        {
            crate::write_header(&g.0.data, &bytes)?;
            g.0.configured = Some(bytes.clone());
            g.config.as_mut().ok_or(SsyncError::NotConfigured)?.0 = header;
        }
        drop(g);
        drop(header_lane);
        let header = Some(bytes.clone());
        let mut after = start;
        let mut greatest_head = start;
        // An empty catalog may accept a *verified* checkpoint as an accelerated
        // starting point, but only when the operator has explicitly opted in to
        // trusting the publisher for this session (`set_checkpoint_trust`). The
        // whole attempt — install plus the entire tail replay — runs privately
        // and is discarded atomically unless it validates end to end; the live
        // catalog either stays an empty catalog (and full replay proceeds) or
        // receives the validated final state in one transaction.
        if start == 0
            && let Some(done) = self.bootstrap_checkpoint(request, &bytes, &etag, check)?
        {
            for warning in done.warnings {
                warning.report();
                check_position(done.head, &header)?;
            }
            let _lane = self.lane()?;
            let mut g = self.resume(request)?;
            if g.cursor()? != done.head || g.0.configured != header {
                return Err(SsyncError::Cancelled);
            }
            let tx = g.db.transaction()?;
            if report {
                tx.execute("UPDATE config SET applied=0,rejected=0,changed=0", [])?;
            }
            tx.commit()?;
            return Ok(SyncResult {
                head_seq: done.head,
                applied_records: done.applied,
                rejected_records: done.rejected,
                changed: done.changed,
            });
        }
        std::thread::scope(|scope| {
            let fetch = |at| {
                self.remote_read(
                    || {
                        check()?;
                        self.resume(request).map(drop)
                    },
                    || {
                        request
                            .remote
                            .read_log(at, ssync_net::MAX_LOG_LIMIT, LOG_PAGE_BYTES)
                    },
                )
            };
            let mut next = None;
            loop {
                check_position(after, &header)?;
                let page: ssync_net::LogPage = match next.take() {
                    None => fetch(after),
                    Some(worker) => join_page(worker),
                }??;
                let head = page.head_seq;
                if head < greatest_head {
                    return Err(SsyncError::Protocol("server head moved backwards".into()));
                }
                // Only one speculative page. Its reply cannot advance the cursor
                // until the current page commits and session admission succeeds.
                if let Some(last) = page.entries.last().map(|e| e.seq)
                    && last > after
                    && last < head
                {
                    next = Some(scope.spawn(move || fetch(last)));
                }
                let (cursor, _, warnings) = self.work(
                    request,
                    |g| {
                        if g.cursor()? != after || g.0.configured != header {
                            return Err(SsyncError::Cancelled);
                        }
                        Ok((
                            g.master()?.log_key(),
                            *g.header()?.vault_id(),
                            g.queries.clone(),
                            g.watching_pins,
                        ))
                    },
                    |disk, (key, vault, queries, pins), stop| {
                        apply_page(
                            &mut disk.db,
                            &disk.index_path,
                            pins,
                            page,
                            after,
                            &key,
                            vault,
                            &queries,
                            stop,
                            ssync_format::checkpoint::prefix_initial(),
                        )
                    },
                    |_, value| Ok(value),
                )?;
                for warning in warnings {
                    warning.report();
                    check_position(cursor, &header)?;
                }
                if cursor == head {
                    let _lane = self.lane()?;
                    let mut g = self.resume(request)?;
                    if g.cursor()? != cursor {
                        return Err(SsyncError::Cancelled);
                    }
                    let tx = g.db.transaction()?;
                    let pending = tx.query_row(
                        "SELECT cursor,applied,rejected,changed FROM config",
                        [],
                        |r| {
                            Ok(SyncResult {
                                head_seq: r.get(0)?,
                                applied_records: r.get(1)?,
                                rejected_records: r.get(2)?,
                                changed: r.get(3)?,
                            })
                        },
                    )?;
                    if report {
                        tx.execute("UPDATE config SET applied=0,rejected=0,changed=0", [])?;
                    }
                    tx.commit()?;
                    return Ok(pending);
                }
                after = cursor;
                greatest_head = head;
            }
        })
    }
}

type Pending = (ssync_net::LogEntry, LogRecord);

fn flush_records(
    store: &mut Store<'_>,
    records: &[Pending],
    warnings: &mut Vec<Warning>,
) -> Result<bool> {
    if records.is_empty() {
        return Ok(false);
    }
    let boundaries = if records.iter().map(|(_, r)| r.ops.len()).sum::<usize>() >= 8 {
        batch::boundaries(store.db, records)?
    } else {
        vec![true; records.len()]
    };
    let mut start = 0;
    let mut changed = false;
    while start < records.len() {
        let blocked = boundaries[start];
        let end = if blocked {
            start + 1
        } else {
            boundaries[start..]
                .iter()
                .position(|&blocked| blocked)
                .map_or(records.len(), |n| start + n)
        };
        changed |= flush_run(
            store,
            &records[start..end],
            warnings,
            !blocked
                && records[start..end]
                    .iter()
                    .map(|(_, r)| r.ops.len())
                    .sum::<usize>()
                    >= 8,
        )?;
        start = end;
    }
    Ok(changed)
}

fn flush_run(
    store: &mut Store<'_>,
    records: &[Pending],
    warnings: &mut Vec<Warning>,
    fast: bool,
) -> Result<bool> {
    let fast = fast && !batch::boundaries(store.db, records)?.contains(&true);
    let mut changed = if fast {
        batch::create(store, records, warnings)?
    } else {
        false
    };
    let track_history = crate::history::has_history_tables(store.db)?;
    for (entry, record) in records {
        if !fast {
            let mut per_record = Store {
                seq: entry.seq,
                record,
                dirty_names: store.dirty_names,
                ..*store
            };
            for (i, op) in record.ops.iter().enumerate() {
                per_record.op = i;
                changed |= apply(warnings, &mut per_record, entry.seq, i, op)?;
            }
        }
        if record
            .ops
            .iter()
            .any(|op| matches!(&op.kind, Some(Kind::Put(p)) if p.file.is_some()))
        {
            store.db.prepare_cached("UPDATE seen SET payload=?1 WHERE seq=?2 AND EXISTS(SELECT 1 FROM nodes WHERE src=?2)")?
                .execute(params![entry.payload, entry.seq])?;
        }
        if track_history {
            crate::history::observe_record(store.db, entry, record)?;
        }
    }
    Ok(changed)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_page(
    db: &mut rusqlite::Connection,
    index_path: &std::path::Path,
    watching_pins: bool,
    page: ssync_net::LogPage,
    cursor: u64,
    key: &LogKey,
    vault: Id,
    queries: &crate::query::Pool,
    stop: &std::sync::atomic::AtomicBool,
    chain: fmt::Hash,
) -> Result<(u64, fmt::Hash, Vec<Warning>)> {
    if watching_pins {
        db.execute("DELETE FROM temp.pin_change", [])?;
    }
    let tx = db.transaction()?;
    let staging = queries.staging();
    let result = apply_in_transaction(
        &tx,
        index_path,
        watching_pins,
        page,
        cursor,
        key,
        vault,
        stop,
        chain,
    )?;
    drop(staging);
    tx.commit()?;
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_in_transaction(
    tx: &Connection,
    index_path: &std::path::Path,
    watching_pins: bool,
    page: ssync_net::LogPage,
    mut cursor: u64,
    key: &LogKey,
    vault: Id,
    stop: &std::sync::atomic::AtomicBool,
    mut chain: fmt::Hash,
) -> Result<(u64, fmt::Hash, Vec<Warning>)> {
    let mut warnings = Vec::new();
    let mut result = SyncResult::default();
    let sources = Sources::default();
    let mut counters = DeviceCounters::default();
    // The prefix chain continues from the caller's incoming digest and folds
    // every authenticated frame of this page on top of it, so a caller can
    // bind a derived state to the whole history it was built from — across
    // as many pages as the log spans (M14: a per-page restart sealed a
    // last-page-only digest and the server correctly refused publication).
    if page.head_seq < cursor || (page.head_seq > cursor && page.entries.is_empty()) {
        return Err(SsyncError::Protocol(
            "invalid log head or empty page".into(),
        ));
    }
    // On a large first page build the trigram index once from its final
    // external-content rows. No reader sees an intermediate schema: the
    // rebuild, triggers, reducer and cursor all commit (or roll back) together.
    let build_names = cursor == 0
        && page.entries.iter().map(|e| e.payload.len()).sum::<usize>() >= 4 * 1024 * 1024
        && !tx.query_row("SELECT EXISTS(SELECT 1 FROM nodes)", [], |r| {
            r.get::<_, bool>(0)
        })?;
    if build_names {
        tx.execute_batch("DROP TRIGGER names_insert; DROP TRIGGER names_change;")?;
    }
    let mut dirty_names = HashSet::new();
    let mut pending = Vec::<Pending>::new();
    let mut pending_ops = 0;
    let flush = |records: &[Pending],
                 warnings: &mut Vec<Warning>,
                 dirty_names: &mut _,
                 result: &mut SyncResult| {
        if let Some((entry, record)) = records.first() {
            let mut store = Store {
                db: tx,
                vault: &vault,
                key,
                seq: entry.seq,
                record,
                op: 0,
                dirty_names,
                sources: &sources,
            };
            result.changed |= flush_records(&mut store, records, warnings)?;
        }
        Ok::<_, SsyncError>(())
    };
    for entry in page.entries {
        crate::work::check(stop)?;
        if Some(entry.seq) != cursor.checked_add(1) || entry.seq > page.head_seq {
            return Err(SsyncError::Protocol("out-of-order log page".into()));
        }
        cursor = entry.seq;
        let record = match fmt::open_record(key, &vault, &entry.record_id, &entry.payload) {
            Ok(r) => r,
            Err(e) if e.is_corruption() => {
                result.rejected_records += 1;
                warnings.push(Warning::InvalidFrame(cursor, e));
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        chain = fmt::checkpoint::prefix_next(
            &chain,
            &fmt::checkpoint::frame_bytes(cursor, &entry.record_id, &entry.payload),
        );
        // A rejected frame advances the cursor but cannot reserve an authentic
        // writer's record ID. Only authenticated, decoded records enter the replay set.
        let inserted = tx
            .prepare_cached("INSERT INTO seen(seq,rid) VALUES(?,?) ON CONFLICT(rid) DO NOTHING")?
            .execute(params![cursor, entry.record_id])?;
        if inserted == 0 {
            result.rejected_records += 1;
            warnings.push(Warning::Replay(cursor));
            continue;
        }
        counters.observe(&mut warnings, tx, &record, cursor)?;
        let small_puts = !record.ops.is_empty()
            && record.ops.len() <= 16
            && entry.payload.len() <= 8192
            && record
                .ops
                .iter()
                .all(|op| matches!(&op.kind, Some(Kind::Put(p)) if p.base_seq == 0));
        if !small_puts || pending_ops + record.ops.len() > 256 {
            flush(&pending, &mut warnings, &mut dirty_names, &mut result)?;
            pending.clear();
            pending_ops = 0;
        }
        pending_ops += record.ops.len();
        pending.push((entry, record));
        if !small_puts {
            flush(&pending, &mut warnings, &mut dirty_names, &mut result)?;
            pending.clear();
            pending_ops = 0;
        }
        result.applied_records += 1;
    }
    flush(&pending, &mut warnings, &mut dirty_names, &mut result)?;
    warnings.sort_by_key(Warning::seq);
    counters.commit(tx)?;
    let _ = index_path; // Silence the unused warning outside tests.
    #[cfg(test)]
    crate::tests::page_staged(index_path, stop);
    crate::work::check(stop)?;
    if build_names {
        tx.execute("INSERT INTO names(names) VALUES('rebuild')", [])?;
        tx.execute_batch(include_str!("name_triggers.sql"))?;
    }
    rank_names(tx, dirty_names)?;
    crate::rank::flush(tx, stop)?;
    let pin_change = watching_pins && tx.execute("DELETE FROM temp.pin_change", [])? != 0;
    tx.execute(
            "UPDATE config SET cursor=?,applied=applied+?,rejected=rejected+?,changed=changed OR ?,pin_revision=pin_revision+?",
            params![
                cursor,
                result.applied_records,
                result.rejected_records,
                result.changed,
                pin_change
            ],
        )?;
    Ok((cursor, chain, warnings))
}
