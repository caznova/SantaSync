//! Focus-aware driver (CLIENT_API §7.1). Selects ready jobs through
//! the durable ready queue, uploads large files with parallel chunk PUTs and single-chunk
//! files through the batch lane, journals every acknowledged chunk before the
//! next window, and publishes finished files in one writer record per group.
//!
//! Memory is bounded by the window: at most `WORKERS` plaintext chunks per file
//! and one batch of sealed small blobs are alive at a time. Chunk plaintext is
//! zeroized as soon as it is sealed; the journal stores only blob ids, plaintext
//! digests and ciphertext inside the encrypted store.
use super::queue::{self, Chunk, Job};
use super::*;
use crate::upload::{available_name, thumbnail, writer::DeltaReuse};
use crate::{
    CancelToken, ConflictPolicy, NodeKind, QueueKind, Request, Result, SsyncError,
    TransferProgress, TransferState, browse, mutations::Plan,
};
use ssync_format::{
    self as fmt, Hash, Id, Op, PutNode,
    record::{FileInfo, Media, Thumb},
};
use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// Parallel chunk PUTs per large file (FORMAT §1: at most 4 per file).
const WORKERS: usize = 4;
/// Below this sealed size a single-chunk file takes the batch lane (CLIENT_API §7.1).
const SMALL: usize = 64 * 1024;
/// One batch request: at most 256 blobs and 32 MiB (wire ceiling 1,024 / 64 MiB).
const BATCH_BLOBS: usize = 256;
const BATCH_BYTES: usize = 32 << 20;
/// Sealed small blobs held before the lane is flushed mid-group.
const LANE_BYTES: usize = 16 << 20;
/// Up to this many journaled chunks resume with individual HEADs (FORMAT §1).
const RESUME_PROBES: usize = 64;
const MAX_INLINE_BUSY_DELAY: Duration = Duration::from_secs(5);

/// How one job left the driver.
enum Step<T> {
    Done(T),
    /// Only this job failed; it becomes `Failed`.
    Job(SsyncError),
    /// Focus moved to other work; progress is journaled and the job stays queued.
    Yield,
    /// The call fails; every unfinished job is re-queued with its journal.
    Call(SsyncError),
}
/// Error classification inside a job: a bad source fails the job, nothing else does.
enum Fail {
    Job(SsyncError),
    Call(SsyncError),
}
impl From<SsyncError> for Fail {
    fn from(e: SsyncError) -> Self {
        Fail::Call(e)
    }
}
impl From<fmt::Error> for Fail {
    fn from(e: fmt::Error) -> Self {
        Fail::Call(e.into())
    }
}
impl From<RemoteError> for Fail {
    fn from(e: RemoteError) -> Self {
        Fail::Call(e.into())
    }
}
type Fall<T> = std::result::Result<T, Fail>;
enum Control {
    Yield,
    File(Box<File>),
}

/// A fully uploaded file awaiting publication. Its key stays in the store.
struct File {
    job: Job,
    version: u32,
    chunk_size: u32,
    content_hash: Hash,
    chunk_ids: Vec<Hash>,
    chunk_lengths: Vec<u32>,
    fingerprints: Vec<Hash>,
    delta: Option<DeltaReuse>,
    thumb: Option<Thumb>,
    /// The single chunk is still in the batch lane.
    pending_small: bool,
}
struct SmallBlob {
    job: u64,
    chunk: Chunk,
    sealed: Zeroizing<Vec<u8>>,
}
struct Piece {
    chunk: Chunk,
    sealed: Zeroizing<Vec<u8>>,
}
struct Placed {
    id: u64,
    node: Id,
}
/// Outcome of publishing one group.
struct Published {
    done: Vec<Placed>,
    emitted: Vec<(u64, Id)>,
    failed: Vec<(u64, String)>,
}
/// Shared batch-lane state for one group.
struct Lane<'a> {
    small: &'a mut Vec<SmallBlob>,
    small_bytes: &'a mut usize,
    reported: &'a mut u64,
    total: u64,
}
struct Group<'a> {
    request: &'a Request,
    only: Option<u64>,
    eligible: Option<&'a [u64]>,
    batch: bool,
    options: TransferRunOptions,
    framed: bool,
    delta: bool,
    generation: u64,
    sources: &'a dyn TransferSources,
    progress: &'a dyn TransferProgress,
    cancel: &'a CancelToken,
}
/// One `run_queue` invocation: which jobs to select and the caller's
/// sources, progress sink, cancellation and busy policy.
pub(super) struct QueueRun<'a> {
    /// Restrict the run to this job; focus changes do not preempt it.
    pub(super) only: Option<u64>,
    /// Restrict selection to these ids; focus still preempts within them.
    pub(super) eligible: Option<&'a [u64]>,
    pub(super) max_jobs: u32,
    pub(super) sources: &'a dyn TransferSources,
    pub(super) progress: &'a dyn TransferProgress,
    pub(super) cancel: &'a CancelToken,
    pub(super) options: TransferRunOptions,
}
#[derive(Default)]
struct RecordBudget {
    used: usize,
    v2: bool,
}

fn source_changed() -> SsyncError {
    SsyncError::InvalidArgument("upload source length changed".into())
}

