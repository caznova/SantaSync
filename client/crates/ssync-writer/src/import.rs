use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use prost::Message;
use ssync_format::index::{CounterCheck, OpOutcome, check_device_counter};
use ssync_format::record::{MAX_OPS_PER_RECORD, MAX_RECORD_PLAINTEXT, MAX_RECORD_PLAINTEXT_V2};
use ssync_format::{
    Id, LogRecord, NodeKind, Op, PutNode, ROOT_ID, apply_record, is_valid_name, open_record,
    random_id, seal_record, seal_record_v2,
};
use ssync_net::RemoteError;

use crate::progress::{Meter, Progress, measured};
use crate::source::Source;
use crate::state::{Destination, Folder, FolderPaths, FolderWitness, Place, Receipt, State};
use crate::upload::{Checked, Files, Prepared, Problem, Work};
use crate::{Error, PathIssue, PathIssues, Result, Writer};

#[derive(Clone, Debug)]
pub struct ImportOptions {
    /// Absolute remote directory; missing components are created, without touching any file.
    pub to: String,
    /// File/chunk parallelism. Must be positive. Buffer budgets do not scale with this value.
    pub jobs: usize,
    pub thumbnails: bool,
    /// Adaptive Zstd for eligible v2 chunks; false always emits raw payloads.
    pub compression: bool,
    /// Import again as new nodes when a matching receipt's record is unreadable.
    pub repair: bool,
    pub device_name: String,
    /// Opt-in: send the sole small chunk of single-chunk files with
    /// `POST /v1/blobs/batch` when the server advertises `batch_blobs`.
    /// Any batch failure falls back to individual PUTs for the rest of the run.
    pub batch_small: bool,
}
impl Default for ImportOptions {
    fn default() -> Self {
        Self {
            to: "/".into(),
            jobs: 16,
            thumbnails: true,
            compression: true,
            repair: false,
            device_name: "ssync".into(),
            batch_small: false,
        }
    }
}

#[derive(Debug, Default)]
pub struct ImportReport {
    pub imported_files: u64,
    pub unchanged_files: u64,
    pub created_directories: u64,
    pub thumbnail_failures: u64,
    /// Symlinks and special files (not failures).
    pub skipped: PathIssues,
    /// Invalid names, unstable or unreadable sources. CLI should exit nonzero after reporting.
    pub failed: PathIssues,
    /// Rejected/replayed records, invalid ops and device-counter warnings during replay.
    pub warnings: Vec<String>,
}
impl ImportReport {
    pub fn is_success(&self) -> bool {
        self.failed.is_empty()
    }
}

use crate::replay::{Names, ReplayStore, Target};
use unicode_normalization::UnicodeNormalization;
struct History {
    head: u64,
    counter: u64,
    names: Names,
    store: ReplayStore,
}

/// Source root pinned before the CLI waits for credentials or a remote header.
/// An observed regular-file replacement defers ENOTDIR until the unlocked
/// session can fence receipts; it is never admitted as an import directory.
pub struct ImportSource(std::result::Result<Source, crate::source::FailedRoot>);

impl ImportSource {
    pub fn open(path: &Path) -> Result<Self> {
        Source::open(path).map(Self)
    }

    /// Root path and observed identity for overlap checks before opening vault state.
    /// A directory keeps its caller-visible path; a witnessed file uses its verified
    /// canonical leaf (the directory-style argument itself need not be stat-able).
    pub fn state_check_root(&self) -> Result<(&Path, std::fs::Metadata)> {
        Ok(match &self.0 {
            Ok(source) => (&source.named, source.dir.metadata()?),
            Err(root) => (&root.path, root.metadata.clone()),
        })
    }

    fn admit(self, dir: &Path, vault: Id, key: &ssync_format::LocalKey) -> Result<Source> {
        match self.0 {
            Ok(source) => Ok(source),
            Err(root) => root.reject(dir, vault, key),
        }
    }

