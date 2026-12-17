//! Durable export queue (CLIENT_API §7.1, C4 export half). Separate from the
//! upload `transfer` engine and from `ssync-writer`.
//!
//! - `store`: SQLCipher job, directory and entry journal tables (lazily created,
//!   like `transfer_jobs`; the v5 store version is unchanged).
//! - `dest`: version-bound verified destinations. The destination directory's
//!   identity is pinned at enqueue; every reopen walks one component at a time
//!   with `O_NOFOLLOW`, re-checks each pinned directory identity and refuses a
//!   staging file that is not the one this job created.
//! - `feeder`: streams a vault directory tree into the journal one bounded page
//!   at a time with a durable keyset cursor, so a tree of any size is never
//!   materialized in memory and a restart resumes the walk where it stopped.
//! - `driver`: runs entries with a bounded ordered read-ahead window, fsyncs
//!   the staged prefix before journaling its chunk digests, verifies the whole
//!   file against the bound version's content hash and publishes with a
//!   no-replace rename.
//!
//! Each entry is bound to the exact vault version `(src, op)` seen when it was
//! fed. A later edit, move or delete of that node fails only that entry
//! ("source changed"); bytes of two versions are never mixed in one output.
mod dest;
mod driver;
mod feeder;
mod store;

use crate::{
    CancelToken, NodeKind, Result, SsyncError, TransferProgress, TransferState, Vault, browse,
};
use std::path::Path;

/// What one export job produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportKind {
    /// One file written into an existing destination directory.
    File,
    /// A vault folder recreated as a new directory inside the destination.
    Tree,
}

/// Durable view of one export job. `files_total`/`bytes_total` grow while the
/// directory feeder is still walking (`feeding`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportJob {
    pub id: u64,
    pub kind: ExportKind,
    pub state: TransferState,
    pub node_id: String,
    /// Destination directory chosen at enqueue (already existing).
    pub dest_dir: String,
    /// Output name inside `dest_dir` (file or top directory).
    pub name: String,
    pub feeding: bool,
    pub files_total: u64,
    pub files_done: u64,
    pub files_failed: u64,
    pub bytes_total: u64,
    pub bytes_done: u64,
    pub error: Option<String>,
}

fn valid_output_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\0']) && name.len() <= 255
}

impl Vault {
    /// Queues a durable export of one file into the existing directory
    /// `dest_dir`. `name` defaults to the file's display name. The destination
    /// directory identity is pinned now; resuming against a replaced directory
    /// fails the job instead of writing elsewhere.
    pub fn export_enqueue_file(
        &self,
        node_id: String,
        dest_dir: String,
        name: Option<String>,
    ) -> Result<u64> {
        self.export_enqueue(ExportKind::File, node_id, dest_dir, name)
    }

    /// Queues a durable export of a vault folder: a new directory `name`
    /// (default: the folder's display name) is created inside `dest_dir` and the
    /// subtree is streamed into it by the directory feeder.
    pub fn export_enqueue_tree(
        &self,
        dir_id: String,
        dest_dir: String,
        name: Option<String>,
    ) -> Result<u64> {
        self.export_enqueue(ExportKind::Tree, dir_id, dest_dir, name)
    }

    fn export_enqueue(
        &self,
        kind: ExportKind,
        node_id: String,
        dest_dir: String,
        name: Option<String>,
    ) -> Result<u64> {
        let request = self.unlocked()?.request()?;
        let node = browse::parse(&node_id)?;
        let roots = {
            let g = self.resume(&request)?;
            dest::forbidden(&g)?
        };
        let dir = dest::open(Path::new(&dest_dir), &roots)?;
        let ident = crate::export::identity(&dir)?;
        let want = match kind {
            ExportKind::File => NodeKind::File,
            ExportKind::Tree => NodeKind::Dir,
        };
        self.work(
            &request,
            |_| Ok(()),
            move |disk, (), stop| {
                crate::work::check(stop)?;
                store::create(&mut disk.db, kind, &node, want, &dest_dir, ident, name)
            },
            |_, id| Ok(id),
        )
    }

    /// Newest first; at most 1,000 per page. Terminal jobs stay until removed.
    pub fn export_list(&self, offset: u32, limit: u32) -> Result<Vec<ExportJob>> {
        if limit > 1000 {
            return Err(SsyncError::InvalidArgument(
                "export page exceeds 1000".into(),
            ));
        }
        self.query(|db, stop| store::list(db, offset, limit, stop))
    }

    /// Stops unfinished work. Staged prefixes and the walk cursor stay
    /// journaled, so `export_resume` continues without refetching them.
    pub fn export_cancel(&self, id: u64) -> Result<()> {
        self.export_set(id, |s| {
            matches!(
                s,
                TransferState::Queued | TransferState::Running | TransferState::Failed
            )
            .then_some(TransferState::Cancelled)
        })
    }

    /// Re-queues failed or cancelled work; failed entries get one more try.
    pub fn export_resume(&self, id: u64) -> Result<()> {
        self.export_set(id, |s| {
            matches!(s, TransferState::Failed | TransferState::Cancelled)
                .then_some(TransferState::Queued)
        })
    }

    fn export_set(
        &self,
        id: u64,
        next: impl FnOnce(TransferState) -> Option<TransferState> + Send + 'static,
    ) -> Result<()> {
        let request = self.unlocked()?.request()?;
        let lane = self.resume(&request)?.export_lane.clone();
        let _admin = store::try_lane(&lane)?;
        self.work(
            &request,
            |_| Ok(()),
            move |disk, (), stop| {
                crate::work::check(stop)?;
                let state = store::state(&disk.db, id)?.ok_or(SsyncError::NotFound)?;
                if let Some(to) = next(state) {
                    store::set_state(&mut disk.db, id, to, None, to == TransferState::Queued)?;
                }
                Ok(())
            },
            |_, ()| Ok(()),
        )
    }

    /// Forgets a job and its journal. Staging files this job created (checked by
    /// identity) are removed; completed outputs are left in place.
    pub fn export_remove(&self, id: u64) -> Result<()> {
        let request = self.unlocked()?.request()?;
        let lane = self.resume(&request)?.export_lane.clone();
        let _admin = store::try_lane(&lane)?;
        self.export_cleanup(&request, id)?;
        let removed = self.work(
            &request,
            |_| Ok(()),
            move |disk, (), stop| {
                crate::work::check(stop)?;
                store::remove(&mut disk.db, id)
            },
            |_, r| Ok(r),
        )?;
        if removed {
            Ok(())
        } else {
            Err(SsyncError::NotFound)
        }
    }

    /// Settles up to `max_jobs` exports (active subtree first, oldest per tier).
    /// Returns how many reached `Done`. A focus change can yield at a durable
    /// boundary; repeated yields may end the call early with work still queued.
    /// A call-level failure (lock,
    /// cancellation, policy, network, disk full) leaves the job `Queued` with its
    /// journal; a destination that changed identity fails only that job; a
    /// source that changed or vanished fails only that entry. `progress` reports
    /// the current job's journaled bytes against its fed total.
    pub fn export_run_queue(
        &self,
        max_jobs: u32,
        progress: &dyn TransferProgress,
        cancel: &CancelToken,
    ) -> Result<u32> {
        if max_jobs == 0 || max_jobs > 1000 {
            return Err(SsyncError::InvalidArgument("jobs must be 1..=1000".into()));
        }
        let request = self.unlocked()?.request()?;
        self.run_exports(&request, max_jobs, progress, cancel)
    }
}
