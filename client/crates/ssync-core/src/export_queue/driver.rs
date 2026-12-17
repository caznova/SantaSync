//! Export driver. Drains queued jobs in focus order: feeds one bounded
//! page of the directory walk, runs one page of pending entries, repeats until
//! the walk is complete and no entry is pending, then publishes. Each entry is
//! written through a bounded ordered read-ahead window; every window is fsynced
//! before its digest is journaled, so a restart trusts exactly the journaled
//! prefix (re-hashed on reopen) and refetches nothing else. The whole file is
//! verified against the bound version's content hash before a no-replace rename
//! puts it under its final name, and a tree appears under its name only when
//! every entry is complete.
//!
//! Failure classes: a changed or vanished source fails only its entry; a
//! destination or staging object that no longer matches its journaled identity
//! fails the job; lock, cancellation, policy and network failures fail the call
//! and leave the job `Queued` with its journal.
use super::store::{self, Entry, Job};
use super::{ExportKind, dest, valid_output_name};
use crate::{
    CancelToken, NodeKind, QueueKind, Request, Result, SsyncError, TransferProgress, TransferState,
    Vault,
    blobs::{FetchError, Part},
    work,
};
use ssync_format::{self as fmt, Hash};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

/// Concurrent chunk fetches per entry: the read-ahead window bounds memory to
/// `WORKERS` plaintext chunks, like `export_file_parallel`.
const WORKERS: u64 = 4;
/// Pending entries selected per page.
const ENTRIES: u32 = 16;
/// Prefix re-check read size.
const VERIFY_PAGE: usize = 1 << 20;

enum Fail {
    /// Only this entry failed.
    Entry(SsyncError),
    /// The job failed; its journal and staging stay for inspection or resume.
    Job(SsyncError),
    /// The call fails; the job returns to `Queued` with its journal.
    Call(SsyncError),
    /// Focus changed and another job now ranks first.
    Yield,
}
impl From<SsyncError> for Fail {
    fn from(e: SsyncError) -> Self {
        Fail::Call(e)
    }
}
impl From<FetchError> for Fail {
    fn from(e: FetchError) -> Self {
        match e {
            FetchError::File(e) => Fail::Entry(e),
            FetchError::Call(e) => Fail::Call(e),
        }
    }
}
impl From<fmt::Error> for Fail {
    fn from(e: fmt::Error) -> Self {
        Fail::Call(e.into())
    }
}
impl From<rusqlite::Error> for Fail {
    fn from(e: rusqlite::Error) -> Self {
        Fail::Call(e.into())
    }
}
impl From<std::io::Error> for Fail {
    fn from(e: std::io::Error) -> Self {
        Fail::Call(e.into())
    }
}
type Fall<T> = std::result::Result<T, Fail>;

fn source_changed() -> SsyncError {
    SsyncError::InvalidArgument("export source changed".into())
}
fn hash_mismatch() -> SsyncError {
    SsyncError::Corrupt("export content hash mismatch".into())
}

/// Where an entry writes: its directory handle and, for a tree, the vault
/// directory the entry must still belong to.
struct Target {
    dir: File,
    parent: Option<ssync_format::Id>,
}

struct Turn<'a> {
    id: u64,
    generation: u64,
    cancel: &'a CancelToken,
}

impl Turn<'_> {
    fn boundary(&mut self, vault: &Vault, request: &Request) -> Fall<()> {
        self.cancel.check()?;
        let (folder, generation) = vault.export_focus(request)?;
        if generation != self.generation {
            self.generation = generation;
            let next = vault.query_for(request, |db, _| store::next_ready(db, folder))?;
            if next.is_some_and(|id| id != self.id) {
                return Err(Fail::Yield);
            }
        }
        Ok(())
    }
}

impl Vault {
    fn export_focus(&self, request: &Request) -> Result<(Option<fmt::Id>, u64)> {
        let session = self.resume(request)?;
        Ok((session.focus.folder, session.focus.generation))
    }

