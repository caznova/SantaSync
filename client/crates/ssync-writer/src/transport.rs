use ssync_net::{HttpRemote, MemoryRemote, Remote, RetryRemote, TransportInterrupt};
use std::sync::Arc;

/// Leaf transport: `append_log` makes at most one attempt, without backoff.
/// Custom transports must implement this explicitly. There is deliberately no
/// blanket implementation for `Remote`, nor one for `RetryRemote`.
pub trait SingleAttemptRemote: Remote {}
impl SingleAttemptRemote for HttpRemote {}
impl SingleAttemptRemote for MemoryRemote {}

/// Both handles address the same server. Only the leaf handles committing POSTs.
pub trait WriterTransport {
    fn requests(&self) -> &dyn Remote;
    fn commits(&self) -> &dyn SingleAttemptRemote;
    fn import_interrupt(&self) -> Option<&TransportInterrupt> {
        None
    }
}
impl<R: SingleAttemptRemote> WriterTransport for R {
    fn requests(&self) -> &dyn Remote {
        self
    }
    fn commits(&self) -> &dyn SingleAttemptRemote {
        self
    }
}

/// Bounded retries for reads and immutable uploads, never for the committing POST.
pub struct ImportRetries<R> {
    requests: RetryRemote<R>,
    commits: R,
    stop: Option<Arc<TransportInterrupt>>,
}
impl<R: SingleAttemptRemote + Clone> ImportRetries<R> {
    pub fn new(remote: R) -> Self {
        Self {
            requests: RetryRemote::new(remote.clone()),
            commits: remote,
            stop: None,
        }
    }

    pub fn into_leaf(self) -> R {
        self.commits
    }

    pub fn with_interrupt(mut self, stop: Arc<TransportInterrupt>) -> Self {
        self.requests = self.requests.with_interrupt(stop.clone());
        self.stop = Some(stop);
        self
    }
}
impl<R: SingleAttemptRemote> WriterTransport for ImportRetries<R> {
    fn requests(&self) -> &dyn Remote {
        &self.requests
    }
    fn commits(&self) -> &dyn SingleAttemptRemote {
        &self.commits
    }
    fn import_interrupt(&self) -> Option<&TransportInterrupt> {
        self.stop.as_deref()
    }
}
