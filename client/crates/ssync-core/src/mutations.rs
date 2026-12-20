//! Plan against one committed cursor. The only value carried across the append RPC that
//! contains file keys is the *sealed* frame. Never hold a SQL transaction across an RPC.
use super::*;
use prost::Message;
use ssync_format::{self as fmt, Id, LogRecord, Op, PutNode};
use std::{cell::Cell, collections::HashSet, sync::atomic::AtomicBool, time::SystemTime};

const ATTEMPTS: usize = 4;

pub(super) struct Plan<'a> {
    pub(super) db: &'a Connection,
    pub(super) keys: &'a (fmt::LogKey, Id),
    pub(super) frames: index::Sources,
    op_budget: usize,
    op_budget_v2: usize,
    pub(super) framed: Option<bool>,
    pub(super) needs_capability: Cell<bool>,
    pub(super) stop: &'a AtomicBool,
}
impl Plan<'_> {
    /// Plaintext bytes still available to ops in this frame under the v1 writer limits.
    pub(super) fn op_budget(&self) -> usize {
        self.op_budget
    }
    /// The same under the v2 writer limits (FORMAT.md §5), for a frame that carries a v2 entry.
    pub(super) fn op_budget_v2(&self) -> usize {
        self.op_budget_v2
    }
    pub(super) fn transfer_key(&self, job: u64) -> Result<fmt::FileKey> {
        transfer::queue::file_key(self.db, job)
    }
    pub(super) fn resolve_transfer_attempts(
        &self,
        job: u64,
    ) -> Result<transfer::queue::AttemptResolution> {
        transfer::queue::resolve_attempts(self.db, job)
    }
    pub(super) fn contains_node(&self, id: Id) -> Result<bool> {
        Ok(self
            .db
            .query_row("SELECT EXISTS(SELECT 1 FROM nodes WHERE id=?)", [id], |r| {
                r.get(0)
            })?)
    }
    pub(super) fn folder_path(
        &self,
        root: Id,
        path: &str,
        expected_parent: Id,
        expected_name: &str,
    ) -> Result<bool> {
        let (dirs, leaf) = path.rsplit_once('/').unwrap_or(("", path));
        if preflight::normalize(leaf)? != expected_name {
            return Ok(false);
        }
        let mut parent = root;
        if !dirs.is_empty() {
            for part in dirs.split('/') {
                let children =
                    preflight::exact_children(self.db, parent, &preflight::normalize(part)?, 2)?;
                let [node] = children.as_slice() else {
                    return Ok(false);
                };
                if node.kind != NodeKind::Dir {
                    return Ok(false);
                }
                parent = browse::parse(&node.id)?;
            }
        }
        Ok(parent == expected_parent)
    }
    #[cfg(unix)]
    fn folder_owns_path(&self, (root, path): (Id, &str), src: &NodeSource) -> Result<bool> {
        if !self.folder_path(root, path, src.parent_id, &src.name)? {
            return Ok(false);
        }
        let children = preflight::exact_children(self.db, src.parent_id, &src.name, 2)?;
        Ok(matches!(children.as_slice(), [node] if browse::parse(&node.id)? == src.id))
    }
    pub fn source(&self, id: Id) -> Result<NodeSource> {
        if id == fmt::ROOT_ID {
            return Err(SsyncError::InvalidArgument(
                "cannot mutate root folder".into(),
            ));
        }
        preflight::source(self.db, self.keys, &self.frames, id)
    }
    pub fn child(&self, parent: Id, name: &str) -> Result<Option<Node>> {
        browse::require(self.db, &parent, NodeKind::Dir)?;
        Ok(preflight::exact_children(self.db, parent, name, 1)?.pop())
    }
    pub(super) fn unique_child(&self, parent: Id, name: &str) -> Result<Option<Node>> {
        browse::require(self.db, &parent, NodeKind::Dir)?;
        let mut children = preflight::exact_children(self.db, parent, name, 2)?;
        if children.len() > 1 {
            return Err(SsyncError::Conflict(
                "ambiguous folder sync upload destination".into(),
            ));
        }
        Ok(children.pop())
    }

    /// Validate the complete selection before the first append, including writer limits for
    /// files beyond this frame. Inspect those manifests one at a time without retaining their
    /// ops; check the destinations again whenever we cross a head.
    ///
    /// The frame's budget is the v2 writer's (FORMAT.md §5) once it carries a v2 entry, which
    /// is also what makes `mutation` seal it with the v2 writer. A legacy-only frame never
    /// exceeds the v1 budget, whatever its ops would fit under the larger one.
    fn move_batch(&self, ids: &[Id], parent: Id, validate_all: bool) -> Result<(Vec<Op>, usize)> {
        browse::require(self.db, &parent, NodeKind::Dir)?;
        let ancestors = browse::ancestor_ids(self.db, self.stop, parent)?;
        let mut names = HashSet::new();
        let mut ops = Vec::new();
        let mut consumed = 0;
        let mut used = 0;
        let mut v2 = false;
        let mut full = false;
        for &id in ids {
            work::check(self.stop)?;
            if full && !validate_all {
                break;
            }
            let (base, _, _) = preflight::base(self.db, id)?;
            if parent == id || ancestors.contains(&id) {
                return Err(SsyncError::Conflict("move would create a cycle".into()));
            }
            if base.parent_id == parent {
                if !full {
                    consumed += 1;
                }
                continue;
            }
            preflight::check_not_reserved(parent, &base.name)?;
            if !names.insert(base.name.clone()) || self.child(parent, &base.name)?.is_some() {
                return Err(collision());
            }
            let src = if base.kind == NodeKind::File {
                self.source(id)?
            } else {
                base
            };
            // The first batch must not publish a legacy prefix before discovering a later
            // v2 entry needs unsupported blob framing. Unknown capability asks the mutation
            // loop to roll back its reservation, probe outside the write job, then replan.
            // Use the writer's own checks, including the raw (not compressed) blob ceiling.
            if let Some(file) = &src.file {
                if file.is_v2() {
                    if self.framed.is_none() {
                        self.needs_capability.set(true);
                    }
                    fmt::blob::writer_chunk_count_v2(
                        file.size,
                        file.chunk_size,
                        self.framed.unwrap_or(true),
                    )
                } else {
                    fmt::blob::writer_chunk_count(file.size, file.chunk_size)
                }
                .map_err(writer_error)?;
            }
            if full {
                continue;
            }
            let is_v2 = src.file.as_ref().is_some_and(|f| f.is_v2());
            let op = Op::put(PutNode {
                parent_id: parent.to_vec(),
                ..src.into()
            });
            let len = prost::encoding::message::encoded_len(5, &op);
            let room = if v2 || is_v2 {
                self.op_budget_v2()
            } else {
                self.op_budget()
            };
            if used + len > room {
                if ops.is_empty() {
                    return Err(SsyncError::InvalidArgument(
                        "file manifest does not fit in a writer record".into(),
                    ));
                }
                full = true;
            } else {
                ops.push(op);
                used += len;
                v2 |= is_v2;
                consumed += 1;
                full = ops.len() == fmt::record::MAX_OPS_PER_RECORD;
            }
        }
        Ok((ops, consumed))
    }
}

