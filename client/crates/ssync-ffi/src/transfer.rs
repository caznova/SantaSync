//! C4 durable transfer queue (CLIENT_API §7.1). Jobs and their resumable journal
//! live in the SQLCipher store; the host supplies sources by job ID, so a
//! restarted app can skip durably acknowledged chunks after unlock. Node IDs
//! cross the ABI as canonical lowercase hex.
//!
//! The durable export queue (`export_*`) shares the store: the destination
//! directory is bound by identity at enqueue, a folder is streamed into the
//! journal by bounded pages, and only one export driver runs per session.
use crate::parity::{Progress, Source};
use crate::{ByteSource, CancelToken, Result, TransferProgress, Vault};
pub use ssync_core::{
    ExportJob, ExportKind, TransferJob, TransferKind, TransferRunOptions, TransferState,
    UploadBusyPolicy, WriterOptions,
};
use std::sync::Arc;

/// Vault-persisted controls for streaming, folder-sync and queued uploads.
/// Delta reveals equality only between versions of the same node.
#[uniffi::remote(Record)]
struct WriterOptions {
    compression: bool,
    delta: bool,
}

#[uniffi::remote(Enum)]
enum UploadBusyPolicy {
    RetryInline,
    Defer,
}

#[uniffi::remote(Record)]
struct TransferRunOptions {
    upload_busy: UploadBusyPolicy,
}

#[uniffi::remote(Enum)]
enum TransferKind {
    Upload,
}
#[uniffi::remote(Enum)]
enum TransferState {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}
#[uniffi::remote(Record)]
struct TransferJob {
    id: u64,
    kind: TransferKind,
    state: TransferState,
    parent_id: String,
    name: String,
    size: u64,
    bytes_done: u64,
    node_id: String,
    error: Option<String>,
}

/// What one export job produces: one file, or a folder recreated as a new
/// directory inside the destination.
#[uniffi::remote(Enum)]
enum ExportKind {
    File,
    Tree,
}
/// Durable view of one export job. `files_total`/`bytes_total` keep growing while
/// `feeding` is true (the directory walk is still streaming into the journal).
#[uniffi::remote(Record)]
struct ExportJob {
    id: u64,
    kind: ExportKind,
    state: TransferState,
    node_id: String,
    dest_dir: String,
    name: String,
    feeding: bool,
    files_total: u64,
    files_done: u64,
    files_failed: u64,
    bytes_total: u64,
    bytes_done: u64,
    error: Option<String>,
}

/// Resolves the source of a queued job at run time. A durable job never owns a
/// platform handle: after a restart the host re-opens the source by job id; the
/// driver checks the size and revalidates recorded chunk digests as it reads.
/// An error from `open` fails only that job.
#[uniffi::export(rust, foreign)]
pub trait TransferSources: Send + Sync {
    fn open(&self, job: u64) -> Result<Arc<dyn ByteSource>>;
}
struct Sources(Arc<dyn TransferSources>);
impl ssync_core::TransferSources for Sources {
    fn open<'s>(&'s self, job: u64) -> ssync_core::Result<Box<dyn ssync_core::ByteSource + 's>> {
        Ok(Box::new(Source(self.0.open(job)?)))
    }
}

#[uniffi::export]
impl Vault {
    pub fn set_writer_options(&self, options: WriterOptions) -> Result<()> {
        self.0.set_writer_options(options)
    }
    pub fn writer_options(&self) -> Result<WriterOptions> {
        self.0.writer_options()
    }
    /// Queues one upload durably (requires unlock). Validation mirrors
    /// `upload_stream`. Re-enqueueing identical still-queued work returns the
    /// existing job id instead of a duplicate. The returned id is stable across
    /// restarts; `transfer_list` is the durable view.
    pub fn transfer_enqueue(&self, req: crate::UploadRequest) -> Result<u64> {
        self.0.transfer_enqueue(req)
    }
    /// Newest first; at most 1,000 rows per page. Terminal rows stay until
    /// `transfer_remove`. `bytes_done` is the journaled (acknowledged) progress.
    pub fn transfer_list(&self, offset: u32, limit: u32) -> Result<Vec<TransferJob>> {
        self.0.transfer_list(offset, limit)
    }
    /// Marks unfinished work cancelled without discarding its journal. Use the
    /// call's cancellation token to interrupt an active driver first.
    pub fn transfer_cancel(&self, job: u64) -> Result<()> {
        self.0.transfer_cancel(job)
    }
    /// Re-queues failed or cancelled work.
    pub fn transfer_resume(&self, job: u64) -> Result<()> {
        self.0.transfer_resume(job)
    }
    /// Forgets a job and its journal. Blobs already on the server are left for GC.
    pub fn transfer_remove(&self, job: u64) -> Result<()> {
        self.0.transfer_remove(job)
    }
    /// Runs one queued job to a terminal state with this call's source. The
    /// returned job carries the published node (`node_id`) or the failure.
    pub fn transfer_run(
        &self,
        job: u64,
        source: Arc<dyn ByteSource>,
        progress: Arc<dyn TransferProgress>,
        cancel: Arc<CancelToken>,
    ) -> Result<TransferJob> {
        self.0
            .transfer_run(job, &Source(source), &Progress(progress), &cancel.0)
    }
    /// Like `transfer_run`, but lets the scheduling owner handle the first
    /// typed upload-busy refusal. `Defer` leaves the unfinished job queued
    /// with acknowledged chunks journaled and does not bypass admission.
    pub fn transfer_run_with_options(
        &self,
        job: u64,
        source: Arc<dyn ByteSource>,
        progress: Arc<dyn TransferProgress>,
        cancel: Arc<CancelToken>,
        options: TransferRunOptions,
    ) -> Result<TransferJob> {
        self.0.transfer_run_with_options(
            job,
            &Source(source),
            &Progress(progress),
            &cancel.0,
            options,
        )
    }