    pub(super) fn run_exports(
        &self,
        request: &Request,
        max_jobs: u32,
        progress: &dyn TransferProgress,
        cancel: &CancelToken,
    ) -> Result<u32> {
        cancel.check()?;
        let lane = self.resume(request)?.export_lane.clone();
        let _driver = store::try_lane(&lane)?;
        // Sockets of this run are interrupted by lock and by cancellation.
        let stop = Arc::new(ssync_net::TransportInterrupt::new());
        cancel.register(&stop)?;
        self.resume(request)?.transfers.0.register(&stop)?;
        let mut request = request.clone();
        if let Some(remote) = request.remote.disposable(stop) {
            request.remote = remote;
        }
        let request = &request;
        let mut completed = 0u32;
        let mut settled = 0;
        let mut yields = 0;
        while settled < max_jobs {
            cancel.check()?;
            let (folder, generation) = self.export_focus(request)?;
            let Some(id) = self.query_for(request, |db, _| store::next_ready(db, folder))? else {
                return Ok(completed);
            };
            // `set_state(Running)` commits inside `work`, so a lock that lands
            // after that commit still fails this journal call with the row
            // durably `Running`. The flag is set only once the UPDATE's
            // transaction has committed, and marks the pre-commit failures
            // (lock before the writer started, cancellation, SQL error) that
            // leave the row `Queued` and must not record a cleanup diagnostic.
            let committed = Arc::new(AtomicBool::new(false));
            let mark = committed.clone();
            let running = self.journal(request, id, move |db| {
                store::set_state(db, id, TransferState::Running, None, false)
                    .map(|()| mark.store(true, Ordering::Release))
            });
            let job = running.and_then(|()| {
                self.query_for(request, |db, _| store::job(db, id))?
                    .ok_or(SsyncError::NotFound)
            });
            let job = match job {
                Ok(job) => job,
                Err(e) => {
                    // Same reset contract as `Fail::Call`, but only for a
                    // committed `Running` row: the export lane is still held
                    // here and the reset journal re-checks the session, so it
                    // never touches a newer session or a state past `Running`.
                    // The primary error is preserved either way.
                    if committed.load(Ordering::Acquire) {
                        self.requeue_after(request, id, &e);
                    }
                    return Err(e);
                }
            };
            let mut turn = Turn {
                id,
                generation,
                cancel,
            };
            match self.drive_job(request, job, progress, &mut turn) {
                Ok(()) => {
                    self.clear_queue_cleanup_diagnostic_owned(request, QueueKind::Export);
                    if self.query_for(request, |db, _| store::state(db, id))?
                        == Some(TransferState::Done)
                    {
                        completed += 1;
                    }
                }
                Err(Fail::Job(e)) => {
                    self.leave_running(request, id, TransferState::Failed, Some(e.to_string()))?;
                }
                Err(Fail::Call(e)) => {
                    // The journal keeps every fsynced prefix; the next run adopts the job.
                    self.requeue_after(request, id, &e);
                    return Err(e);
                }
                Err(Fail::Yield) => {
                    self.leave_running(request, id, TransferState::Queued, None)?;
                    // A yield does not spend a job slot, but continuous navigation
                    // must not keep the caller in the driver indefinitely.
                    yields += 1;
                    if yields > max_jobs {
                        break;
                    }
                    continue;
                }
                Err(Fail::Entry(_)) => unreachable!("entry failures settle in their row"),
            }
            settled += 1;
        }
        Ok(completed)
    }

    /// Attempts to requeue all `Running` export rows under the export lane,
    /// leaving every other state untouched. Records cleanup failure separately
    /// from `primary`.
    fn requeue_after(&self, request: &Request, id: u64, primary: &SsyncError) {
        match self.journal(request, id, store::requeue_running) {
            Ok(()) => self.clear_queue_cleanup_diagnostic_owned(request, QueueKind::Export),
            Err(cleanup_err) => self.record_queue_cleanup_failure_owned(
                request,
                QueueKind::Export,
                primary,
                &cleanup_err,
            ),
        }
    }