    /// Validate writer.db offline, then authenticate the remote against the unlocked vault.
    pub fn import_with_session(
        self,
        remote: &dyn crate::WriterTransport,
        master: &ssync_format::MasterKey,
        vault: Id,
        state_dir: &Path,
        options: &ImportOptions,
        progress: impl Fn(&Progress) + Sync,
    ) -> Result<ImportReport> {
        let dest = options.destination()?;
        let key = master.local_key();
        let source = self.admit(state_dir, vault, &key)?;
        measured(&progress, |meter| {
            let state = State::open(&source.separate_state(state_dir)?, vault, &key)?;
            let writer = Writer::join_with_master_key(remote, master, &vault)?;
            writer.import_into(source, state, options, &dest, meter)
        })
    }
}

impl Writer<'_> {
    fn replay(
        &self,
        state: &State,
        dest: &[String],
        authenticated: &mut crate::journal::Authenticated,
        warnings: &mut Vec<String>,
    ) -> Result<History> {
        let mut store = ReplayStore::open(state.state_dir(), &self.local_key)?;
        authenticated.records = store.records();
        let mut counters = HashMap::<Id, u64>::new();
        let mut head = 0u64;
        let mut advertised = 0;
        loop {
            let page = self.remote.read_log(head, 256, 8 << 20)?;
            if page.head_seq < advertised {
                return Err(
                    RemoteError::Protocol("log head decreased during replay".into()).into(),
                );
            }
            advertised = page.head_seq;
            if page.head_seq < head || (page.entries.is_empty() && page.head_seq != head) {
                return Err(RemoteError::Protocol("incomplete log page".into()).into());
            }
            for entry in page.entries {
                if head.checked_add(1) != Some(entry.seq) || entry.seq > page.head_seq {
                    return Err(RemoteError::Protocol("nonconsecutive log".into()).into());
                }
                head = entry.seq;
                let record =
                    match open_record(&self.log_key, &self.vault, &entry.record_id, &entry.payload)
                    {
                        Ok(r) => r,
                        Err(e) => {
                            // Remember the first failed claim only as a fallback diagnosis.
                            if let Some(seen) = authenticated.pending.get_mut(&entry.record_id) {
                                seen.get_or_insert_with(|| {
                                    (head, *blake3::hash(&entry.payload).as_bytes())
                                });
                            }
                            warnings.push(format!("seq {head}: {e}"));
                            continue;
                        }
                    };
                if !store.record(head, entry.record_id)? {
                    warnings.push(format!("seq {head}: repeated record id"));
                    continue;
                }
                if let Ok(id) = Id::try_from(record.device_id.as_slice()) {
                    let last = counters.entry(id).or_default();
                    let check = check_device_counter(Some(*last), record.device_counter);
                    if check != CounterCheck::Next {
                        warnings.push(format!("seq {head}: device counter {check:?}"));
                    }
                    *last = (*last).max(record.device_counter);
                } else {
                    warnings.push(format!("seq {head}: invalid device id"));
                }
                if let Some(seen) = authenticated.pending.get_mut(&entry.record_id) {
                    *seen = Some((head, *blake3::hash(&entry.payload).as_bytes()));
                }
                for outcome in apply_record(&mut store, head, &record)
                    .map_err(|e| Error::State(e.to_string()))?
                {
                    if let OpOutcome::Invalid(reason) = outcome {
                        warnings.push(format!("seq {head}: invalid op {reason:?}"));
                    }
                }
            }
            if head == page.head_seq {
                break;
            }
        }
        let names = store.names(dest)?;
        Ok(History {
            head,
            counter: counters.get(&state.device).copied().unwrap_or(0),
            names,
            store,
        })
    }

    /// Import the *contents* of `local_dir` under `options.to`. Safe to retry with the same
    /// state directory after an interruption or `HeadMismatch`. Check `report.is_success()`
    /// even on `Ok`. Progress callbacks are serialized; they may run on the heartbeat thread.
    pub fn import(
        &self,
        local_dir: &Path,
        state_dir: &Path,
        options: &ImportOptions,
        progress: impl Fn(&Progress) + Sync,
    ) -> Result<ImportReport> {
        let dest = options.destination()?;
        let source =
            ImportSource::open(local_dir)?.admit(state_dir, self.vault, &self.local_key)?;
        measured(&progress, |meter| {
            let state = State::open(
                &source.separate_state(state_dir)?,
                self.vault,
                &self.local_key,
            )?;
            self.import_into(source, state, options, &dest, meter)
        })
    }
}