    /// Drains queued jobs in groups of at most `max_jobs`, prioritizing the
    /// active folder subtree, with bounded parallel workers, a small-blob batch
    /// lane and one writer record per group. Returns how many reached `Done`.
    /// Progress reports the group's aggregate acknowledged bytes. Only one
    /// driver runs per session; a second call fails with `Conflict`.
    pub fn transfer_run_queue(
        &self,
        max_jobs: u32,
        sources: Arc<dyn TransferSources>,
        progress: Arc<dyn TransferProgress>,
        cancel: Arc<CancelToken>,
    ) -> Result<u32> {
        self.0
            .transfer_run_queue(max_jobs, &Sources(sources), &Progress(progress), &cancel.0)
    }

    /// Like `transfer_run_queue`, with per-call upload-busy handling.
    /// `Defer` joins in-flight work and journals acknowledgements before
    /// returning the typed refusal to the scheduling owner.
    pub fn transfer_run_queue_with_options(
        &self,
        max_jobs: u32,
        sources: Arc<dyn TransferSources>,
        progress: Arc<dyn TransferProgress>,
        cancel: Arc<CancelToken>,
        options: TransferRunOptions,
    ) -> Result<u32> {
        self.0.transfer_run_queue_with_options(
            max_jobs,
            &Sources(sources),
            &Progress(progress),
            &cancel.0,
            options,
        )
    }

    /// `transfer_run_queue` with default options, restricted to `eligible` job
    /// ids: excluded jobs are never selected, opened or mutated. Focus
    /// reselection and window-boundary yielding apply within the set; an empty
    /// list runs nothing (never all). `max_jobs` must be within 1..=1000, the
    /// list at most 1,000 ids, and every id at most `i64::MAX`, or the call
    /// fails with `InvalidArgument`.
    pub fn transfer_run_queue_eligible(
        &self,
        eligible: Vec<u64>,
        max_jobs: u32,
        sources: Arc<dyn TransferSources>,
        progress: Arc<dyn TransferProgress>,
        cancel: Arc<CancelToken>,
    ) -> Result<u32> {
        self.0.transfer_run_queue_eligible(
            &eligible,
            max_jobs,
            &Sources(sources),
            &Progress(progress),
            &cancel.0,
            TransferRunOptions::default(),
        )
    }

    /// Queues a durable export of one file into the existing directory
    /// `dest_dir` (requires unlock). The directory's identity is pinned now; a
    /// resume against a replaced directory fails the job instead of writing
    /// elsewhere. `name` defaults to the file's display name; an existing name
    /// is never replaced.
    pub fn export_enqueue_file(
        &self,
        node_id: String,
        dest_dir: String,
        name: Option<String>,
    ) -> Result<u64> {
        self.0.export_enqueue_file(node_id, dest_dir, name)
    }
    /// Queues a durable export of a vault folder: a new directory `name`
    /// (default: the folder's display name) appears inside `dest_dir` once every
    /// file of the subtree is complete. The walk is streamed into the journal;
    /// each file is bound to the version seen while fed.
    pub fn export_enqueue_tree(
        &self,
        dir_id: String,
        dest_dir: String,
        name: Option<String>,
    ) -> Result<u64> {
        self.0.export_enqueue_tree(dir_id, dest_dir, name)
    }
    /// Newest first; at most 1,000 rows per page. `bytes_done` is the fsynced,
    /// journaled progress; `feeding` is true until the walk is complete.
    pub fn export_list(&self, offset: u32, limit: u32) -> Result<Vec<ExportJob>> {
        self.0.export_list(offset, limit)
    }
    /// Stops unfinished work without discarding staged prefixes or the walk
    /// cursor, so `export_resume` continues where it stopped.
    pub fn export_cancel(&self, job: u64) -> Result<()> {
        self.0.export_cancel(job)
    }
    /// Re-queues a failed or cancelled job; failed entries get one more try.
    pub fn export_resume(&self, job: u64) -> Result<()> {
        self.0.export_resume(job)
    }
    /// Forgets a job and its journal. Staging objects this job created (checked
    /// by identity) are removed; completed outputs are left in place.
    pub fn export_remove(&self, job: u64) -> Result<()> {
        self.0.export_remove(job)
    }
    /// Settles up to `max_jobs` exports in focus order and returns how many
    /// reached `Done`. Focus changes can yield a job at durable boundaries.
    /// Progress reports the current job's journaled bytes against its fed total.
    /// Only one export driver runs per session (`Conflict`); a call-level
    /// failure leaves the unfinished job `Queued`.
    pub fn export_run_queue(
        &self,
        max_jobs: u32,
        progress: Arc<dyn TransferProgress>,
        cancel: Arc<CancelToken>,
    ) -> Result<u32> {
        self.0
            .export_run_queue(max_jobs, &Progress(progress), &cancel.0)
    }
}