    /// Writes the job's `Running -> to` transition. A write refused before its
    /// commit would strand the row `Running`, so it gets the same reset as
    /// `Fail::Call`; one that failed only after committing already holds `to`
    /// and is left alone. The write's own error is returned either way.
    fn leave_running(
        &self,
        request: &Request,
        id: u64,
        to: TransferState,
        error: Option<String>,
    ) -> Result<()> {
        let committed = Arc::new(AtomicBool::new(false));
        let mark = committed.clone();
        let res = self.journal(request, id, move |db| {
            store::set_state(db, id, to, error.as_deref(), false)
                .map(|()| mark.store(true, Ordering::Release))
        });
        match &res {
            Err(e) if !committed.load(Ordering::Acquire) => self.requeue_after(request, id, e),
            _ => self.clear_queue_cleanup_diagnostic_owned(request, QueueKind::Export),
        }
        res
    }

    /// One journal write as the only writer, like every other mutation.
    fn journal<T: Send + 'static>(
        &self,
        request: &Request,
        _job: u64,
        f: impl FnOnce(&mut rusqlite::Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.work(
            request,
            |_| Ok(()),
            move |disk, (), stop| {
                work::check(stop)?;
                f(&mut disk.db)
            },
            |_, r| Ok(r),
        )
    }

    fn drive_job(
        &self,
        request: &Request,
        mut job: Job,
        progress: &dyn TransferProgress,
        turn: &mut Turn<'_>,
    ) -> Fall<()> {
        turn.boundary(self, request)?;
        let roots = dest::forbidden(&self.resume(request)?)?;
        // A replaced or vanished destination fails this job only.
        let dest_dir =
            dest::reopen(Path::new(&job.dest), job.dest_id, &roots).map_err(Fail::Job)?;
        let mut root: Option<File> = None;
        if job.kind == ExportKind::Tree {
            // A root renamed before a crash is finished output, whatever the
            // vault did since; only the journal lagged.
            if self.tree_landed(request, &job, &dest_dir)? {
                return Ok(());
            }
            match self.query_for(request, |db, _| crate::browse::kind(db, &job.node)) {
                Ok(NodeKind::Dir) => {}
                Ok(NodeKind::File) | Err(SsyncError::NotFound) => {
                    return Err(Fail::Job(source_changed()));
                }
                Err(e) => return Err(Fail::Call(e)),
            }
            root = Some(self.staging_root(request, &mut job, &dest_dir)?);
        }
        let (mut done, mut total) = self.query_for(request, |db, _| store::bytes(db, job.id))?;
        progress.on_progress(done, total);
        let mut feeding = job.feeding;
        loop {
            turn.boundary(self, request)?;
            if feeding {
                feeding = !self.export_feed(request, job.id)?;
                (done, total) = self.query_for(request, |db, _| store::bytes(db, job.id))?;
                progress.on_progress(done, total);
                turn.boundary(self, request)?;
            }
            let page = self.query_for(request, |db, _| store::pending(db, job.id, ENTRIES))?;
            if page.is_empty() {
                if feeding {
                    continue;
                }
                break;
            }
            for entry in page {
                turn.boundary(self, request)?;
                let row = entry.row;
                let target = self.target(request, &job, &dest_dir, root.as_ref(), entry.dir_row)?;
                let before = (done, entry.bytes_done);
                let advance = |done: u64, offset: u64| done.saturating_sub(before.1) + offset;
                let outcome =
                    self.export_entry(request, &job, &target, entry, turn, &mut |offset| {
                        progress.on_progress(advance(before.0, offset), total);
                    });
                match outcome {
                    Ok(()) => {}
                    Err(Fail::Entry(e)) => {
                        let msg = e.to_string();
                        self.journal(request, job.id, move |db| {
                            store::finish_entry(db, job.id, row, Some(&msg))
                        })?;
                    }
                    Err(e) => return Err(e),
                }
                (done, total) = self.query_for(request, |db, _| store::bytes(db, job.id))?;
                progress.on_progress(done, total);
            }
        }
        if let Some(root) = &root {
            self.create_empty_dirs(request, &job, root, turn)?;
        }
        turn.boundary(self, request)?;
        let (kind, id) = (job.kind, job.id);
        let state = self.journal(request, id, move |db| store::settle(db, id, kind))?;
        if state == TransferState::Done && kind == ExportKind::Tree {
            #[cfg(test)]
            crate::tests::export_cut("tree-settled");
            // Durable no-replace rename first, then `Done`: a crash in between
            // leaves the job `Running` with the output under its final name,
            // which `tree_landed` recognizes by the pinned root identity.
            dest::publish_at(&dest_dir, &job.staging, &job.name).map_err(Fail::Job)?;
            #[cfg(test)]
            crate::tests::export_cut("tree-renamed");
            self.journal(request, id, move |db| store::publish_done(db, id))?;
        }
        Ok(())
    }