impl ImportOptions {
    fn destination(&self) -> Result<Vec<String>> {
        if self.jobs == 0 || !self.to.starts_with('/') {
            return Err(Error::Argument(
                "jobs must be positive and --to must be absolute".into(),
            ));
        }
        if self.device_name.len() >= MAX_RECORD_PLAINTEXT {
            return Err(Error::Argument(
                "device name cannot fit in a v1 record".into(),
            ));
        }
        Ok(self
            .to
            .split('/')
            .filter(|s| !s.is_empty())
            .map(|name| name.nfc().collect::<String>())
            .collect())
    }
}

impl Writer<'_> {
    pub(crate) fn import_into(
        &self,
        source: Source,
        mut state: State,
        opts: &ImportOptions,
        dest: &[String],
        meter: &Meter<'_>,
    ) -> Result<ImportReport> {
        crate::check_interrupt(self.stop)?;
        let snapshot = state.snapshot(&self.local_key)?;
        let result = self.import_checked(source, &mut state, opts, dest, meter);
        // Drop the last Records clone so the unlinked replay scratch closes before rollback/cleanup.
        state.authenticated = Default::default();
        let result = if matches!(result, Err(Error::FallingHead)) {
            state.restore_snapshot(&snapshot, &self.local_key)?;
            Err(RemoteError::Protocol("log head decreased during import".into()).into())
        } else {
            result
        };
        drop(snapshot);
        state.discard_if_settled()?;
        result
    }
    fn import_checked(
        &self,
        source: Source,
        state: &mut State,
        opts: &ImportOptions,
        dest: &[String],
        meter: &Meter<'_>,
    ) -> Result<ImportReport> {
        let mut report = ImportReport::default();
        let tree = std::sync::Arc::new(source.scan(&mut report, state, &self.local_key)?);
        meter.update(|p| {
            p.totals_known = true;
            p.files_total = tree.file_count() as u64;
            p.bytes_total = tree.bytes_total();
        });
        let mut authenticated = crate::journal::Authenticated {
            pending: state.pending_ids()?,
            repair: opts.repair,
            ..Default::default()
        };
        let mut history =
            self.replay(&state, dest, &mut authenticated, &mut report.warnings)?;
        state.answer(history.head)?;
        state.authenticated = authenticated.into();
        preflight(&history.names, dest)?;
        state.reconcile(self, history.head, meter)?;
        history.counter = history.counter.max(state.confirmed_counter()?);
        let mut batch = Batch::new(
            self,
            state,
            opts,
            history,
            meter,
            FolderPaths::new(&source, &tree, dest),
        )?;
        let mut parent = Branch {
            id: ROOT_ID,
            route: [0; 32],
            scope: ROOT_ID,
            blocked: None,
        };
        for (index, name) in dest.iter().enumerate() {
            let (stored, found) = match batch
                .history
                .names
                .requested
                .get(&(parent.id, name.clone()))
            {
                Some(Target::Directory(id, stored)) => (stored.clone(), Some(*id)),
                _ => (name.clone(), None),
            };
            let place = Place::Explicit(index + 1);
            parent = batch.directory(parent, &stored, place, 0, found)?;
            // The whole prefix resolved in authenticated replay. A move (including
            // of an ancestor) can put an older node here without changing its birth.
            if parent.blocked.is_none() && Some(parent.id) == found {
                parent.blocked = batch.state.revisit_folder(
                    FolderWitness::Explicit(index + 1),
                    parent.route,
                    &mut batch.folder_paths,
                )?;
            }
            if let Some(seq) = parent.blocked {
                report
                    .failed
                    .push(PathIssue::new(&source.root, folder_reason(seq)));
            }
        }
        let mut any_blocked = parent.blocked.is_some();
        let mut paths = vec![parent];
        for dir_idx in 0..tree.dir_count() {
            let dir = tree.dir(dir_idx)?;
            let parent = paths[dir.parent];
            let name = dir.name();
            let found = batch
                .history
                .names
                .folders
                .get(&(parent.id, name.clone()))
                .copied();
            let branch = batch.directory(
                parent,
                &name,
                Place::Scanned(paths.len()),
                millis(dir.stamp.ns),
                found,
            )?;
            if let Some(seq) = branch.blocked {
                report
                    .failed
                    .entry(&tree, paths.len() - 1, folder_reason(seq));
                any_blocked = true;
            }
            paths.push(branch);
        }
        if any_blocked {
            report
                .failed
                .blocked(&mut report.skipped, |i| paths[i].blocked);
        }
        // Every folder now has a durable id. In-progress file state is scoped to that parent.
        batch.flush()?;
        // Only beyond the 8 MiB tier is the negotiated framing needed; don't probe otherwise.
        let framed =
            tree.has_framed_file() && self.remote.stats()?.has_capability("blob_16m_framed");
        batch.framed = framed;
        let mut resume_ids = Vec::new();
        if batch.state.has_resume_chunks()? {
            for file_idx in 0..tree.file_count() {
                let f = tree.file(file_idx)?;
                crate::check_interrupt(self.stop)?;
                let branch = paths[f.parent];
                if branch.blocked.is_some() || batch.invalid_dirs.contains(&branch.id) {
                    continue;
                }
                let loc = tree.locate(&source, &f)?;
                let destination = Destination {
                    node: branch.id,
                    route: branch.route,
                };
                let ids =
                    batch
                        .state
                        .resume_chunks(destination, &source.root.join(&loc.rel), f.stamp)?;
                if !ids.is_empty() && f.stamp.change_ns != 0 && loc.matches(f.stamp).is_ok() {
                    resume_ids.extend(ids);
                }
            }
        }
        let resume = crate::upload::probe_resume(self.remote, self.stop, resume_ids)?;
        let batching = opts.batch_small
            && tree.file_count() > 1
            && self.remote.stats()?.has_capability("batch_blobs");
        let files = Files {
            vault: self.vault,
            framed,
            source: &source,
            resume,
            // With previews disabled an empty obligation catalogue stays empty for
            // the whole run. Don't queue a journal transaction per small file to poll it.
            check_thumbnail_journal: opts.thumbnails || batch.state.has_made_thumbnails()?,
            remote: self.remote,
            uploads: crate::upload::Uploads::new(self.remote, self.stop).with_batching(batching),
            opts,
            meter,
            pool: rayon::ThreadPoolBuilder::new()
                .num_threads(opts.jobs.min(32).min(tree.file_count()).max(1))
                .build()
                .map_err(|e| Error::State(format!("cannot start file workers: {e}")))?,
            decoders: crate::media::DecodeBudget::new(),
            buffers: crate::budget::Budget::new(
                4 * u64::from(ssync_format::blob::WRITER_CHUNK_SIZE),
            ),
        };
        // Give the pool a backlog of small files: one slow preview or PUT needn't idle the
        // other workers at every jobs-sized barrier. Keep large FileInfo results bounded by
        // the original cohort size. The number of workers and byte budgets do not change.
        let jobs = opts.jobs.min(32);
        let total_files = tree.file_count();
        let mut cursor = 0usize;
        while cursor < total_files {
            let window = (jobs * 4).min(total_files - cursor);
            let group = tree.file_slice(cursor, window)?;
            let small = group
                .iter()
                .take_while(|f| f.stamp.size <= u64::from(ssync_format::blob::WRITER_CHUNK_SIZE))
                .count();
            let first = tree.dir_count() + cursor;
            let take = small.max(jobs.min(group.len()));
            let mut witness_bytes = 0;
            let mut work = Vec::new();
            for (index, f) in (first..).zip(group.iter().take(take)) {
                // One exceptional path may exceed the budget on its own. Never retain a
                // cohort of such paths (also bound simultaneous worker/progress copies).
                if witness_bytes >= 4 << 20 {
                    break;
                }
                cursor += 1;
                let loc = tree.locate(&source, f)?;
                witness_bytes += loc.rel.capacity()
                    + loc.chain.capacity()
                    + loc.root.capacity()
                    + loc.canonical.capacity();
                let branch = paths[f.parent];
                if batch.invalid_dirs.contains(&branch.id) {
                    report.failed.entry(
                        &tree,
                        index,
                        "source directory changed before append".into(),
                    );
                    crate::progress::FileProgress::new(meter, &loc.rel, f.stamp.size).finish();
                } else if let Some(seq) = branch.blocked {
                    let mut reason = folder_reason(seq);
                    if branch.id != ROOT_ID
                        && let Some(bad) = batch.state.unavailable_file(
                            branch.id,
                            &source.root.join(&loc.rel),
                            f.stamp,
                        )?
                    {
                        reason.push_str(&format!("; file record seq {bad} also unavailable"));
                    }
                    report.failed.entry(&tree, index, reason);
                    crate::progress::FileProgress::new(meter, &loc.rel, f.stamp.size).finish();
                } else {
                    work.push(Work {
                        index,
                        file: f,
                        loc,
                        parent: Destination {
                            node: branch.id,
                            route: branch.route,
                        },
                    });
                }
            }
            if work.is_empty() {
                continue;
            }
            let before_planning = batch.state.change_count();
            let results = files.group(batch.state, &work)?;
            for (
                Work {
                    index,
                    file: f,
                    loc,
                    parent,
                    ..
                },
                result,
            ) in work.into_iter().zip(results)
            {
                match result {
                    Ok(Checked::Unchanged(stamp, skip)) => {
                        if let Err(change) = loc.matches(stamp) {
                            batch.state.record_change(change)?;
                            report.failed.entry(
                                &tree,
                                index,
                                "source changed before unchanged decision".into(),
                            );
                        } else if batch.state.current_skip(skip, before_planning)? {
                            report.unchanged_files += 1;
                        } else {
                            report.failed.entry(
                                &tree,
                                index,
                                "unchanged receipt predates a failed source check".into(),
                            );
                        }
                    }
                    Ok(Checked::Upload(
                        stamp,
                        Prepared {
                            src,
                            info,
                            thumb_failed,
                        },
                    )) => {
                        let node = batch.id()?;
                        let put = PutNode {
                            id: node.to_vec(),
                            parent_id: parent.node.to_vec(),
                            name: f.name(),
                            kind: NodeKind::File as i32,
                            mtime_ms: millis(stamp.ns),
                            base_seq: 0,
                            file: Some(info),
                        };
                        if batch.add(
                            Op::put(put),
                            Some(Receipt {
                                src,
                                parent: parent.node,
                                route: parent.route,
                                stamp,
                                node,
                                index: index - tree.dir_count(),
                            }),
                        )? {
                            report.imported_files += 1;
                            report.thumbnail_failures += u64::from(thumb_failed);
                        } else {
                            report.failed.entry(
                                &tree,
                                index,
                                "FileInfo exceeds record size limit".into(),
                            );
                        }
                    }
                    Err(Problem::Changed) => {
                        report
                            .failed
                            .entry(&tree, index, "source changed on both attempts".into())
                    }
                    Err(Problem::Source(e)) => report.failed.entry(&tree, index, e),
                    Err(Problem::Fatal(e)) => return Err(e),
                }
            }
        }
        batch.flush()?;
        report.created_directories = batch.created;
        report.imported_files -= batch.failed.len() as u64;
        for issue in batch.failed.iter().chain(batch.failed_folders.iter()) {
            report.failed.push(issue);
        }
        batch
            .state
            .report_damage(&source.root, &mut report.failed)?;
        Ok(report)
    }
}