impl From<NodeSource> for PutNode {
    fn from(src: NodeSource) -> Self {
        Self {
            id: src.id.to_vec(),
            parent_id: src.parent_id.to_vec(),
            name: src.name,
            kind: match src.kind {
                NodeKind::Dir => fmt::NodeKind::Dir,
                NodeKind::File => fmt::NodeKind::File,
            } as i32,
            mtime_ms: src.mtime_ms,
            base_seq: src.seq,
            file: src.file,
        }
    }
}
/// What one write job produced for a planned mutation.
enum Sealed<T> {
    /// The sealed frame (`None` when the plan emitted no ops) and the plan's value.
    Frame(Option<(Id, Vec<u8>, u64, u64)>, T),
    /// The plan re-publishes a v2 entry, in this frame or a later move batch. Ask for the
    /// server's `blob_16m_framed` capability outside the write job, then run the plan again.
    /// The reservation rolled back with the transaction.
    NeedsCapability,
}
/// Seal under the writer limits the record's content calls for. A record that carries a v2
/// entry is a v2 writer record: the v2 plaintext budget under the negotiated single-blob
/// ceiling, validated with the v2 writer's own file checks. Never re-seal one with the v1
/// writer, which refuses every v2 entry and whose budget cannot hold the largest v2 manifests.
/// A legacy-only record keeps the v1 writer limits exactly as before, so no v1 frame grows.
fn seal(
    keys: &(fmt::LogKey, Id),
    id: &Id,
    record: &LogRecord,
    framed: Option<bool>,
) -> Result<Vec<u8>> {
    let sealed = match framed {
        Some(framed) => fmt::seal_record_v2(&keys.0, &keys.1, id, record, framed),
        None => fmt::seal_record(&keys.0, &keys.1, id, record),
    };
    sealed.map_err(writer_error)
}
pub(super) fn writer_error(e: fmt::Error) -> SsyncError {
    match e {
        fmt::Error::Invalid(_) | fmt::Error::FileTooLarge => {
            SsyncError::InvalidArgument(e.to_string())
        }
        _ => e.into(),
    }
}
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// Reserve a counter in the same transaction as first-write identity creation. Uncertain
/// writes keep their reservation; a definitive head mismatch can safely give it back.
fn reserve_counter(db: &Connection) -> Result<(Id, u64)> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS writer_identity(singleton INTEGER PRIMARY KEY CHECK(singleton=1), device_id BLOB NOT NULL, counter INTEGER NOT NULL DEFAULT 0)")?;
    let row = db
        .query_row(
            "SELECT device_id,counter FROM writer_identity WHERE singleton=1",
            [],
            // SQLite INTEGER is signed. Preserve all bits of the wire uint64,
            // and compare counters only after decoding (not with SQL max()).
            |r| Ok((r.get::<_, Id>(0)?, r.get::<_, i64>(1)? as u64)),
        )
        .optional()?;
    let (device, local) = if let Some(row) = row {
        row
    } else {
        let id = fmt::random_id()?;
        db.execute(
            "INSERT INTO writer_identity(singleton,device_id) VALUES(1,?)",
            [id],
        )?;
        (id, 0)
    };
    let highest = db
        .query_row(
            "SELECT highest FROM counters WHERE device=?",
            [device],
            |r| r.get::<_, [u8; 8]>(0),
        )
        .optional()?
        .map(u64::from_be_bytes)
        .unwrap_or(0);
    let counter = local
        .max(highest)
        .checked_add(1)
        .ok_or_else(|| SsyncError::Conflict("writer counter exhausted".into()))?;
    db.execute(
        "UPDATE writer_identity SET counter=? WHERE singleton=1",
        [counter as i64],
    )?;
    Ok((device, counter))
}