    /// Reconciles a tree whose no-replace rename landed before the process
    /// died: the staging name is gone, the final name holds the directory with
    /// the pinned root identity and every entry was journaled complete. The job
    /// becomes `Done`; nothing on disk is touched.
    fn tree_landed(&self, request: &Request, job: &Job, dest_dir: &File) -> Fall<bool> {
        let job_id = job.id;
        let Some(pinned) = self.query_for(request, |db, _| store::root_ident(db, job_id))? else {
            return Ok(false);
        };
        if dest::stat_at(dest_dir, &job.staging)?.is_some()
            || !dest::stat_at(dest_dir, &job.name)?.is_some_and(|f| f.dir && f.id == pinned)
        {
            return Ok(false);
        }
        let complete = self.query_for(request, |db, _| {
            let (pending, _, failed) = store::counts(db, job_id)?;
            let feeding = store::job(db, job_id)?.is_some_and(|j| j.feeding);
            Ok(pending == 0 && failed == 0 && !feeding)
        })?;
        if complete {
            self.journal(request, job_id, move |db| store::publish_done(db, job_id))?;
        }
        Ok(complete)
    }

    /// Opens the staging root of a tree, creating it on the first run. A root
    /// that no longer exists restarts the job: every entry and directory loses
    /// its progress and is exported again. A replaced root fails the job.
    /// Nothing that is not this job's own object is adopted or written: a
    /// staging name without a journaled identity is taken exclusively and an
    /// occupied one is left alone for a fresh name, exactly like a staged file,
    /// so no other folder's contents can be written into, published or removed.
    fn staging_root(&self, request: &Request, job: &mut Job, dest_dir: &File) -> Fall<File> {
        let job_id = job.id;
        let pinned = self.query_for(request, |db, _| store::root_ident(db, job_id))?;
        if let Some(pinned) = pinned {
            if let Some(found) = dest::stat_at(dest_dir, &job.staging)? {
                // Anything but the pinned directory under the staging name is
                // not ours: fail the job and leave it alone.
                return match dest::open_owned_dir(dest_dir, &job.staging, pinned)? {
                    Some(dir) if found.dir => Ok(dir),
                    _ => Err(Fail::Job(dest::changed())),
                };
            }
            // Forget the old identity before creating a new root under the same
            // random name, so a crash right after `mkdir` cannot match it
            // against the old identity. A renamed but incomplete root under the
            // final name is left alone; the later no-replace rename refuses to
            // touch it.
            self.journal(request, job_id, move |db| store::reset_all(db, job_id))?;
        }
        // The name is random and was journaled before anything existed under
        // it, but that does not prove an object found there is this job's own
        // (it may just as well be its empty root from a crash between `mkdir`
        // and the journal, which is then left behind like an unowned staged
        // file). Name and identity are journaled together, so the journal never
        // names an object that is not the pinned root.
        let (dir, id, staging) = match dest::create_dir(dest_dir, &job.staging)? {
            Some((dir, id)) => (dir, id, job.staging.clone()),
            None => {
                let fresh = format!(".ssync-export-{}", store::random_tag()?);
                let (dir, id) = dest::create_dir(dest_dir, &fresh)?.ok_or_else(dest::exists)?;
                (dir, id, fresh)
            }
        };
        #[cfg(test)]
        crate::tests::export_cut("root-made");
        let name = staging.clone();
        self.journal(request, job_id, move |db| {
            store::set_root(db, job_id, &name, id)
        })?;
        job.staging = staging;
        Ok(dir)
    }