fn preflight(names: &Names, dest: &[String]) -> Result<()> {
    let mut parent = Some(ROOT_ID);
    for name in dest {
        parent = match parent.and_then(|id| names.requested.get(&(id, name.clone()))) {
            Some(Target::Directory(id, _)) => Some(*id),
            Some(Target::File) => return Err(Error::Argument("--to component is a file".into())),
            Some(Target::Ambiguous) => {
                return Err(Error::Argument("ambiguous --to display name".into()));
            }
            None if is_valid_name(name) => None,
            None => return Err(Error::Argument("invalid remote directory name".into())),
        };
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Branch {
    // File receipts always use the actual node. Only folder damage follows a repaired route.
    id: Id,
    route: ssync_format::Hash,
    scope: Id,
    blocked: Option<u64>,
}

fn folder_reason(seq: u64) -> String {
    format!("seq {seq}: folder record unavailable or unauthenticated (use --repair)")
}

fn millis(ns: i128) -> i64 {
    ns.div_euclid(1_000_000)
        .clamp(i64::MIN.into(), i64::MAX.into()) as i64
}
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|t| t.as_millis() as i64)
        .unwrap_or(0)
}

struct Batch<'a, 'r> {
    writer: &'a Writer<'r>,
    state: &'a mut State,
    history: History,
    meter: &'a Meter<'a>,
    record: LogRecord,
    plaintext_len: usize,
    /// Negotiated `blob_16m_framed` used to seal records carrying v2 entries.
    framed: bool,
    receipts: Vec<Receipt>,
    folders: Vec<Folder>,
    folder_paths: FolderPaths<'a>,
    created: u64,
    failed: PathIssues,
    failed_folders: PathIssues,
    invalid_dirs: HashSet<Id>,
}
impl<'a, 'r> Batch<'a, 'r> {
    fn new(
        writer: &'a Writer<'r>,
        state: &'a mut State,
        opts: &ImportOptions,
        history: History,
        meter: &'a Meter<'a>,
        folder_paths: FolderPaths<'a>,
    ) -> Result<Self> {
        let record = LogRecord {
            device_id: state.device.to_vec(),
            device_counter: history
                .counter
                .checked_add(1)
                .ok_or_else(|| Error::State("device counter exhausted".into()))?,
            created_at_ms: now_ms(),
            device_name: opts.device_name.clone(),
            ops: vec![],
        };
        Ok(Self {
            writer,
            state,
            meter,
            history,
            plaintext_len: record.encoded_len(),
            framed: false,
            record,
            receipts: vec![],
            folders: vec![],
            folder_paths,
            created: 0,
            failed: PathIssues::default(),
            failed_folders: PathIssues::default(),
            invalid_dirs: HashSet::new(),
        })
    }
    fn id(&mut self) -> Result<Id> {
        loop {
            let id = random_id()?;
            if self.history.store.claim(id)? {
                return Ok(id);
            }
        }
    }
    fn directory(
        &mut self,
        parent: Branch,
        name: &str,
        place: Place,
        mtime_ms: i64,
        found: Option<Id>,
    ) -> Result<Branch> {
        // A scan mirrors a stored name. Its own unreadable creation blocks that
        // name even if replay now shows a different node. An explicit, resolved
        // --to component selects just that node (also when display ranks shift).
        if parent.blocked.is_some() && parent.scope == ROOT_ID {
            // No known predecessor for this subtree. Do not accidentally query root memory.
            return Ok(parent);
        }
        let route = self.folder_paths.child_route(parent.route, name, place);
        let mut found = found;
        let history =
            if matches!(place, Place::Scanned(_)) || found.is_none() || parent.blocked.is_some() {
                self.state.folder(parent.scope, name)?
            } else {
                None
            };
        // A damaged pending folder is a negative witness, not a creation
        // pointer. Only a later confirmed creation can replace it.
        let damage = if parent.blocked.is_none()
            && (matches!(place, Place::Scanned(_)) || found.is_none())
        {
            let damage = self
                .state
                .route_damage(route, place, &mut self.folder_paths)?
                .or(self.state.folder_damage(parent.scope, name)?);
            match damage {
                Some((seq, _)) => {
                    let supersedes = match &history {
                        Some(m) => {
                            m.seq > seq
                                && self.state.authenticated.records.get(m.seq)? == Some(m.record)
                        }
                        None => false,
                    };
                    if supersedes {
                        None
                    } else {
                        damage
                    }
                }
                None => None,
            }
        } else {
            None
        };
        if damage.is_some() {
            found = None;
        } else if let Some(m) = &history {
            if self.state.authenticated.records.get(m.seq)? != Some(m.record) {
                found = None;
            } else if let Some(others) = self.history.names.namesakes.get(&(parent.id, name.into()))
            {
                // After repair the new creation can be the second visible namesake.
                for id in others {
                    if self.state.node_memory(*id)?.as_ref() == Some(m) {
                        found = Some(*id);
                        break;
                    }
                }
            }
        }
        let memory = match found {
            Some(id) if parent.blocked.is_none() => self.state.node_memory(id)?,
            _ => history,
        };
        let unreadable = match &memory {
            Some(m) if self.state.authenticated.records.get(m.seq)? != Some(m.record) => Some(m),
            _ => None,
        };
        let predecessor = damage.or_else(|| unreadable.map(|m| (m.seq, m.scope)));
        if let Some(seq) = parent.blocked.or_else(|| {
            predecessor
                .filter(|_| !self.state.authenticated.repair)
                .map(|p| p.0)
        }) {
            return Ok(Branch {
                id: memory.as_ref().map_or(ROOT_ID, |m| m.node),
                route,
                scope: predecessor
                    .map_or_else(|| memory.as_ref().map_or(ROOT_ID, |m| m.scope), |p| p.1),
                blocked: Some(seq),
            });
        }
        if let Some(id) = found
            && predecessor.is_none()
        {
            let mut blocked = None;
            if let Some(m) = &memory
                && matches!(place, Place::Scanned(_))
            {
                blocked = self.state.revisit_folder(
                    FolderWitness::Creation(place, m.seq),
                    route,
                    &mut self.folder_paths,
                )?;
            }
            return Ok(Branch {
                id,
                route,
                scope: memory.map_or(id, |m| m.scope),
                blocked,
            });
        }
        let parent_scope = parent.scope;
        let parent = parent.id;
        let address = (parent, name.to_owned());
        let id = self.id()?;
        let op = Op::put(PutNode {
            id: id.to_vec(),
            parent_id: parent.to_vec(),
            name: name.into(),
            kind: NodeKind::Dir as i32,
            mtime_ms,
            ..Default::default()
        });
        if !self.add(op, None)? {
            return Err(Error::State("directory exceeds record size".into()));
        }
        self.history.names.folders.insert(address, id);
        let scope = predecessor.map_or(id, |p| p.1);
        self.folders.push(Folder {
            parent_id: parent,
            route,
            node: id,
            parent_scope,
            scope,
            name: name.into(),
            place,
        });
        self.created += 1;
        Ok(Branch {
            id,
            route,
            scope,
            blocked: None,
        })
    }
    fn add(&mut self, op: Op, receipt: Option<Receipt>) -> Result<bool> {
        let extra = prost::encoding::message::encoded_len(5, &op);
        if self.record.ops.len() == MAX_OPS_PER_RECORD
            || self.plaintext_len + extra > MAX_RECORD_PLAINTEXT
        {
            self.flush()?;
        }
        let limit = if matches!(&op.kind, Some(ssync_format::record::op::Kind::Put(p))
            if p.file.as_ref().is_some_and(|f| f.uses_v2_envelope()))
        {
            // A manifest beyond the v1 budget is published by itself. Source
            // fencing may remove it, but cannot strand an oversized v1 suffix.
            MAX_RECORD_PLAINTEXT_V2
        } else {
            MAX_RECORD_PLAINTEXT
        };
        if self.plaintext_len + extra > limit {
            return Ok(false);
        }
        self.plaintext_len += extra;
        self.record.ops.push(op);
        if let Some(r) = receipt {
            self.receipts.push(r);
        }
        Ok(true)
    }
    // A later worker may have made a preview for the same hash after this
    // file was prepared. Only the coordinator can post, and workers have
    // joined before flush, so the catalogue here is stable through the POST.
    fn reject_missing_previews(&mut self) -> Result<()> {
        if self.receipts.is_empty() || !self.state.has_made_thumbnails()? {
            return Ok(());
        }
        let mut missing = HashSet::new();
        for op in &self.record.ops {
            if let Some(ssync_format::record::op::Kind::Put(p)) = &op.kind
                && let Some(f) = &p.file
                && f.thumb.is_none()
                && self.state.requires_preview(&f.content_hash)?
            {
                missing.insert(p.id.clone());
            }
        }
        for r in &self.receipts {
            if missing.contains(r.node.as_slice()) {
                self.failed.push(PathIssue::new(
                    self.folder_paths.file(r.index)?.rel,
                    "a preview made for these bytes is missing",
                ));
            }
        }
        self.receipts
            .retain(|r| !missing.contains(r.node.as_slice()));
        self.record.ops.retain(|op| !matches!(&op.kind, Some(ssync_format::record::op::Kind::Put(p)) if missing.contains(&p.id)));
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        self.reject_missing_previews()?;
        let (id, bytes) = loop {
            if self.record.ops.is_empty() {
                self.plaintext_len = self.record.encoded_len();
                return Ok(());
            }
            let id = random_id()?;
            let bytes = if self.record.requires_v2_writer() {
                seal_record_v2(
                    &self.writer.log_key,
                    &self.writer.vault,
                    &id,
                    &self.record,
                    self.framed,
                )?
            } else {
                seal_record(&self.writer.log_key, &self.writer.vault, &id, &self.record)?
            };
            let fenced = self.state.prepare(
                id,
                self.history.head,
                &bytes,
                &self.receipts,
                &self.folders,
                &mut self.folder_paths,
            )?;
            // Check the witnesses *after* fsync. Rebuild a smaller record, with a new id,
            // when any witness changed. No source check followed by backoff, HEAD or fsync.
            let mut stale = HashSet::new();
            for f in &self.folders {
                let Some(loc) = self.folder_paths.location(f.place)? else {
                    continue;
                };
                let check = loc.still_directory();
                if self.invalid_dirs.contains(&f.parent_id) || check.is_err() {
                    if let Err(change) = check {
                        self.state.record_change(change)?;
                    }
                    self.invalid_dirs.insert(f.node);
                    stale.insert(f.node.to_vec());
                    self.failed_folders.push(PathIssue::new(
                        loc.rel,
                        "source directory changed before append",
                    ));
                    self.created -= 1;
                }
            }
            for r in &self.receipts {
                let loc = self.folder_paths.file(r.index)?;
                let check = loc.matches(r.stamp);
                if check.is_err() || fenced.contains(&r.src) {
                    if let Err(change) = check {
                        self.state.record_change(change)?;
                    }
                    self.failed
                        .push(PathIssue::new(&loc.rel, "source changed before append"));
                    stale.insert(r.node.to_vec());
                }
            }
            if stale.is_empty() {
                break (id, bytes);
            }
            self.folders.retain(|f| !stale.contains(f.node.as_slice()));
            self.receipts.retain(|r| !stale.contains(r.node.as_slice()));
            self.state.forget(id, None)?; // witnesses changed: nothing was sent
            self.record.ops.retain(|op| !matches!(&op.kind,Some(ssync_format::record::op::Kind::Put(p)) if stale.contains(&p.id)));
        };
        crate::check_interrupt(self.writer.stop)?;
        let seq = match self
            .writer
            .commits
            .append_log(&id, &bytes, Some(self.history.head))
        {
            Err(RemoteError::HeadMismatch { head }) if head < self.history.head => {
                #[cfg(test)]
                State::retreat_cut();
                return Err(Error::FallingHead);
            }
            Err(e @ RemoteError::HeadMismatch { head }) => {
                self.state.forget(id, Some(head))?;
                return Err(e.into());
            }
            r => r?,
        };
        if self.history.head.checked_add(1) != Some(seq) {
            return Err(RemoteError::Protocol("wrong append seq".into()).into());
        }
        self.state.answer(seq)?;
        let confirmed = self.state.acknowledge(
            id,
            seq,
            &self.record,
            self.receipts.iter().map(|r| {
                let loc = self.folder_paths.file(r.index)?;
                Ok((r.src, r.node, loc.matches(r.stamp)))
            }),
            self.meter,
        )?;
        for r in &self.receipts {
            if !confirmed.contains(&r.node) {
                self.failed.push(PathIssue::new(
                    self.folder_paths.file(r.index)?.rel,
                    "source changed before acknowledgement",
                ));
            }
        }
        self.record.ops.clear();
        self.folders.clear();
        self.history.head = seq;
        self.receipts.clear();
        self.record.device_counter = self
            .record
            .device_counter
            .checked_add(1)
            .ok_or_else(|| Error::State("device counter exhausted".into()))?;
        self.record.created_at_ms = now_ms();
        self.plaintext_len = self.record.encoded_len();
        Ok(())
    }
}

#[cfg(test)]
mod folder_test;

#[cfg(test)]
mod file_test;
