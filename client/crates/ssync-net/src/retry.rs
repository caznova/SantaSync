use crate::*;
use std::{sync::Arc, thread, time::Duration};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Replay {
    Read,
    Write,
}

/// Opt-in honouring of `429 rate_limited` + `Retry-After` for operations that
/// only observe state. Writes (including content-addressed uploads and every
/// committing POST) are never resent on a 429: upload refusals stay typed for
/// the shared admission floor and the caller's `UploadBusyPolicy`.
///
/// Every bound is decided from the server's declared delays, never the clock:
/// a refusal is returned unchanged once `attempts` re-sends are used, when one
/// delay exceeds `max_wait`, or when waiting would exceed `budget` in total.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateLimitRetry {
    /// Re-sends after rate refusals, per call.
    pub attempts: u32,
    /// Largest single `Retry-After` the call waits out itself.
    pub max_wait: Duration,
    /// Ceiling on the summed rate-limit waits of one call.
    pub budget: Duration,
}

/// Retries transport failures, and (only with [`RateLimitRetry`]) rate
/// refusals of reads. The bound is on retries *after* the first attempt.
#[derive(Clone)]
pub struct RetryRemote<R> {
    inner: R,
    retries: u32,
    initial_delay: Duration,
    max_delay: Duration,
    rate_limit: Option<RateLimitRetry>,
    stop: Option<Arc<TransportInterrupt>>,
    run: Option<Arc<TransportInterrupt>>,
}

impl<R: Remote> RetryRemote<R> {
    pub fn new(inner: R) -> Self {
        Self::with_policy(inner, 3, Duration::from_millis(100), Duration::from_secs(1))
    }
    /// Replayed writes always wait at least 100 ms, even with a shorter read
    /// retry policy: a persistently failing server must not get a tight upload loop.
    pub fn with_policy(
        inner: R,
        retries: u32,
        initial_delay: Duration,
        max_delay: Duration,
    ) -> Self {
        Self {
            inner,
            retries,
            initial_delay,
            max_delay,
            rate_limit: None,
            stop: None,
            run: None,
        }
    }
    /// Wait out `429 rate_limited` on reads within `policy`. Off by default.
    pub fn with_rate_limit_retry(mut self, policy: RateLimitRetry) -> Self {
        self.rate_limit = Some(policy);
        self
    }
    /// Make every backoff wake on `stop`. An interrupted wait returns the
    /// error that caused it without another attempt.
    pub fn with_interrupt(mut self, stop: Arc<TransportInterrupt>) -> Self {
        self.stop = Some(stop);
        self
    }
    #[cfg(feature = "async-fixture")]
    pub fn inner(&self) -> &R {
        &self.inner
    }
    /// `false` when interrupted.
    fn pause(&self, wait: Duration) -> bool {
        match (&self.stop, &self.run) {
            (Some(stop), None) | (None, Some(stop)) => !stop.wait_timeout(wait),
            (None, None) => {
                thread::sleep(wait);
                true
            }
            (Some(handle), Some(run)) => {
                const SLICE: Duration = Duration::from_millis(10);
                let mut left = wait;
                loop {
                    if handle.is_interrupted() || run.wait_timeout(left.min(SLICE)) {
                        return false;
                    }
                    left = left.saturating_sub(SLICE);
                    if left.is_zero() {
                        return !handle.is_interrupted();
                    }
                }
            }
        }
    }
    fn rate_wait(&self, error: &RemoteError, used: u32, waited: Duration) -> Option<Duration> {
        let policy = self.rate_limit?;
        let RemoteError::RateLimited {
            code,
            retry_after: Some(wait),
        } = error
        else {
            return None;
        };
        (code == "rate_limited"
            && used < policy.attempts
            && *wait <= policy.max_wait
            && waited.checked_add(*wait)? <= policy.budget)
            .then_some(*wait)
    }
    fn run<T>(
        &self,
        replay: Replay,
        mut call: impl FnMut(&R) -> RemoteResult<T>,
    ) -> RemoteResult<T> {
        let mut unknown = None;
        let mut left = self.retries;
        let mut delay = self.initial_delay.min(self.max_delay);
        let mut rate_used = 0;
        let mut rate_waited = Duration::ZERO;
        loop {
            let e = match call(&self.inner) {
                Ok(v) => return Ok(v),
                Err(e) => e,
            };
            if matches!(e, RemoteError::Network(_)) && left > 0 {
                left -= 1;
                let wait = if replay == Replay::Write {
                    // A later failure says nothing about this attempt. Only a
                    // successful replay confirms the operation as a whole.
                    unknown.get_or_insert_with(|| e.clone());
                    delay.max(Duration::from_millis(100))
                } else {
                    delay
                };
                if !self.pause(wait) {
                    return Err(unknown.unwrap_or(e));
                }
                delay = delay.saturating_mul(2).min(self.max_delay);
                continue;
            }
            // A rate refusal stored nothing; only reads may be sent again.
            if replay == Replay::Read
                && let Some(wait) = self.rate_wait(&e, rate_used, rate_waited)
            {
                rate_used += 1;
                rate_waited += wait;
                if !self.pause(wait) {
                    return Err(e);
                }
                continue;
            }
            return Err(unknown.unwrap_or(e));
        }
    }
}