    /// Resolves an entry's directory: the destination itself for a file job,
    /// or the chain of journaled directories under the staging root for a tree,
    /// each reopened by identity and created on first use (parents first).
    fn target(
        &self,
        request: &Request,
        job: &Job,
        dest_dir: &File,
        root: Option<&File>,
        dir_row: Option<i64>,
    ) -> Fall<Target> {
        match (job.kind, dir_row) {
            (ExportKind::File, None) => Ok(Target {
                dir: dest_dir.try_clone()?,
                parent: None,
            }),
            // Direct children of the exported folder write into the staging root.
            (ExportKind::Tree, Some(0)) => Ok(Target {
                dir: root.expect("tree root").try_clone()?,
                parent: Some(job.node),
            }),
            (ExportKind::Tree, Some(row)) => {
                self.tree_target(request, job.id, root.expect("tree root"), row)
            }
            _ => Err(Fail::Job(crate::index::corrupt("export entry placement"))),
        }
    }

    fn tree_target(&self, request: &Request, job: u64, root: &File, row: i64) -> Fall<Target> {
        let chain = self.query_for(request, |db, _| store::dir_chain(db, job, row))?;
        let mut dir = root.try_clone()?;
        let mut parent = None;
        for d in chain.iter().skip(1) {
            let made = dest::open_dir(&dir, &d.name, d.ident)?;
            dir = made.0;
            // Created now, or created just before a crash and not yet pinned.
            if made.1 || d.ident.is_none() {
                let (row, id) = (d.row, made.2);
                self.journal(request, job, move |db| {
                    store::set_dir_ident(db, job, row, id)
                })?;
            }
            parent = Some(d.node);
        }
        Ok(Target { dir, parent })
    }

    /// Creates directories no entry needed, so empty folders are exported too.
    /// Row order puts every parent before its children.
    fn create_empty_dirs(
        &self,
        request: &Request,
        job: &Job,
        root: &File,
        turn: &mut Turn<'_>,
    ) -> Fall<()> {
        let mut after = 0;
        loop {
            turn.boundary(self, request)?;
            let rows = self.query_for(request, |db, _| {
                store::missing_dirs(db, job.id, after, ENTRIES)
            })?;
            if rows.is_empty() {
                return Ok(());
            }
            for row in rows {
                turn.boundary(self, request)?;
                self.tree_target(request, job.id, root, row)?;
                after = row;
            }
        }
    }