impl Vault {
    /// One driver per session. Each round selects a bounded ready group in
    /// focus order, runs it to a terminal or yielded state, publishes what
    /// finished and settles states in one transaction.
    pub(super) fn run_queue(&self, request: &Request, run: QueueRun<'_>) -> Result<u32> {
        let QueueRun {
            only,
            eligible,
            max_jobs,
            sources,
            progress,
            cancel,
            options,
        } = run;
        cancel.check()?;
        let lane = self.resume(request)?.transfer_lane.clone();
        let _driver = queue::try_lane(&lane)?;
        // Each queue run owns its HTTP sockets. Lock retires the session token,
        // while caller cancellation retires this run's token; neither should
        // wait for a peer that has received a request but withheld its reply.
        let stop = Arc::new(ssync_net::TransportInterrupt::new());
        cancel.register(&stop)?;
        self.resume(request)?.transfers.0.register(&stop)?;
        let mut request = request.clone();
        if let Some(remote) = request.remote.disposable(stop) {
            request.remote = remote;
        }
        let request = &request;
        // One capability probe per run; a plain v1 server gets individual PUTs.
        let stats = self.remote_read(
            || {
                cancel.check()?;
                self.resume(request).map(drop)
            },
            || request.remote.stats(),
        )??;
        let batch = stats.has_capability("batch_blobs");
        let framed = stats.has_capability("blob_16m_framed");
        let mut completed = 0u32;
        loop {
            cancel.check()?;
            let (folder, generation) = {
                let g = self.resume(request)?;
                (g.focus.folder, g.focus.generation)
            };
            let jobs = self.query_for(request, |db, stop| {
                queue::ready(db, folder, only, eligible, max_jobs as usize, stop)
            })?;
            if jobs.is_empty() {
                return Ok(completed);
            }
            let delta = self.upload_writer_options(request)?.delta;
            if delta
                && jobs.iter().any(|j| {
                    j.conflict == ConflictPolicy::Overwrite
                        && j.thumb.is_none()
                        && j.size >= fmt::delta::MIN_DELTA_FILE_SIZE
                })
            {
                self.sync_checked(request, &|| {
                    cancel.check()?;
                    self.admit_transfer(request)
                })?;
            }
            let ids: Vec<u64> = jobs.iter().map(|j| j.id).collect();
            let committed = Arc::new(AtomicBool::new(false));
            let mark = committed.clone();
            if let Err(e) = self.queue_write(request, move |db| {
                queue::set_state(db, &ids, TransferState::Running, None)
                    .map(|()| mark.store(true, Ordering::Release))
            }) {
                if committed.load(Ordering::Acquire) {
                    let scope = eligible.map(<[u64]>::to_vec);
                    match self.queue_write(request, move |db| {
                        queue::requeue_running(db, scope.as_deref()).map(drop)
                    }) {
                        Ok(()) => {
                            self.clear_queue_cleanup_diagnostic_owned(request, QueueKind::Transfer)
                        }
                        Err(cleanup_err) => {
                            self.record_queue_cleanup_failure_owned(
                                request,
                                QueueKind::Transfer,
                                &e,
                                &cleanup_err,
                            );
                        }
                    }
                }
                return Err(e);
            }
            let mut group = Group {
                request,
                only,
                eligible,
                batch,
                options,
                framed,
                delta,
                generation,
                sources,
                progress,
                cancel,
            };
            completed += match self.drive_group(&mut group, jobs) {
                Ok(n) => {
                    self.clear_queue_cleanup_diagnostic_owned(request, QueueKind::Transfer);
                    n
                }
                Err(e) => {
                    // Journals stay intact and states go back to `Queued`. A locked
                    // session cannot run this; it adopts stale rows on next unlock.
                    let scope = eligible.map(<[u64]>::to_vec);
                    match self.queue_write(request, move |db| {
                        queue::requeue_running(db, scope.as_deref()).map(drop)
                    }) {
                        Ok(()) => {
                            self.clear_queue_cleanup_diagnostic_owned(request, QueueKind::Transfer)
                        }
                        Err(cleanup_err) => {
                            self.record_queue_cleanup_failure_owned(
                                request,
                                QueueKind::Transfer,
                                &e,
                                &cleanup_err,
                            );
                        }
                    }
                    return Err(e);
                }
            };
        }
    }

    /// Queue-table writes run as the only writer, like every other mutation.
    pub(crate) fn queue_write(
        &self,
        request: &Request,
        f: impl FnOnce(&mut Connection) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        self.work(
            request,
            |_| Ok(()),
            move |disk, (), stop| {
                work::check(stop)?;
                f(&mut disk.db)
            },
            |_, ()| Ok(()),
        )
    }

