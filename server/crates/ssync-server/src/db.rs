//! The one serialized storage worker. It owns the journal and its index;
//! nothing in the worker waits on a network socket or a request body.
pub(crate) use crate::journal::{Id as RecordId, MAX_RECORD, MAX_VAULT};
use crate::{
    directory::Directory,
    error::{Error, Result},
    journal::Journal,
    spool::Spool,
};
use std::{sync::Arc, time::Duration};
use tokio::sync::{mpsc, oneshot, watch};

type Job = Box<dyn FnOnce(&mut Journal) + Send>;
pub(crate) type Closed = oneshot::Receiver<()>;
pub(crate) struct Committed {
    pub bytes: u64,
    pub head: u64,
    pub vault: Option<([u8; 32], Vec<u8>)>,
}
#[derive(Clone)]
pub(crate) struct Db {
    jobs: mpsc::Sender<Job>,
    pub fence: crate::journal::DamageFence,
    head: watch::Sender<u64>,
    /// Mutation epoch for GC plan invalidation, bumped at commit points.
    epoch: Arc<crate::gc::Epoch>,
}
impl Db {
    pub fn open(
        dir: Arc<Directory>,
        mut journal: Journal,
        epoch: Arc<crate::gc::Epoch>,
    ) -> std::io::Result<(Self, Closed)> {
        let fence = journal.fence.clone();
        let head = watch::channel(journal.index.head()).0;
        let (jobs, mut queue) = mpsc::channel::<Job>(32);
        let (closed, rx) = oneshot::channel();
        std::thread::Builder::new()
            .name("ssync-journal".into())
            .spawn(move || {
                while let Some(job) = queue.blocking_recv() {
                    job(&mut journal)
                }
                drop(journal);
                drop(dir);
                let _ = closed.send(());
            })?;
        Ok((
            Self {
                jobs,
                head,
                fence,
                epoch,
            },
            rx,
        ))
    }
    async fn run<T: Send + 'static>(
        &self,
        op: impl FnOnce(&mut Journal) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (tx, rx) = oneshot::channel();
        self.jobs
            .send(Box::new(move |j| {
                if !tx.is_closed() {
                    let _ = tx.send(op(j));
                }
            }))
            .await
            .map_err(|_| Error::Internal)?;
        rx.await.map_err(|_| Error::Internal)?
    }
    pub async fn admit_write(&self) -> Result<()> {
        self.fence.admit()?;
        self.run(|j| j.check_file()).await
    }
    /// Journal conditions and every successful answer (including no-op retries)
    /// are decided in one worker turn, on the named file at the expected EOF.
    /// The lease's final entry gate runs inside the executing turn, before any
    /// mutation-capable check; a denied lease never enters that decision.
    async fn write_job<T: Send + 'static>(
        &self,
        lease: &crate::auth::Identity,
        op: impl FnOnce(&mut Journal) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let lease = lease.clone();
        self.run(move |j| {
            let _entered = lease.try_enter().ok_or(Error::Unauthorized)?;
            j.barrier()?;
            j.check_file()?;
            let result = op(j);
            // Preserve the actual diagnostic when the operation itself found
            // damage; otherwise check the namespace even for a no-op reply.
            if j.fence.admit().is_ok() {
                j.check_file()?;
            }
            result
        })
        .await
    }
    pub fn blob_barrier(&self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.jobs
            .blocking_send(Box::new(move |j| {
                let _ = tx.send(j.check_lock().and_then(|()| j.barrier()));
            }))
            .map_err(|_| Error::Internal)?;
        rx.blocking_recv().map_err(|_| Error::Internal)?
    }
    pub async fn stats(&self) -> Result<(bool, u64, u64)> {
        self.run(|j| Ok((j.index.vault.is_some(), j.index.head(), j.index.log_bytes)))
            .await
    }
    pub async fn has_record(&self, id: RecordId) -> Result<bool> {
        self.run(move |j| Ok(j.index.sequence(&id).is_some())).await
    }
    pub async fn get_vault(&self) -> Result<(String, Vec<u8>)> {
        self.run(|j| {
            let (etag, body) = j.read_vault()?;
            Ok((hex::encode(etag), body))
        })
        .await
    }
    /// Committed journal length, log head and vault header of one worker turn.
    pub async fn committed(&self) -> Result<Committed> {
        self.run(|j| {
            j.check_file()?;
            Ok(Committed {
                bytes: j.committed(),
                head: j.index.head(),
                vault: match j.index.vault {
                    Some(_) => Some(j.read_vault()?),
                    None => None,
                },
            })
        })
        .await
    }
    /// `(committed length, bytes)` from `offset`, at most `max` bytes.
    pub async fn journal_range(&self, offset: u64, max: u64) -> Result<(u64, Vec<u8>)> {
        self.run(move |j| Ok((j.committed(), j.read_committed(offset, max)?)))
            .await
    }
    /// Verify and append replicated frames; returns the unconsumed remainder.
    pub async fn extend_verified(&self, mut bytes: Vec<u8>) -> Result<Vec<u8>> {
        let head = self.head.clone();
        self.run(move |j| {
            let used = j.extend_verified(&bytes)?;
            head.send_replace(j.index.head());
            bytes.drain(..used);
            Ok(bytes)
        })
        .await
    }
    /// A committed vault replacement invalidates any open GC plan snapshot.
    pub(crate) fn bump_epoch(&self) {
        self.epoch.bump();
    }
    pub async fn vault_matches(
        &self,
        lease: &crate::auth::Identity,
        expected: Option<String>,
    ) -> Result<bool> {
        self.write_job(lease, move |j| j.vault_matches(expected.as_deref()))
            .await
    }
    pub async fn put_vault(
        &self,
        lease: &crate::auth::Identity,
        expected: Option<String>,
        payload: Spool,
    ) -> Result<String> {
        let epoch = self.epoch.clone();
        self.write_job(lease, move |j| {
            let body = payload.into_bytes()?;
            if !j.vault_matches(expected.as_deref())? {
                return Err(Error::Precondition);
            }
            let etag = blake3::hash(&body);
            j.vault(etag.as_bytes(), &body)?;
            // Commit point: the replacement is durable in this turn.
            epoch.bump();
            Ok(etag.to_hex().to_string())
        })
        .await
    }
    pub async fn append(
        &self,
        lease: &crate::auth::Identity,
        id: RecordId,
        expect: Option<u64>,
        payload: Spool,
        device: Option<String>,
    ) -> Result<(bool, u64)> {
        let head = self.head.clone();
        let epoch = self.epoch.clone();
        self.write_job(lease, move |j| {
            let body = payload.into_bytes()?;
            if j.index.vault.is_none() {
                return Err(Error::NotFound);
            }
            if let Some(n) = j.index.sequence(&id) {
                let mut frame = Vec::new();
                let (_, prior) = j.read_record(n, &mut frame)?;
                if prior == body {
                    return Ok((false, n));
                }
                return Err(Error::Conflict);
            }
            let n = j.index.head();
            if expect.is_some_and(|e| e != n) {
                return Err(Error::HeadMismatch(n));
            }
            j.record(id, device.as_deref().unwrap_or_default(), &body)?;
            head.send_replace(n + 1);
            // Commit point: the record is durable in this turn.
            epoch.bump();
            Ok((true, n + 1))
        })
        .await
    }
    pub fn waiting_polls(&self) -> usize {
        self.head.receiver_count()
    }
    pub fn head(&self) -> u64 {
        *self.head.borrow()
    }
    /// One coherent GC snapshot in a single serialized worker turn: the
    /// vault header ETag, the log head and the mutation epoch are captured at
    /// one point of the serialized commit order, so the three can never
    /// disagree across generations. Plan creation and seal/sweep coherence
    /// checks decide only on snapshots from this turn.
    pub async fn gc_snapshot(&self) -> Result<crate::gc::CheckedSnapshot> {
        let epoch = self.epoch.clone();
        self.run(move |j| {
            if j.index.vault.is_none() {
                return Err(Error::NotFound);
            }
            let (etag, _) = j.read_vault()?;
            Ok(crate::gc::CheckedSnapshot {
                head: j.index.head(),
                vault_etag: hex::encode(etag),
                epoch: epoch.get(),
                prefix: Some(j.index.prefix),
            })
        })
        .await
    }
    pub async fn wait(&self, after: u64, timeout: Duration) -> u64 {
        let mut rx = self.head.subscribe();
        let _ = tokio::time::timeout(timeout, rx.wait_for(|s| *s > after)).await;
        self.head()
    }
    pub async fn page(
        &self,
        first: u64,
        end: u64,
        budget: u64,
        replies: &crate::reply::Budget,
    ) -> Result<axum::body::Bytes> {
        // The index is append-only. Fix the range and exact wire size before
        // waiting for reply memory, without blocking the storage worker.
        let (last, bytes) = self
            .run(move |j| {
                let mut remaining = budget;
                let mut bytes = 0;
                let mut last = first;
                for seq in first..=end {
                    let len = j.index.records[(seq - 1) as usize].len;
                    if seq != first && u64::from(len) > remaining {
                        break;
                    }
                    last = seq;
                    bytes += 28 + len as usize;
                    remaining = remaining.saturating_sub(u64::from(len));
                }
                Ok((last, bytes))
            })
            .await?;
        let lease = replies.reserve(bytes).await;
        self.run(move |j| {
            let mut out = Vec::with_capacity(bytes);
            let mut frame = Vec::new();
            for seq in first..=last {
                let (id, payload) = j.read_record(seq, &mut frame)?;
                out.extend_from_slice(&seq.to_be_bytes());
                out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
                out.extend_from_slice(&id);
                out.extend_from_slice(payload);
            }
            Ok(lease.attach(out))
        })
        .await
    }
    pub async fn checkpoint_prefix(&self, seq: u64) -> Result<[u8; 32]> {
        self.run(move |j| compute_prefix(j, seq)).await
    }
    pub async fn publish_checkpoint(
        &self,
        lease: &crate::auth::Identity,
        checkpoint: std::sync::Arc<crate::checkpoint::CheckpointStore>,
        expected: Option<[u8; 32]>,
        bindings: crate::checkpoint::Bindings,
        staged: crate::checkpoint::Staged,
    ) -> Result<
        std::result::Result<crate::checkpoint::PutOutcome, crate::checkpoint::CheckpointError>,
    > {
        let epoch = self.epoch.clone();
        self.write_job(lease, move |j| {
            j.check_lock()?;
            j.barrier()?;
            let (vault_etag_now, _) = j.read_vault()?;
            let head = j.index.head();
            if bindings.seq > head {
                return Ok(Err(crate::checkpoint::CheckpointError::BadSeq(
                    "checkpoint seq beyond log head",
                )));
            }
            let expected_prefix = compute_prefix(j, bindings.seq)?;
            if bindings.prefix != expected_prefix {
                return Ok(Err(crate::checkpoint::CheckpointError::Precondition(
                    "Checkpoint prefix does not match verified history",
                )));
            }
            let outcome = checkpoint.commit(expected, bindings, vault_etag_now, head, staged);
            // Commit point: the checkpoint slot is durable in this turn. The
            // epoch bump is ordered inside the same publication turn, so the
            // publication decision and its plan invalidation are one
            // serialized step — never publish-then-bump from a handler, which
            // would leave a window where a plan freezes over a store that
            // already moved.
            if outcome.is_ok() {
                epoch.bump();
            }
            Ok(outcome)
        })
        .await
    }
}

pub(crate) fn compute_prefix(j: &mut Journal, seq: u64) -> Result<[u8; 32]> {
    let mut d = *blake3::hash(b"ssync/checkpoint-prefix/1").as_bytes();
    let mut frame = Vec::new();
    for i in 1..=seq {
        let (id, payload) = j.read_record(i, &mut frame)?;
        let mut h = blake3::Hasher::new();
        h.update(&d);
        h.update(&i.to_be_bytes());
        h.update(&(payload.len() as u32).to_be_bytes());
        h.update(&id);
        h.update(payload);
        d = *h.finalize().as_bytes();
    }
    Ok(d)
}