    /// Exports one entry to a terminal state. `report` receives the entry's
    /// journaled offset after each fsynced window.
    fn export_entry(
        &self,
        request: &Request,
        job: &Job,
        target: &Target,
        entry: Entry,
        turn: &mut Turn<'_>,
        report: &mut dyn FnMut(u64),
    ) -> Fall<()> {
        let row = entry.row;
        let job_id = job.id;
        if !valid_output_name(&entry.name) || !valid_output_name(&entry.alt) {
            return Err(Fail::Entry(SsyncError::InvalidArgument(
                "export output name".into(),
            )));
        }
        let bound = self.query_for(request, |db, _| {
            store::still_bound(db, &entry, target.parent.as_ref())
        })?;
        if !bound {
            return Err(Fail::Entry(source_changed()));
        }
        let reader = match self.reader(request, &entry.node) {
            Ok(r) => r,
            Err(SsyncError::NotFound) => return Err(Fail::Entry(source_changed())),
            Err(e) => return Err(Fail::Call(e)),
        };
        let version = {
            let g = self.resume(request)?;
            let v = reader.snapshot(&g)?;
            if v.seq != entry.src || v.op != entry.op || v.file.size != entry.size {
                return Err(Fail::Entry(source_changed()));
            }
            crate::blobs::Version {
                seq: v.seq,
                op: v.op,
                file: v.file.clone(),
            }
        };
        let count = fmt::blob::chunk_count_for_version(
            version.file.size,
            version.file.chunk_size,
            version.file.format_version,
        )?;
        let mut staged = entry.staged;
        let mut existing = None;
        if let Some(id) = entry.staged_id {
            existing = dest::open_staged(&target.dir, &staged, id).map_err(Fail::Job)?;
            if existing.is_none() {
                // A verified rename may have landed at either name before the journal update.
                if entry.bytes_done == entry.size {
                    for name in [&entry.name, &entry.alt] {
                        if dest::stat_at(&target.dir, name)?
                            .is_some_and(|f| f.file && f.id == id && f.size == entry.size)
                        {
                            self.journal(request, job_id, move |db| {
                                store::finish_entry(db, job_id, row, None)
                            })?;
                            return Ok(());
                        }
                    }
                }
                self.journal(request, job_id, move |db| {
                    store::reset_entry(db, job_id, row)
                })?;
            }
        }
        let resume_prefix = existing.is_some();
        let (mut file, current_id) = if let Some(file) = existing {
            (file, entry.staged_id.expect("opened by identity"))
        } else {
            let file = match dest::create_staged(&target.dir, &staged)? {
                Some(file) => file,
                None => {
                    // Leave an unowned object alone, even if it might be an empty file
                    // from a crash between creation and pinning. Never open it to write.
                    staged = format!(".ssync-export-{}.part", store::random_tag()?);
                    dest::create_staged(&target.dir, &staged)?.ok_or_else(dest::exists)?
                }
            };
            let id = crate::export::identity(&file)?;
            let name = staged.clone();
            self.journal(request, job_id, move |db| {
                store::stage(db, job_id, row, id, &name)
            })?;
            (file, id)
        };
        // Position at the journaled prefix, re-hashing it; a mismatch restarts.
        let mut hash = blake3::Hasher::new();
        let (mut offset, mut chunks) = (0u64, 0u64);
        if entry.bytes_done > 0 && resume_prefix {
            file.rewind()?;
            let complete = match hash_staged(&mut file, entry.bytes_done, &mut hash) {
                Ok(()) => true,
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => false,
                Err(e) => return Err(e.into()),
            };
            if complete
                && *hash.finalize().as_bytes() == entry.prefix.expect("progress has a digest")
            {
                offset = entry.bytes_done;
                chunks = entry.chunks_done;
            } else {
                file.set_len(0)?;
                hash = blake3::Hasher::new();
                let name = staged.clone();
                self.journal(request, job_id, move |db| {
                    store::stage(db, job_id, row, current_id, &name)
                })?;
            }
        }
        // Only the journaled prefix is verified; discard any unjournaled tail.
        if file.metadata()?.len() > offset {
            file.set_len(offset)?;
        }
        file.seek(SeekFrom::Start(offset))?;
        let reader = &reader;
        // Read-ahead windows; each fsynced prefix is journaled before the next.
        while chunks < count {
            turn.boundary(self, request)?;
            let end = (chunks + WORKERS).min(count);
            let mut received = vec![0u64; (end - chunks) as usize];
            let cancel = turn.cancel;
            let plain: Vec<Vec<u8>> = std::thread::scope(|scope| -> Fall<_> {
                let handles: Vec<_> = (chunks..end)
                    .zip(received.iter_mut())
                    .map(|(i, got)| {
                        scope.spawn(move || {
                            reader.blob_with_cancel(request, Part::Chunk(i), got, Some(cancel))
                        })
                    })
                    .collect();
                let mut out = Vec::with_capacity(handles.len());
                for handle in handles {
                    out.push(
                        handle
                            .join()
                            .unwrap_or_else(|e| std::panic::resume_unwind(e))?,
                    );
                }
                Ok(out)
            })
            // Classify a failed call against local cancellation first (cancel wins):
            // a cancelled run reports `Cancelled`, while a non-cancelled `Network` or
            // `Locked` error keeps its class.
            .map_err(|e| match (e, turn.cancel.check()) {
                (Fail::Call(_), Err(c)) => Fail::Call(c),
                (e, _) => e,
            })?;
            for bytes in plain {
                hash.update(&bytes);
                file.write_all(&bytes)?;
                offset += bytes.len() as u64;
            }
            file.sync_data()?;
            let digest = *hash.finalize().as_bytes();
            let (c, o) = (end, offset);
            self.journal(request, job_id, move |db| {
                store::advance(db, job_id, row, c, o, &digest)
            })?;
            chunks = end;
            report(offset);
        }
        // The joined window is durable before yielding or reporting cancellation.
        turn.boundary(self, request)?;
        // Whole-file verification against the bound version.
        let expected: Hash = version
            .file
            .content_hash
            .as_slice()
            .try_into()
            .map_err(|_| hash_mismatch())?;
        if fmt::verify_content_hash(hash.finalize().as_bytes(), &expected).is_err() {
            // Unverified plaintext is never kept under a journal this job trusts.
            file.set_len(0)?;
            drop(file);
            dest::remove_owned(&target.dir, &staged, current_id, false)?;
            self.journal(request, job_id, move |db| {
                store::reset_entry(db, job_id, row)
            })?;
            return Err(Fail::Entry(hash_mismatch()));
        }
        {
            let g = self.resume(request)?;
            self.credit(g, work::Credit::Verified(version.seq, version.op), 0, false)?;
        }
        // Publication: no-replace rename under the entry's name, else its alternate.
        file.sync_all()?;
        drop(file);
        #[cfg(test)]
        crate::tests::export_cut("entry-staged");
        let published = match dest::publish_at(&target.dir, &staged, &entry.name) {
            Err(SsyncError::Conflict(_)) => dest::publish_at(&target.dir, &staged, &entry.alt),
            other => other,
        };
        let error = match published {
            Ok(()) => {
                #[cfg(test)]
                crate::tests::export_cut("entry-renamed");
                None
            }
            Err(SsyncError::Conflict(_)) => Some(dest::exists().to_string()),
            Err(e) => return Err(Fail::Job(e)),
        };
        self.journal(request, job_id, move |db| {
            store::finish_entry(db, job_id, row, error.as_deref())
        })?;
        Ok(())
    }