    fn drive_group(&self, g: &mut Group<'_>, jobs: Vec<Job>) -> Result<u32> {
        let request = g.request;
        let ids: Vec<u64> = jobs.iter().map(|j| j.id).collect();
        let has_attempts = self.query_for(request, move |db, _| queue::has_attempts(db, &ids))?;
        let mut pre_done_count = 0u32;
        let jobs = if has_attempts {
            self.sync_checked(request, &|| {
                g.cancel.check()?;
                self.admit_transfer(request)
            })?;
            let ids: Vec<u64> = jobs.iter().map(|j| j.id).collect();
            let resolutions = self.query_for(request, move |db, _| {
                ids.into_iter()
                    .map(|id| Ok((id, queue::resolve_attempts(db, id)?)))
                    .collect::<Result<Vec<_>>>()
            })?;
            let mut pre_done: Vec<(u64, Id)> = Vec::new();
            let mut pre_failed: Vec<(u64, String)> = Vec::new();
            let mut remaining = Vec::with_capacity(jobs.len());
            for (job, (_, res)) in jobs.into_iter().zip(resolutions) {
                match res {
                    queue::AttemptResolution::Committed(node) => pre_done.push((job.id, node)),
                    queue::AttemptResolution::Ambiguous => pre_failed.push((
                        job.id,
                        SsyncError::Conflict(
                            "cannot resolve prior upload commit against log history".into(),
                        )
                        .to_string(),
                    )),
                    queue::AttemptResolution::None => remaining.push(job),
                }
            }
            pre_done_count = pre_done.len() as u32;
            if !pre_done.is_empty() || !pre_failed.is_empty() {
                self.queue_write(request, move |db| {
                    queue::settle_resolved(db, &pre_done, &pre_failed)
                })?;
            }
            if remaining.is_empty() {
                return Ok(pre_done_count);
            }
            remaining
        } else {
            jobs
        };
        let total: u64 = jobs.iter().map(|j| j.size).sum();
        let mut reported = 0;
        let mut failed: Vec<(u64, String)> = Vec::new();
        let mut pending: Vec<File> = Vec::new();
        let mut small_files: Vec<File> = Vec::new();
        let mut small: Vec<SmallBlob> = Vec::new();
        let mut small_bytes = 0usize;
        for job in jobs {
            g.cancel.check()?;
            self.admit_transfer(g.request)?;
            // Refresh the entire ready window on navigation; foreground jobs
            // need not be in the previously selected group.
            if g.only.is_none() && self.resume(request)?.focus.generation != g.generation {
                break;
            }
            let id = job.id;
            let source = match g.sources.open(id) {
                Ok(source) => source,
                Err(e) => {
                    g.cancel.check()?;
                    if e == SsyncError::Cancelled {
                        return Err(e);
                    }
                    failed.push((id, e.to_string()));
                    continue;
                }
            };
            let mut lane = Lane {
                small: &mut small,
                small_bytes: &mut small_bytes,
                reported: &mut reported,
                total,
            };
            let file = match self.transfer_file(g, job, source.as_ref(), &mut lane) {
                Step::Done(file) => file,
                Step::Job(e) => {
                    g.cancel.check()?;
                    if e == SsyncError::Cancelled {
                        return Err(e);
                    }
                    failed.push((id, e.to_string()));
                    continue;
                }
                Step::Yield => break,
                Step::Call(e) => return Err(e),
            };
            if file.pending_small {
                small_files.push(file);
            } else {
                pending.push(file);
            }
            // Batch-lane pressure: dispatch what is held before reading more sources.
            if !small.is_empty() && (small.len() >= BATCH_BLOBS || small_bytes >= LANE_BYTES) {
                if self.focus_moved(g)? {
                    break;
                }
                reported += self.flush_small(g, &mut small, &mut small_bytes)?;
                g.progress.on_progress(reported, total);
                pending.append(&mut small_files);
            }
        }
        if !small.is_empty() && !self.focus_moved(g)? {
            reported += self.flush_small(g, &mut small, &mut small_bytes)?;
            g.progress.on_progress(reported, total);
            pending.append(&mut small_files);
        }
        // One writer record for the whole group; what does not fit stays queued.
        let published = if pending.is_empty() {
            Published {
                done: Vec::new(),
                emitted: Vec::new(),
                failed: Vec::new(),
            }
        } else {
            self.publish_group(g, &pending)?
        };
        failed.extend(published.failed);
        let count = pre_done_count + published.done.len() as u32;
        let placed: Vec<(u64, Id)> = published.done.iter().map(|p| (p.id, p.node)).collect();
        let scope = g.eligible.map(<[u64]>::to_vec);
        self.queue_write(request, move |db| {
            queue::settle(db, &placed, &failed, scope.as_deref())
        })?;
        for file in pending {
            if !file.fingerprints.is_empty()
                && let Some(placed) = published.done.iter().find(|p| p.id == file.job.id)
            {
                // A missing cache receipt only loses an optimization on the next overwrite.
                let _ = self.remember_upload(
                    request,
                    placed.node,
                    file.content_hash.to_vec(),
                    file.chunk_ids.into_iter().flatten().collect(),
                    file.fingerprints,
                );
            }
        }
        g.progress.on_progress(reported, total);
        Ok(count)
    }

    fn transfer_file(
        &self,
        g: &mut Group<'_>,
        job: Job,
        source: &dyn ByteSource,
        lane: &mut Lane<'_>,
    ) -> Step<File> {
        match self.transfer_chunks(g, job, source, lane) {
            Ok(Control::File(file)) => Step::Done(*file),
            Ok(Control::Yield) => Step::Yield,
            Err(Fail::Job(e)) => Step::Job(e),
            Err(Fail::Call(e)) => Step::Call(e),
        }
    }

