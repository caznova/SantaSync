//! Per-vault logical quota: `blob_bytes + log_bytes` plus in-flight uploads.
use crate::{
    App,
    blobs::Id,
    error::{Error, Result},
};
use std::{
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

pub(crate) struct Quota {
    limit: Option<u64>,
    gate: tokio::sync::Mutex<()>,
    inflight: Arc<AtomicU64>,
}

/// Bytes charged to the quota until the write is counted in the stats.
pub(crate) struct Hold(Arc<AtomicU64>, u64);

impl Drop for Hold {
    fn drop(&mut self) {
        self.0.fetch_sub(self.1, Ordering::AcqRel);
    }
}

impl Quota {
    pub fn new(limit: Option<u64>) -> Self {
        Self {
            limit: limit.filter(|q| *q > 0),
            gate: Default::default(),
            inflight: Default::default(),
        }
    }

    pub fn limit(&self) -> Option<u64> {
        self.limit
    }

    /// The in-flight total is read before the stats: a write finishing in
    /// between is counted twice (refused early), never missed.
    // ponytail: every reservation sums the 256 blob shards and takes a journal
    // turn; keep a running used-bytes counter if quota writes become a hotspot.
    pub async fn reserve(&self, app: &App, bytes: u64) -> Result<Hold> {
        let Some(limit) = self.limit else {
            return Ok(Hold(self.inflight.clone(), 0));
        };
        let _gate = self.gate.lock().await;
        if bytes != 0 {
            let inflight = self.inflight.load(Ordering::Acquire);
            let (_, _, log) = app.db.stats().await?;
            let blobs = app.blobs.clone();
            let (_, stored) = crate::storage_job(move || blobs.stats())
                .await
                .map_err(|_| Error::Internal)??;
            let total = [inflight, log, stored, bytes]
                .into_iter()
                .fold(0, u64::saturating_add);
            if total > limit {
                return Err(Error::InsufficientStorage);
            }
        }
        self.inflight.fetch_add(bytes, Ordering::AcqRel);
        Ok(Hold(self.inflight.clone(), bytes))
    }

    /// Charge only blobs that are not stored yet, so retries succeed when full.
    pub async fn reserve_blobs(&self, app: &App, uploads: Vec<(Id, u64)>) -> Result<Hold> {
        let mut bytes = 0;
        if self.limit.is_some() {
            let blobs = app.blobs.clone();
            bytes = crate::storage_job(move || blobs.absent_bytes(&uploads))
                .await
                .map_err(|_| Error::Internal)??;
        }
        self.reserve(app, bytes).await
    }

    /// Run a commit while holding `guards`. With a quota the commit is detached,
    /// so a disconnecting client cannot release its charge before it lands.
    pub async fn commit<T: Send + 'static>(
        &self,
        guards: impl Send + 'static,
        op: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        let op = async move {
            let _guards = guards;
            op.await
        };
        if self.limit.is_none() {
            return op.await;
        }
        tokio::spawn(op).await.map_err(|_| Error::Internal)?
    }
}
