//! Stop at a real response boundary without estimating how fast a worker is running.
use ssync_net::{
    BatchPutResult, BlobId, CallKind, LogPage, PutOutcome, RecordId, Remote, RemoteResult,
    ServerStats, VaultHeader,
};
use std::sync::{Arc, Mutex, mpsc};

type FetchMap =
    fn(RemoteResult<ssync_net::BatchFetchResult>) -> RemoteResult<ssync_net::BatchFetchResult>;
pub(super) type BatchTrace = Arc<Mutex<Vec<Vec<BlobId>>>>;

pub(super) struct Tap<R, F>(R, F, Option<u32>, Option<FetchMap>, Option<BatchTrace>);
impl<R, F> Tap<R, F> {
    pub(super) fn new(remote: R, observe: F) -> Self {
        Self(remote, observe, None, None, None)
    }
    #[allow(dead_code)] // shared by unit and integration fixtures
    pub(super) fn map_fetch(mut self, map: FetchMap) -> Self {
        self.3 = Some(map);
        self
    }
    #[allow(dead_code)]
    pub(super) fn trace(&mut self, trace: BatchTrace) {
        self.4 = Some(trace);
    }
    #[allow(dead_code)]
    pub(super) fn cap_pages(mut self, limit: u32) -> Self {
        self.2 = Some(limit);
        self
    }
}
impl<R: Remote, F: Fn(CallKind) + Send + Sync> Remote for Tap<R, F> {
    fn stats(&self) -> RemoteResult<ServerStats> {
        let result = self.0.stats();
        (self.1)(CallKind::Stats);
        result
    }
    fn get_blob(&self, id: &BlobId) -> RemoteResult<Vec<u8>> {
        let result = self.0.get_blob(id);
        (self.1)(CallKind::GetBlob);
        result
    }
    fn put_blob(&self, id: &BlobId, b: &[u8]) -> RemoteResult<PutOutcome> {
        let result = self.0.put_blob(id, b);
        (self.1)(CallKind::PutBlob);
        result
    }
    fn fetch_blobs_batch(&self, ids: &[BlobId]) -> RemoteResult<ssync_net::BatchFetchResult> {
        if let Some(trace) = &self.4 {
            trace.lock().unwrap().push(ids.to_vec());
        }
        let result = self.0.fetch_blobs_batch(ids);
        (self.1)(CallKind::BatchFetch);
        if let Some(map) = self.3 {
            map(result)
        } else {
            result
        }
    }
    fn put_blobs_batch(&self, blobs: &[(BlobId, &[u8])]) -> RemoteResult<BatchPutResult> {
        let result = self.0.put_blobs_batch(blobs);
        (self.1)(CallKind::BatchPut);
        result
    }
    fn has_blob(&self, id: &BlobId) -> RemoteResult<bool> {
        let result = self.0.has_blob(id);
        (self.1)(CallKind::HasBlob);
        result
    }
    fn missing_blobs(&self, ids: &[BlobId]) -> RemoteResult<Vec<BlobId>> {
        let result = self.0.missing_blobs(ids);
        (self.1)(CallKind::MissingBlobs);
        result
    }
    fn get_vault(&self) -> RemoteResult<Option<VaultHeader>> {
        let result = self.0.get_vault();
        (self.1)(CallKind::GetVault);
        result
    }
    fn create_vault(&self, b: &[u8]) -> RemoteResult<()> {
        self.0.create_vault(b)
    }
    fn replace_vault(&self, b: &[u8], tag: &str) -> RemoteResult<()> {
        self.0.replace_vault(b, tag)
    }
    fn append_log(&self, id: &RecordId, b: &[u8], head: Option<u64>) -> RemoteResult<u64> {
        self.0.append_log(id, b, head)
    }
    fn read_log(&self, after: u64, limit: u32, max: u64) -> RemoteResult<LogPage> {
        let result = self
            .0
            .read_log(after, self.2.map_or(limit, |cap| limit.min(cap)), max);
        (self.1)(CallKind::ReadLog);
        result
    }
    fn log_head(&self) -> RemoteResult<u64> {
        self.0.log_head()
    }
    fn wait_log(&self, after: u64, timeout: u32) -> RemoteResult<u64> {
        let result = self.0.wait_log(after, timeout);
        (self.1)(CallKind::WaitLog);
        result
    }
}

type Event = (CallKind, mpsc::Sender<()>);
type Armed = (Vec<CallKind>, mpsc::Sender<Event>);
#[derive(Clone, Default)]
pub(super) struct Gate(Arc<Mutex<Option<Armed>>>);
impl Gate {
    pub fn arm(&self, kinds: &[CallKind]) -> mpsc::Receiver<Event> {
        let (tx, rx) = mpsc::channel();
        *self.0.lock().unwrap() = Some((kinds.to_vec(), tx));
        rx
    }
    pub fn disarm(&self) {
        self.0.lock().unwrap().take();
    }
    pub fn remote<R: Remote>(&self, remote: R) -> impl Remote + use<R> {
        self.remote_with_batch_trace(remote, Default::default())
    }
    pub fn remote_with_batch_trace<R: Remote>(
        &self,
        remote: R,
        trace: Option<BatchTrace>,
    ) -> impl Remote + use<R> {
        let gate = self.clone();
        let mut tap = Tap::new(remote, move |kind| {
            let tx = gate
                .0
                .lock()
                .unwrap()
                .as_ref()
                .filter(|(k, _)| k.contains(&kind))
                .map(|(_, tx)| tx.clone());
            if let Some(tx) = tx {
                let (go, rx) = mpsc::channel();
                tx.send((kind, go)).unwrap();
                rx.recv().unwrap();
            }
        });
        tap.4 = trace;
        tap
    }
}