    /// Reads, seals and uploads one job's chunks in windows of `WORKERS`,
    /// skipping chunks the journal already holds. A window is journaled as soon
    /// as its PUTs are acknowledged, before any later error is raised.
    fn transfer_chunks(
        &self,
        g: &mut Group<'_>,
        mut job: Job,
        source: &dyn ByteSource,
        lane: &mut Lane<'_>,
    ) -> Fall<Control> {
        let request = g.request;
        let (version, chunk_size, compression) =
            self.query_for(request, |db, _| queue::encoding(db, job.id))?;
        let vault_id = *self.resume(request)?.header()?.vault_id();
        let count = if matches!(version, 2 | 3) {
            fmt::blob::writer_chunk_count_v2(job.size, chunk_size, g.framed)
                .map_err(|e| Fail::Job(SsyncError::InvalidArgument(e.to_string())))?
        } else {
            fmt::blob::writer_chunk_count(job.size, chunk_size)?
        };
        let cdc_params = if version == 3 && job.size > 0 {
            Some(
                fmt::cdc::CdcParams::for_max_chunk(job.size, chunk_size, g.framed)
                    .map_err(|e| Fail::Job(SsyncError::InvalidArgument(e.to_string())))?,
            )
        } else {
            None
        };
        if source.len().map_err(Fail::Job)? != job.size {
            return Err(Fail::Job(source_changed()));
        }
        let keep_fingerprints = g.delta
            && matches!(version, 2 | 3)
            && job.size >= fmt::delta::MIN_DELTA_FILE_SIZE;
        let candidate = if keep_fingerprints
            && job.thumb.is_none()
            && job.conflict == ConflictPolicy::Overwrite
        {
            let existing = self.query_for(request, |db, _| {
                Ok(crate::preflight::exact_children(db, job.parent, &job.name, 1)?.pop())
            })?;
            match existing.filter(|node| node.kind == NodeKind::File) {
                Some(node) => self.upload_delta_candidate(
                    request,
                    browse::parse(&node.id)?,
                    job.size,
                    chunk_size,
                    cdc_params.is_some(),
                )?,
                None => None,
            }
        } else {
            None
        };
        let pre_scanned = candidate.is_some();
        let mut fingerprints =
            Vec::with_capacity(if keep_fingerprints { count as usize } else { 0 });
        let mut chunk_lengths = Vec::new();
        let delta = if let Some(candidate) = candidate {
            let mut hash = Zeroizing::new(blake3::Hasher::new());
            if let Some(cdc) = cdc_params {
                let mut buf = Zeroizing::new(Vec::with_capacity(cdc.max_size as usize));
                let mut read_pos = 0u64;
                let mut idx = 0u64;
                while read_pos < job.size || !buf.is_empty() {
                    if idx.is_multiple_of(WORKERS as u64) {
                        self.admit_transfer(request)?;
                        if self.focus_moved(g)? {
                            return Ok(Control::Yield);
                        }
                    }
                    let want = (cdc.max_size as usize)
                        .saturating_sub(buf.len())
                        .min((job.size - read_pos) as usize);
                    if want > 0 {
                        let part = self.read_chunk(g, source, read_pos, want)?;
                        read_pos += part.len() as u64;
                        buf.extend_from_slice(&part);
                    }
                    let cut = cdc.cut_chunk(&buf, read_pos == job.size);
                    hash.update(&buf[..cut]);
                    chunk_lengths.push(cut as u32);
                    fingerprints.push(fmt::delta::chunk_fingerprint(&buf[..cut]));
                    buf.drain(..cut);
                    idx += 1;
                }
                candidate.plan_cdc(
                    job.size,
                    chunk_size,
                    *hash.finalize().as_bytes(),
                    &chunk_lengths,
                    &fingerprints,
                )
            } else {
                for i in 0..count {
                    if i.is_multiple_of(WORKERS as u64) {
                        self.admit_transfer(request)?;
                        if self.focus_moved(g)? {
                            return Ok(Control::Yield);
                        }
                    }
                    let len = fmt::blob::chunk_len_for_version(job.size, chunk_size, i, version)?;
                    let bytes = self.read_chunk(g, source, i * u64::from(chunk_size), len)?;
                    hash.update(&bytes);
                    fingerprints.push(fmt::delta::chunk_fingerprint(&bytes));
                }
                candidate.plan(
                    job.size,
                    chunk_size,
                    *hash.finalize().as_bytes(),
                    &fingerprints,
                )
            }
        } else {
            None
        };
        let mut journal = self.query_for(request, |db, _| queue::journal(db, job.id))?;
        let mut missing = HashSet::new();
        if !journal.is_empty() {
            // Resume rule (CLIENT_API §7.1): trust the journal only for blobs
            // the server still holds. Few probes: HEAD; many: one missing-list.
            let ids: Vec<Hash> = journal.iter().map(|c| c.blob).collect();
            let check = || {
                g.cancel.check()?;
                self.admit_transfer(request)
            };
            let batch = if ids.len() > RESUME_PROBES {
                match self.remote_read(check, || request.remote.missing_blobs(&ids))? {
                    Ok(ids) => Some(ids),
                    Err(RemoteError::NotFound) => None,
                    Err(e) => return Err(e.into()),
                }
            } else {
                None
            };
            if let Some(ids) = batch {
                missing.extend(ids);
            } else {
                for id in &ids {
                    if !self.remote_read(check, || request.remote.has_blob(id))?? {
                        missing.insert(*id);
                    }
                }
            }
        }
        let single = cdc_params.is_none() && count == 1;
        let mut auto = single && job.thumb.is_none();
        let mut hasher = blake3::Hasher::new();
        let mut chunk_ids: Vec<Hash> = Vec::with_capacity(count as usize);
        let mut preview: Option<(Vec<u8>, u32, u32)> = None;
        let mut held: Option<(Chunk, Zeroizing<Vec<u8>>)> = None;
        let mut credited = 0;
        let mut start = 0u64;
        let mut offset: u64 = 0;
        let mut cdc_buf = Zeroizing::new(Vec::with_capacity(
            cdc_params.map_or(0, |c| c.max_size as usize),
        ));
        let mut cdc_read_pos = 0u64;
        let window = (16 * 1024 * 1024 / u64::from(chunk_size)).clamp(1, WORKERS as u64);
        'windows: while if cdc_params.is_some() {
            cdc_read_pos < job.size || !cdc_buf.is_empty()
        } else {
            start < count
        } {
            let mut pieces: Vec<Piece> = Vec::new();
            let mut restart = false;
            let mut step_count = 0u64;
            while step_count < window
                && if cdc_params.is_some() {
                    cdc_read_pos < job.size || !cdc_buf.is_empty()
                } else {
                    start + step_count < count
                }
            {
                let i = start + step_count;
                g.cancel.check()?;
                let (len, bytes) = if let Some(cdc) = cdc_params {
                    let want = (cdc.max_size as usize)
                        .saturating_sub(cdc_buf.len())
                        .min((job.size - cdc_read_pos) as usize);
                    if want > 0 {
                        let part = self.read_chunk(g, source, cdc_read_pos, want)?;
                        cdc_read_pos += part.len() as u64;
                        cdc_buf.extend_from_slice(&part);
                    }
                    let len = if pre_scanned {
                        let Some(&expected_len) = chunk_lengths.get(i as usize) else {
                            return Err(Fail::Job(SsyncError::InvalidArgument(
                                "upload source content changed".into(),
                            )));
                        };
                        if cdc_buf.len() < expected_len as usize {
                            return Err(Fail::Job(SsyncError::InvalidArgument(
                                "upload source content changed".into(),
                            )));
                        }
                        expected_len as usize
                    } else {
                        let cut = cdc.cut_chunk(&cdc_buf, cdc_read_pos == job.size);
                        chunk_lengths.push(cut as u32);
                        cut
                    };
                    let bytes = Zeroizing::new(cdc_buf[..len].to_vec());
                    cdc_buf.drain(..len);
                    (len, bytes)
                } else {
                    let len = fmt::blob::chunk_len_for_version(job.size, chunk_size, i, version)
                        .map_err(|e| SsyncError::InvalidArgument(e.to_string()))?;
                    let bytes = self.read_chunk(g, source, offset, len)?;
                    (len, bytes)
                };
                hasher.update(&bytes);
                let digest = fmt::delta::chunk_fingerprint(&bytes);
                if keep_fingerprints {
                    if pre_scanned {
                        if fingerprints.get(i as usize) != Some(&digest) {
                            return Err(Fail::Job(SsyncError::InvalidArgument(
                                "upload source content changed".into(),
                            )));
                        }
                    } else {
                        fingerprints.push(digest);
                    }
                }
                let recorded = journal
                    .binary_search_by_key(&i, |c| c.idx)
                    .ok()
                    .map(|j| journal[j]);
                if recorded.is_some_and(|c| c.digest != digest || c.plain_len != len as u64) {
                    // Retain the source identity check even if the remote lost the blob.
                    self.queue_write(request, move |db| queue::restart(db, job.id))?;
                    job.thumb = None;
                    auto = single;
                    restart = true;
                    break;
                }
                if let Some(id) = delta
                    .as_ref()
                    .and_then(|plan| plan.ids.get(i as usize).copied().flatten())
                {
                    chunk_ids.push(id);
                } else if let Some(c) = recorded.filter(|c| !missing.contains(&c.blob)) {
                    chunk_ids.push(c.blob);
                } else {
                    let sealed = self.query_for(request, |db, _| {
                        let key = queue::file_key(db, job.id)?;
                        let sealed = if matches!(version, 2 | 3) {
                            fmt::blob::seal_chunk_v2(
                                &key,
                                &vault_id,
                                chunk_size,
                                &bytes,
                                compression
                                    && fmt::blob::is_likely_compressible(
                                        Some(&job.name),
                                        Some(&job.mime),
                                        &bytes,
                                    ),
                            )?
                        } else {
                            fmt::seal_chunk(&key, i, job.size, chunk_size, &bytes)?
                        };
                        Ok(Zeroizing::new(sealed))
                    })?;
                    let blob = fmt::blob_id(&sealed);
                    chunk_ids.push(blob);
                    let chunk = Chunk {
                        idx: i,
                        digest,
                        blob,
                        plain_len: len as u64,
                    };
                    if single && g.batch && sealed.len() < SMALL {
                        held = Some((chunk, sealed));
                    } else {
                        pieces.push(Piece { chunk, sealed });
                    }
                }
                if auto && preview.is_none() {
                    preview = thumbnail(&bytes);
                }
                offset += len as u64;
                step_count += 1;
            }
            let end = start + step_count;
            if restart {
                journal.clear();
                chunk_ids.clear();
                if !pre_scanned {
                    fingerprints.clear();
                    chunk_lengths.clear();
                }
                cdc_buf.clear();
                cdc_read_pos = 0;
                hasher = blake3::Hasher::new();
                preview = None;
                offset = 0;
                start = 0;
                continue 'windows;
            }
            if !pieces.is_empty() {
                let results = parallel(pieces, |piece: &Piece| {
                    self.put_chunk(g, piece.chunk.blob, &piece.sealed)
                });
                let mut acked: Vec<Chunk> = Vec::with_capacity(results.len());
                let mut failure: Option<SsyncError> = None;
                for (piece, result) in results {
                    match result {
                        Ok(()) => acked.push(piece.chunk),
                        Err(e) => failure = Some(e),
                    }
                }
                if !acked.is_empty() {
                    self.queue_write(request, move |db| queue::record(db, job.id, &acked))?;
                }
                if let Some(e) = failure {
                    return Err(e.into());
                }
            }
            g.cancel.check()?;
            start = end;
            if held.is_none() && offset > credited {
                *lane.reported += offset - credited;
                credited = offset;
                g.progress.on_progress(*lane.reported, lane.total);
            }
            // Cooperative focus preemption between windows, never inside one.
            let more = if cdc_params.is_some() {
                cdc_read_pos < job.size || !cdc_buf.is_empty()
            } else {
                end < count
            };
            if more && self.focus_moved(g)? {
                return Ok(Control::Yield);
            }
        }
        if cdc_params.is_some() && pre_scanned && start as usize != chunk_lengths.len() {
            return Err(Fail::Job(SsyncError::InvalidArgument(
                "upload source content changed".into(),
            )));
        }
        // Honor focus before dispatching a separate preview PUT, including for
        // empty files whose data-window loop executes zero times.
        if delta.is_none() && (job.thumb.is_some() || preview.is_some()) && self.focus_moved(g)? {
            return Ok(Control::Yield);
        }
        // Preview: supplied at enqueue (already sealed) or decoded from the one chunk.
        let thumb = match (&job.thumb, preview, delta.is_some()) {
            (_, _, true) => None,
            (Some((sealed, width, height)), _, false) => {
                let id = fmt::blob_id(sealed);
                self.put_chunk(g, id, sealed)?;
                Some(Thumb {
                    blob_id: id.to_vec(),
                    width: *width,
                    height: *height,
                })
            }
            (None, Some((jpeg, width, height)), false) => {
                let sealed = self.query_for(request, |db, _| {
                    Ok(Zeroizing::new(fmt::seal_thumb(
                        &queue::file_key(db, job.id)?,
                        &jpeg,
                    )?))
                })?;
                let id = fmt::blob_id(&sealed);
                // Journal the sealed preview: a resume re-PUTs it without decoding.
                let bytes = sealed.to_vec();
                self.queue_write(request, move |db| {
                    queue::set_thumb(db, job.id, &bytes, width, height)
                })?;
                self.put_chunk(g, id, &sealed)?;
                Some(Thumb {
                    blob_id: id.to_vec(),
                    width,
                    height,
                })
            }
            (None, None, false) => None,
        };
        if source.len().map_err(Fail::Job)? != job.size {
            return Err(Fail::Job(source_changed()));
        }
        let pending_small = held.is_some();
        if let Some((chunk, sealed)) = held {
            *lane.small_bytes += sealed.len();
            lane.small.push(SmallBlob {
                job: job.id,
                chunk,
                sealed,
            });
        }
        Ok(Control::File(Box::new(File {
            job,
            version,
            chunk_size,
            content_hash: *hasher.finalize().as_bytes(),
            chunk_ids,
            chunk_lengths,
            fingerprints,
            delta,
            thumb,
            pending_small,
        })))
    }

    /// Fills a chunk from the source, tolerating short reads. A source error
    /// fails only the job; cancellation and lock failures fail the call.
    fn read_chunk(
        &self,
        g: &Group<'_>,
        source: &dyn ByteSource,
        offset: u64,
        len: usize,
    ) -> Fall<Zeroizing<Vec<u8>>> {
        let check = || {
            g.cancel.check()?;
            self.resume(g.request).map(drop)
        };
        check()?;
        let mut bytes = Zeroizing::new(source.read(offset, len as u32).map_err(Fail::Job)?);
        if bytes.is_empty() || bytes.len() > len {
            return Err(Fail::Job(source_changed()));
        }
        while bytes.len() < len {
            check()?;
            let left = len - bytes.len();
            let part = Zeroizing::new(
                source
                    .read(offset + bytes.len() as u64, left as u32)
                    .map_err(Fail::Job)?,
            );
            if part.is_empty() || part.len() > left {
                return Err(Fail::Job(source_changed()));
            }
            bytes.extend_from_slice(&part);
        }
        check()?;
        Ok(bytes)
    }

    /// Pinned servers can admit fewer parallel uploads than a chunk window.
    /// `upload_busy` refuses before storage; keep the same ciphertext and respect
    /// a short Retry-After without holding a session guard during the wait.
    fn retry_busy(&self, g: &Group<'_>, error: &RemoteError, attempt: u32) -> Result<bool> {
        let RemoteError::RateLimited { code, retry_after } = error else {
            return Ok(false);
        };
        if code != "upload_busy" || g.options.upload_busy == UploadBusyPolicy::Defer {
            return Ok(false);
        }
        let delay = retry_after.unwrap_or(Duration::from_secs(1));
        if attempt >= 2 || delay > MAX_INLINE_BUSY_DELAY {
            // Let background callers back off instead of spinning on a busy peer.
            return Ok(false);
        }
        let until = Instant::now() + delay.max(Duration::from_millis(10));
        loop {
            g.cancel.check()?;
            self.resume(g.request).map(drop)?;
            self.admit_transfer(g.request)?;
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(true);
            }
            thread::sleep(left.min(Duration::from_millis(50)));
        }
    }

    /// One blob PUT under policy admission and the aggregate byte budget, with
    /// exact retries on network errors or short busy refusals. A blob the server
    /// acknowledged is never re-sent, including when cancellation lands meanwhile.
    fn put_chunk(&self, g: &Group<'_>, id: Hash, sealed: &[u8]) -> Result<()> {
        let request = g.request;
        for attempt in 0..3 {
            crate::policy::wait_upload_admission(self, request, g.cancel)?;
            self.admit_transfer(request)?;
            g.cancel.check()?;
            self.limits.upload.charge(sealed.len() as u64, || {
                g.cancel.check()?;
                self.resume(request).map(drop)?;
                self.admit_transfer(request)
            })?;
            g.cancel.check()?;
            crate::policy::wait_upload_admission(self, request, g.cancel)?;
            self.admit_transfer(request)?;
            let reply = request.remote.put_blob(&id, sealed);
            // Preserve acknowledgements for journaling, but classify every error
            // (including the final attempt) against local interruption first.
            if reply.is_err() {
                g.cancel.check()?;
                self.resume(request).map(drop)?;
            }
            match reply {
                Err(RemoteError::Network(_)) if attempt < 2 => continue,
                Err(e) if self.retry_busy(g, &e, attempt)? => continue,
                other => {
                    other?;
                    return Ok(());
                }
            }
        }
        unreachable!()
    }

    /// Dispatches the held small blobs in shuffled batches (FORMAT §1) and
    /// journals each acknowledged batch before the next request.
    fn flush_small(
        &self,
        g: &Group<'_>,
        small: &mut Vec<SmallBlob>,
        small_bytes: &mut usize,
    ) -> Result<u64> {
        let request = g.request;
        // Random permutation across files (FORMAT §1): no file's blobs cluster.
        let seed = blake3::hash(&fmt::random_id()?);
        let mut order: Vec<usize> = (0..small.len()).collect();
        order.sort_by_cached_key(|i| {
            *blake3::keyed_hash(seed.as_bytes(), &i.to_le_bytes()).as_bytes()
        });
        let mut batches: Vec<(usize, usize)> = Vec::new();
        let mut begin = 0;
        let mut count = 0;
        let mut bytes = 0;
        for (position, &i) in order.iter().enumerate() {
            let len = small[i].sealed.len();
            if count == BATCH_BLOBS || (count > 0 && bytes + len > BATCH_BYTES) {
                batches.push((begin, position));
                begin = position;
                count = 0;
                bytes = 0;
            }
            count += 1;
            bytes += len;
        }
        if begin < order.len() {
            batches.push((begin, order.len()));
        }
        let mut credited = 0;
        for (begin, end) in batches {
            g.cancel.check()?;
            self.admit_transfer(request)?;
            let slice = &order[begin..end];
            let total: u64 = slice.iter().map(|&i| small[i].sealed.len() as u64).sum();
            let blobs: Vec<(Hash, &[u8])> = slice
                .iter()
                .map(|&i| (small[i].chunk.blob, small[i].sealed.as_slice()))
                .collect();
            let mut retries = 0;
            let reply = loop {
                crate::policy::wait_upload_admission(self, request, g.cancel)?;
                g.cancel.check()?;
                self.admit_transfer(request)?;
                self.limits.upload.charge(total, || {
                    g.cancel.check()?;
                    self.admit_transfer(request)
                })?;
                g.cancel.check()?;
                crate::policy::wait_upload_admission(self, request, g.cancel)?;
                self.admit_transfer(request)?;
                let reply = request.remote.put_blobs_batch(&blobs);
                if reply.is_err() {
                    g.cancel.check()?;
                    self.resume(request).map(drop)?;
                }
                match reply {
                    Err(RemoteError::Network(_)) if retries < 2 => retries += 1,
                    reply => break reply,
                }
            };
            reply?;
            let acked: Vec<(u64, Chunk)> = slice
                .iter()
                .map(|&i| (small[i].job, small[i].chunk))
                .collect();
            credited += acked.iter().map(|(_, chunk)| chunk.plain_len).sum::<u64>();
            self.queue_write(request, move |db| queue::record_many(db, &acked))?;
            *small_bytes -= total as usize;
        }
        small.clear();
        Ok(credited)
    }

    fn focus_moved(&self, g: &Group<'_>) -> Result<bool> {
        Ok(g.only.is_none() && self.resume(g.request)?.focus.generation != g.generation)
    }

    /// Publishes every finished file of the group in one writer record. A file
    /// whose manifest does not fit after the first op stays queued for the next
    /// round; the first one that cannot fit at all fails its job.
    fn publish_group(&self, g: &Group<'_>, files: &[File]) -> Result<Published> {
        let request = g.request;
        let cancel = g.cancel;
        self.mutation_with_seal(
            request,
            || {
                cancel.check()?;
                self.admit_transfer(request)
            },
            |p| {
                let mut published = Published {
                    done: Vec::new(),
                    emitted: Vec::new(),
                    failed: Vec::new(),
                };
                let mut ops: Vec<Op> = Vec::new();
                let mut budget = RecordBudget::default();
                for file in files {
                    cancel.check()?;
                    match self.plan_file(p, file, &mut ops, &mut budget, cancel) {
                        Ok(Some((node, emitted))) => {
                            published.done.push(Placed {
                                id: file.job.id,
                                node,
                            });
                            if emitted {
                                published.emitted.push((file.job.id, node));
                            }
                        }
                        Ok(None) => break,
                        Err(
                            e @ (SsyncError::Conflict(_)
                            | SsyncError::InvalidArgument(_)
                            | SsyncError::NotFound),
                        ) => {
                            published.failed.push((file.job.id, e.to_string()));
                        }
                        Err(e) => return Err(e),
                    }
                }
                Ok((ops, published))
            },
            |tx, rid, head, published| queue::record_attempts(tx, rid, head, &published.emitted),
        )
    }

    fn plan_file(
        &self,
        p: &Plan<'_>,
        file: &File,
        ops: &mut Vec<Op>,
        budget: &mut RecordBudget,
        cancel: &CancelToken,
    ) -> Result<Option<(Id, bool)>> {
        let job = &file.job;
        // Reconcile persisted attempt witnesses against authenticated history
        // before replanning, even if a later edit or rename superseded the node.
        match p.resolve_transfer_attempts(job.id)? {
            queue::AttemptResolution::Committed(node) => return Ok(Some((node, false))),
            queue::AttemptResolution::Ambiguous => {
                return Err(SsyncError::Conflict(
                    "cannot resolve prior upload commit against log history".into(),
                ));
            }
            queue::AttemptResolution::None => {}
        }
        // Published by an earlier attempt whose completion did not land.
        if p.contains_node(job.node)? {
            return Ok(Some((job.node, false)));
        }
        let key = p.transfer_key(job.id)?;
        let existing = p.child(job.parent, &job.name)?;
        let (id, dest, base_seq) = match existing {
            Some(node) => {
                if node.kind != NodeKind::File {
                    return Err(SsyncError::Conflict(
                        "file and directory names collide".into(),
                    ));
                }
                if job.conflict == ConflictPolicy::Skip {
                    return Ok(Some((browse::parse(&node.id)?, false)));
                }
                match job.conflict {
                    ConflictPolicy::Overwrite => {
                        let id = browse::parse(&node.id)?;
                        let src = p.source(id)?;
                        if src.file.as_ref().is_some_and(|f| {
                            f.file_key == key.as_bytes()
                                || f.key_slots.iter().any(|slot| slot == key.as_bytes())
                        }) {
                            return Ok(Some((id, false)));
                        }
                        (id, job.name.clone(), src.seq)
                    }
                    ConflictPolicy::KeepBoth => {
                        let mut dest = job.name.clone();
                        for n in 2.. {
                            cancel.check()?;
                            dest = available_name(&job.name, n);
                            if p.child(job.parent, &dest)?.is_none() {
                                break;
                            }
                        }
                        (job.node, dest, 0)
                    }
                    ConflictPolicy::Skip => unreachable!(),
                }
            }
            None => (job.node, job.name.clone(), 0),
        };
        // Plan against the committed catalog. A second operation on a pending
        // name must be replanned after the first is visible at the next head.
        if ops.iter().any(|op| {
            matches!(&op.kind, Some(fmt::record::op::Kind::Put(put))
                if put.parent_id == job.parent && (put.name == dest || put.id == id))
        }) {
            return Ok(None);
        }
        let mut info = FileInfo {
            format_version: file.version,
            key_slots: Vec::new(),
            chunk_key_slots: Vec::new(),
            size: job.size,
            content_hash: file.content_hash.to_vec(),
            file_key: key.as_bytes().to_vec(),
            chunk_size: file.chunk_size,
            chunk_ids: file
                .chunk_ids
                .iter()
                .flat_map(|h| h.iter())
                .copied()
                .collect(),
            thumb: file.thumb.clone(),
            media: Some(Media {
                mime: job.mime.clone(),
                width: job.width,
                height: job.height,
                duration_ms: job.duration_ms,
                taken_at_ms: job.taken_at_ms,
            }),
            chunk_lengths: file.chunk_lengths.clone(),
        };
        if let Some(delta) = &file.delta {
            if base_seq == 0 {
                return Err(SsyncError::Conflict("delta upload base disappeared".into()));
            }
            info = delta.build(&p.source(id)?, &info, &file.fingerprints, &key)?;
        }
        let op = Op::put(PutNode {
            id: id.to_vec(),
            parent_id: job.parent.to_vec(),
            name: dest,
            kind: fmt::NodeKind::File as i32,
            mtime_ms: job.mtime_ms,
            base_seq,
            file: Some(info),
        });
        let len = prost::encoding::message::encoded_len(5, &op);
        let v2 = budget.v2 || matches!(file.version, 2 | 3);
        let limit = if v2 { p.op_budget_v2() } else { p.op_budget() };
        if len > limit.saturating_sub(budget.used) {
            if ops.is_empty() {
                return Err(SsyncError::InvalidArgument(
                    "file manifest does not fit in a writer record".into(),
                ));
            }
            return Ok(None);
        }
        budget.used += len;
        budget.v2 = v2;
        ops.push(op);
        Ok(Some((id, true)))
    }
}

/// Runs independent chunk PUTs on scoped threads, at most `WORKERS` at a time,
/// and pairs every outcome with its piece so successes can be journaled.
fn parallel<T: Send>(items: Vec<T>, f: impl Fn(&T) -> Result<()> + Sync) -> Vec<(T, Result<()>)> {
    thread::scope(|s| {
        let handles: Vec<_> = items
            .into_iter()
            .map(|item| {
                s.spawn(|| {
                    let result = f(&item);
                    (item, result)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|e| std::panic::resume_unwind(e))
            })
            .collect()
    })
}

#[cfg(test)]
#[path = "c2_transfer_tests.rs"]
mod c2_transfer_tests;