// health, stats, fetch_blobs_batch, get_blob, has_blob, missing_blobs, get_vault, read_log,
// log_head and wait_log only observe state. A repeated read may see newer data; it cannot alter the server.
impl<R: Remote> Remote for RetryRemote<R> {
    fn upload_admission(&self) -> Option<std::sync::Arc<UploadAdmission>> {
        self.inner.upload_admission()
    }
    /// The same retry policy over the inner private pool. Its backoffs also
    /// wake on `stop`; no private pool is offered when the inner has none.
    fn disposable(&self, stop: Arc<TransportInterrupt>) -> Option<Arc<dyn Remote>> {
        let inner = Private(self.inner.disposable(stop.clone())?);
        Some(Arc::new(RetryRemote {
            inner,
            retries: self.retries,
            initial_delay: self.initial_delay,
            max_delay: self.max_delay,
            rate_limit: self.rate_limit,
            stop: self.stop.clone(),
            run: Some(stop),
        }))
    }
    fn health(&self) -> RemoteResult<ServerHealth> {
        self.run(Replay::Read, |r| r.health())
    }
    fn put_blobs_batch(&self, b: &[(BlobId, &[u8])]) -> RemoteResult<BatchPutResult> {
        self.run(Replay::Write, |r| r.put_blobs_batch(b))
    }
    fn fetch_blobs_batch(&self, ids: &[BlobId]) -> RemoteResult<BatchFetchResult> {
        self.run(Replay::Read, |r| r.fetch_blobs_batch(ids))
    }
    fn stats(&self) -> RemoteResult<ServerStats> {
        self.run(Replay::Read, |r| r.stats())
    }
    fn put_blob(&self, id: &BlobId, bytes: &[u8]) -> RemoteResult<PutOutcome> {
        // Immutable, content-addressed PUT: a lost 201 may become AlreadyPresent.
        self.run(Replay::Write, |r| r.put_blob(id, bytes))
    }
    fn get_blob(&self, id: &BlobId) -> RemoteResult<Vec<u8>> {
        self.run(Replay::Read, |r| r.get_blob(id))
    }
    fn has_blob(&self, id: &BlobId) -> RemoteResult<bool> {
        self.run(Replay::Read, |r| r.has_blob(id))
    }
    fn missing_blobs(&self, ids: &[BlobId]) -> RemoteResult<Vec<BlobId>> {
        self.run(Replay::Read, |r| r.missing_blobs(ids))
    }
    fn get_vault(&self) -> RemoteResult<Option<VaultHeader>> {
        self.run(Replay::Read, |r| r.get_vault())
    }
    fn create_vault(&self, bytes: &[u8]) -> RemoteResult<()> {
        // A lost success must not turn into a refusal from a second attempt.
        self.inner.create_vault(bytes)
    }
    fn replace_vault(&self, bytes: &[u8], etag: &str) -> RemoteResult<()> {
        self.inner.replace_vault(bytes, etag)
    }
    fn append_log(&self, id: &RecordId, bytes: &[u8], expect: Option<u64>) -> RemoteResult<u64> {
        // Server deduplicates this exact (id, payload) before checking expect_head.
        self.run(Replay::Write, |r| r.append_log(id, bytes, expect))
    }
    fn read_log(&self, after: u64, limit: u32, max_bytes: u64) -> RemoteResult<LogPage> {
        self.run(Replay::Read, |r| r.read_log(after, limit, max_bytes))
    }
    fn log_head(&self) -> RemoteResult<u64> {
        self.run(Replay::Read, |r| r.log_head())
    }
    fn wait_log(&self, after: u64, timeout_s: u32) -> RemoteResult<u64> {
        self.run(Replay::Read, |r| r.wait_log(after, timeout_s))
    }
}