impl Vault {
    pub(super) fn mutation<T>(
        &self,
        request: &Request,
        check: impl Fn() -> Result<()> + Sync,
        plan: impl Fn(&Plan<'_>) -> Result<(Vec<Op>, T)>,
    ) -> Result<T> {
        self.mutation_with_seal(request, check, plan, |_, _, _, _| Ok(()))
    }

    /// Like `mutation`, but invokes `on_seal` inside the seal SQLite transaction
    /// right before `tx.commit()` and strictly before `append_log` is sent.
    pub(super) fn mutation_with_seal<T>(
        &self,
        request: &Request,
        check: impl Fn() -> Result<()> + Sync,
        plan: impl Fn(&Plan<'_>) -> Result<(Vec<Op>, T)>,
        on_seal: impl Fn(&Connection, Id, u64, &T) -> Result<()>,
    ) -> Result<T> {
        let lane = self.resume(request)?.append_lane.clone();
        // `blob_16m_framed` as the server last advertised it to this mutation, once a plan
        // turned out to re-publish a v2 entry (possibly in a later move batch).
        let mut framed: Option<bool> = None;
        for _ in 0..ATTEMPTS {
            self.sync_checked(request, &check)?;
            check()?;
            // Do not own this lane while sync reports warnings to a foreign subscriber.
            let append = loop {
                match lane.try_lock() {
                    Ok(guard) => break guard,
                    Err(std::sync::TryLockError::WouldBlock) => {
                        check()?;
                        drop(self.resume(request)?);
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                    Err(_) => return Err(SsyncError::Io("append lane poisoned".into())),
                }
            };
            let (frame, value) = loop {
                let known = framed;
                match self.work(
                    request,
                    |g| Ok((g.master()?.log_key(), *g.header()?.vault_id(), known)),
                    |disk, (log_key, vault, framed), stop| {
                        let keys = (log_key, vault);
                        let head = disk.cursor()?;
                        let tx = disk.db.transaction()?;
                        let (device, counter) = reserve_counter(&tx)?;
                        let mut record = LogRecord {
                            device_id: device.to_vec(),
                            device_counter: counter,
                            device_name: tx
                                .query_row("SELECT device FROM config", [], |r| r.get(0))?,
                            created_at_ms: now_ms(),
                            ops: vec![],
                        };
                        let header = record.encoded_len();
                        let planner = Plan {
                            db: &tx,
                            keys: &keys,
                            frames: Default::default(),
                            op_budget: fmt::record::MAX_RECORD_PLAINTEXT_V1.saturating_sub(header),
                            op_budget_v2: fmt::record::MAX_RECORD_PLAINTEXT_V2
                                .saturating_sub(header),
                            framed,
                            needs_capability: Cell::new(false),
                            stop,
                        };
                        let (ops, value) = plan(&planner)?;
                        if planner.needs_capability.get() {
                            return Ok(Sealed::NeedsCapability);
                        }
                        if ops.is_empty() {
                            return Ok(Sealed::Frame(None, value));
                        } // rollback the unused reservation
                        record.ops = ops;
                        if record.requires_v2_writer() && framed.is_none() {
                            return Ok(Sealed::NeedsCapability);
                        }
                        let id = fmt::random_id()?;
                        // Negotiating for a later batch must not upgrade this legacy frame.
                        let policy = if record.requires_v2_writer() {
                            framed
                        } else {
                            None
                        };
                        let bytes = seal(&keys, &id, &record, policy)?;
                        on_seal(&tx, id, head, &value)?;
                        tx.commit()?;
                        Ok(Sealed::Frame(Some((id, bytes, head, counter)), value))
                    },
                    |_, r| Ok(r),
                )? {
                    Sealed::Frame(frame, value) => break (frame, value),
                    Sealed::NeedsCapability => {
                        drop(self.resume(request)?);
                        framed = Some(self.v2_writer_framed(request, &check)?);
                    }
                }
            };
            let Some((id, bytes, head, counter)) = frame else {
                return Ok(value);
            };
            let mut retries = 0;
            let seq = loop {
                check()?;
                drop(self.resume(request)?);
                let reply = request.remote.append_log(&id, &bytes, Some(head));
                // A retired socket is a local interruption, even on the last
                // exact-byte retry. An accepted append is not rolled back.
                if reply.is_err() {
                    check()?;
                    drop(self.resume(request)?);
                }
                match reply {
                    Err(RemoteError::Network(_)) if retries < 2 => {
                        retries += 1;
                    } // exact retry, not a fresh nonce/counter
                    Err(RemoteError::HeadMismatch { head: now }) if now > head => break None,
                    result => break Some(result?),
                }
            };
            let Some(seq) = seq else {
                self.work(
                    request,
                    |_| Ok(()),
                    |disk, (), _| {
                        disk.db.execute(
                            "UPDATE writer_identity SET counter=? WHERE singleton=1 AND counter=?",
                            params![(counter - 1) as i64, counter as i64],
                        )?;
                        Ok(())
                    },
                    |_, ()| Ok(()),
                )?;
                continue;
            };
            drop(append);
            if Some(seq) != head.checked_add(1) {
                return Err(SsyncError::Protocol("wrong append sequence".into()));
            }
            self.sync_checked(request, &check)?;
            let g = self.resume(request)?;
            if !g.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM seen WHERE seq=? AND rid=?)",
                params![seq, id],
                |r| r.get::<_, bool>(0),
            )? {
                return Err(SsyncError::Corrupt(
                    "acknowledged record absent from log".into(),
                ));
            }
            return Ok(value);
        }
        Err(SsyncError::Conflict("log head repeatedly changed".into()))
    }
    pub(super) fn result_node(&self, request: &Request, id: Id) -> Result<Node> {
        browse::node(&self.resume(request)?.db, &id)
    }
    /// Whether the server advertises `blob_16m_framed`. A v2 writer may publish an entry whose
    /// chunk blobs exceed the legacy single-blob limit only against such a server (FORMAT.md
    /// §4.1), so a mutation whose plan re-publishes a v2 entry asks once, outside any write job.
    /// The first move batch also checks entries in later batches before publishing its prefix.
    /// A probe that fails leaves no reservation or append for this mutation.
    fn v2_writer_framed(&self, request: &Request, check: &dyn Fn() -> Result<()>) -> Result<bool> {
        let stats = self.remote_read(
            || {
                check()?;
                self.resume(request).map(drop)
            },
            || request.remote.stats(),
        )??;
        Ok(stats.has_capability("blob_16m_framed"))
    }
    pub fn publish_staged_node(
        &self,
        id: Id,
        parent: Id,
        name: &str,
        file: Option<fmt::record::FileInfo>,
        stop: std::sync::Arc<ssync_net::TransportInterrupt>,
    ) -> Result<Node> {
        let mut request = self.unlocked()?.request()?;
        if let Some(remote) = request.remote.disposable(stop.clone()) {
            request.remote = remote;
        }
        let name = preflight::normalize(name)?;
        self.mutation(
            &request,
            || {
                if stop.is_interrupted() {
                    Err(SsyncError::Cancelled)
                } else {
                    Ok(())
                }
            },
            |p| {
                browse::require(p.db, &parent, NodeKind::Dir)?;
                if let Some(existing) = p.child(parent, &name)? {
                    if browse::parse(&existing.id)? == id {
                        let src = p.source(id)?;
                        if src.file == file {
                            return Ok((vec![], ()));
                        }
                    }
                    return Err(collision());
                }
                if p.contains_node(id)? {
                    return Err(collision());
                }
                Ok((
                    vec![Op::put(PutNode {
                        id: id.to_vec(),
                        parent_id: parent.to_vec(),
                        name: name.clone(),
                        kind: if file.is_some() {
                            fmt::NodeKind::File
                        } else {
                            fmt::NodeKind::Dir
                        } as i32,
                        mtime_ms: now_ms(),
                        file: file.clone(),
                        base_seq: 0,
                    })],
                    (),
                ))
            },
        )?;
        self.result_node(&request, id)
    }

    pub fn create_folder(&self, parent_id: String, name: String) -> Result<Node> {
        let request = self.unlocked()?.request()?;
        self.create_folder_at(&request, parent_id, name, None, || Ok(()))
    }
    pub(super) fn create_folder_at(
        &self,
        request: &Request,
        parent_id: String,
        name: String,
        scope: Option<(Id, &str)>,
        check: impl Fn() -> Result<()> + Sync,
    ) -> Result<Node> {
        let parent = browse::parse(&parent_id)?;
        let name = preflight::normalize(&name)?;
        preflight::check_not_reserved(parent, &name)?;
        let id = fmt::random_id()?;
        self.mutation(request, check, |p| {
            if let Some((root, path)) = scope
                && !p.folder_path(root, path, parent, &name)?
            {
                return Err(collision());
            }
            if p.child(parent, &name)?.is_some() {
                return Err(collision());
            }
            Ok((
                vec![Op::put(PutNode {
                    id: id.to_vec(),
                    parent_id: parent.to_vec(),
                    name: name.clone(),
                    kind: fmt::NodeKind::Dir as i32,
                    mtime_ms: now_ms(),
                    ..Default::default()
                })],
                (),
            ))
        })?;
        self.result_node(request, id)
    }
    #[cfg(unix)]
    pub(super) fn folder_change_file(
        &self,
        request: &Request,
        id: Id,
        seq: u64,
        source: (Id, &str),
        destination: Option<(Id, &str, &str)>,
        check: impl Fn() -> Result<()> + Sync,
    ) -> Result<()> {
        self.mutation(request, check, |p| {
            let src = p.source(id)?;
            if src.seq != seq || src.kind != NodeKind::File || !p.folder_owns_path(source, &src)? {
                return Err(SsyncError::Conflict(
                    "folder sync file changed remotely".into(),
                ));
            }
            let op = if let Some((parent, name, path)) = destination {
                preflight::check_not_reserved(parent, name)?;
                if !p.folder_path(source.0, path, parent, name)? || p.child(parent, name)?.is_some()
                {
                    return Err(collision());
                }
                Op::put(PutNode {
                    parent_id: parent.to_vec(),
                    name: name.into(),
                    ..src.into()
                })
            } else {
                Op::remove(id, seq)
            };
            Ok((vec![op], ()))
        })
    }

    #[cfg(unix)]
    pub(super) fn folder_remove_empty_dir(
        &self,
        request: &Request,
        id: Id,
        seq: u64,
        source: (Id, &str),
        check: impl Fn() -> Result<()> + Sync,
    ) -> Result<bool> {
        self.mutation(request, check, |p| {
            let src = match preflight::base(p.db, id) {
                Err(SsyncError::NotFound) => return Ok((vec![], true)),
                other => other?.0,
            };
            let occupied: bool = p.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM nodes WHERE parent=? AND visible=1)",
                [id],
                |r| r.get(0),
            )?;
            if src.seq != seq
                || src.kind != NodeKind::Dir
                || occupied
                || !p.folder_owns_path(source, &src)?
            {
                return Ok((vec![], false));
            }
            Ok((vec![Op::remove(id, seq)], true))
        })
    }

    pub fn rename_node(&self, id: String, new_name: String) -> Result<Node> {
        let request = self.unlocked()?.request()?;
        let id = browse::parse(&id)?;
        let name = preflight::normalize(&new_name)?;
        self.mutation(
            &request,
            || Ok(()),
            |p| {
                let src = p.source(id)?;
                preflight::check_not_reserved(src.parent_id, &name)?;
                if src.name == name {
                    return Ok((vec![], ()));
                }
                if p.child(src.parent_id, &name)?.is_some() {
                    return Err(collision());
                }
                Ok((
                    vec![Op::put(PutNode {
                        name: name.clone(),
                        ..src.into()
                    })],
                    (),
                ))
            },
        )?;
        self.result_node(&request, id)
    }
    pub fn delete_nodes(&self, ids: Vec<String>) -> Result<u64> {
        let request = self.unlocked()?.request()?;
        let mut ids = selection(ids)?;
        if ids.len() > fmt::record::MAX_OPS_PER_RECORD {
            self.sync_request(&request)?;
            // Children before parents: deleting a selected folder must not make a later
            // batch's target invisible. Validate every target before the first append.
            let mut ordered = self.query(|db, stop| {
                ids.iter()
                    .map(|&id| {
                        Ok((
                            std::cmp::Reverse(browse::ancestor_ids(db, stop, id)?.len()),
                            id,
                        ))
                    })
                    .collect::<Result<Vec<_>>>()
            })?;
            ordered.sort_unstable();
            ids = ordered.into_iter().map(|(_, id)| id).collect();
        }
        for batch in ids.chunks(fmt::record::MAX_OPS_PER_RECORD) {
            self.mutation(
                &request,
                || Ok(()),
                |p| {
                    let ops = batch
                        .iter()
                        .map(|&id| Ok(Op::remove(id, preflight::base(p.db, id)?.0.seq)))
                        .collect::<Result<_>>()?;
                    Ok((ops, ()))
                },
            )?;
        }
        Ok(ids.len() as u64)
    }
    pub fn move_nodes(&self, ids: Vec<String>, dest_parent_id: String) -> Result<Vec<Node>> {
        let request = self.unlocked()?.request()?;
        let parent = browse::parse(&dest_parent_id)?;
        let ids = selection(ids)?;
        let mut start = 0;
        while start < ids.len() {
            start += self.mutation(
                &request,
                || Ok(()),
                |p| p.move_batch(&ids[start..], parent, start == 0),
            )?;
        }
        ids.into_iter()
            .map(|id| self.result_node(&request, id))
            .collect()
    }
}
fn collision() -> SsyncError {
    SsyncError::Conflict("sibling name already exists".into())
}
pub(super) fn selection(ids: Vec<String>) -> Result<Vec<Id>> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for s in ids {
        let id = browse::parse(&s)?;
        if id == fmt::ROOT_ID {
            return Err(SsyncError::InvalidArgument(
                "cannot mutate root folder".into(),
            ));
        }
        if seen.insert(id) {
            out.push(id);
        }
    }
    if out.is_empty() {
        return Err(SsyncError::InvalidArgument("empty selection".into()));
    }
    Ok(out)
}