    /// Removes staging objects this job created and still owns (checked by
    /// identity). Completed outputs are left in place.
    pub(super) fn export_cleanup(&self, request: &Request, id: u64) -> Result<()> {
        let Some(job) = self.query_for(request, |db, _| store::job(db, id))? else {
            return Ok(());
        };
        let roots = dest::forbidden(&self.resume(request)?)?;
        let Ok(dest_dir) = dest::open(Path::new(&job.dest), &roots) else {
            return Ok(());
        };
        if job.kind == ExportKind::Tree {
            if job.published {
                return Ok(());
            }
            let Some(pinned) = self.query_for(request, |db, _| store::root_ident(db, id))? else {
                return Ok(());
            };
            // Only this job's own root, still under its staging name. A root
            // already renamed to the final name is user output and stays;
            // nothing is created here.
            if let Some(dir) = dest::open_owned_dir(&dest_dir, &job.staging, pinned)? {
                dest::remove_tree(&dir)?;
                dest::remove_at(&dest_dir, &job.staging, true)?;
            }
            return Ok(());
        }
        for (e, state) in self.query_for(request, |db, _| store::staged(db, id))? {
            if state != 1
                && let Some(id) = e.staged_id
            {
                dest::remove_owned(&dest_dir, &e.staged, id, false)?;
            }
        }
        Ok(())
    }
}

/// Hashes the first `len` bytes of a staged file in bounded pages.
fn hash_staged(file: &mut File, len: u64, hash: &mut blake3::Hasher) -> io::Result<()> {
    let mut left = len;
    let mut buf = vec![0u8; VERIFY_PAGE.min(len.max(1) as usize)];
    while left > 0 {
        let n = buf.len().min(left as usize);
        file.read_exact(&mut buf[..n])?;
        hash.update(&buf[..n]);
        left -= n as u64;
    }
    Ok(())
}