/// A disposable pool behind the same retry policy. Forwards exactly the
/// surface `RetryRemote` itself exposes.
struct Private(Arc<dyn Remote>);
impl Remote for Private {
    fn upload_admission(&self) -> Option<Arc<UploadAdmission>> {
        self.0.upload_admission()
    }
    fn disposable(&self, stop: Arc<TransportInterrupt>) -> Option<Arc<dyn Remote>> {
        self.0.disposable(stop)
    }
    fn health(&self) -> RemoteResult<ServerHealth> {
        self.0.health()
    }
    fn put_blobs_batch(&self, b: &[(BlobId, &[u8])]) -> RemoteResult<BatchPutResult> {
        self.0.put_blobs_batch(b)
    }
    fn fetch_blobs_batch(&self, ids: &[BlobId]) -> RemoteResult<BatchFetchResult> {
        self.0.fetch_blobs_batch(ids)
    }
    fn stats(&self) -> RemoteResult<ServerStats> {
        self.0.stats()
    }
    fn put_blob(&self, id: &BlobId, bytes: &[u8]) -> RemoteResult<PutOutcome> {
        self.0.put_blob(id, bytes)
    }
    fn get_blob(&self, id: &BlobId) -> RemoteResult<Vec<u8>> {
        self.0.get_blob(id)
    }
    fn has_blob(&self, id: &BlobId) -> RemoteResult<bool> {
        self.0.has_blob(id)
    }
    fn missing_blobs(&self, ids: &[BlobId]) -> RemoteResult<Vec<BlobId>> {
        self.0.missing_blobs(ids)
    }
    fn get_vault(&self) -> RemoteResult<Option<VaultHeader>> {
        self.0.get_vault()
    }
    fn create_vault(&self, bytes: &[u8]) -> RemoteResult<()> {
        self.0.create_vault(bytes)
    }
    fn replace_vault(&self, bytes: &[u8], etag: &str) -> RemoteResult<()> {
        self.0.replace_vault(bytes, etag)
    }
    fn append_log(&self, id: &RecordId, bytes: &[u8], expect: Option<u64>) -> RemoteResult<u64> {
        self.0.append_log(id, bytes, expect)
    }
    fn read_log(&self, after: u64, limit: u32, max_bytes: u64) -> RemoteResult<LogPage> {
        self.0.read_log(after, limit, max_bytes)
    }
    fn log_head(&self) -> RemoteResult<u64> {
        self.0.log_head()
    }
    fn wait_log(&self, after: u64, timeout_s: u32) -> RemoteResult<u64> {
        self.0.wait_log(after, timeout_s)
    }
}
