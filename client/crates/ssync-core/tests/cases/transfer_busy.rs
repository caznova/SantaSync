//! Per-invocation first-busy policy: both entry points, capability fallback,
//! unchanged other errors/default budget, and partially acknowledged windows.
use super::*;
use ssync_core::{TransferRunOptions, UploadBusyPolicy, WriterOptions};
use ssync_net::RemoteError;
use std::collections::VecDeque;

const DEFER: TransferRunOptions = TransferRunOptions {
    upload_busy: UploadBusyPolicy::Defer,
};

#[derive(Clone)]
struct Probe {
    inner: MemoryRemote,
    batch: bool,
    state: Arc<Mutex<ProbeState>>,
}
#[derive(Default)]
struct ProbeState {
    replies: VecDeque<Option<RemoteError>>,
    calls: Vec<(BlobId, blake3::Hash)>,
    acked: Vec<BlobId>,
    batches: usize,
}
impl Probe {
    fn new(inner: MemoryRemote, batch: bool) -> Self {
        Self {
            inner,
            batch,
            state: Default::default(),
        }
    }
    fn reply(&self) -> RemoteResult<()> {
        match self.state.lock().unwrap().replies.pop_front().flatten() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}
impl Remote for Probe {
    fn stats(&self) -> RemoteResult<ServerStats> {
        let mut s = self.inner.stats()?;
        if !self.batch {
            s.capabilities.retain(|c| c != "batch_blobs");
        }
        Ok(s)
    }
    fn put_blob(&self, id: &BlobId, b: &[u8]) -> RemoteResult<PutOutcome> {
        self.state
            .lock()
            .unwrap()
            .calls
            .push((*id, blake3::hash(b)));
        self.reply()?;
        let result = self.inner.put_blob(id, b)?;
        self.state.lock().unwrap().acked.push(*id);
        Ok(result)
    }
    fn put_blobs_batch(&self, blobs: &[(BlobId, &[u8])]) -> RemoteResult<BatchPutResult> {
        self.state.lock().unwrap().batches += 1;
        self.reply()?;
        self.inner.put_blobs_batch(blobs)
    }
    fn get_vault(&self) -> RemoteResult<Option<VaultHeader>> {
        self.inner.get_vault()
    }
    fn create_vault(&self, b: &[u8]) -> RemoteResult<()> {
        self.inner.create_vault(b)
    }
    fn replace_vault(&self, b: &[u8], tag: &str) -> RemoteResult<()> {
        self.inner.replace_vault(b, tag)
    }
    fn append_log(&self, id: &RecordId, b: &[u8], head: Option<u64>) -> RemoteResult<u64> {
        self.inner.append_log(id, b, head)
    }
    fn read_log(&self, after: u64, limit: u32, max: u64) -> RemoteResult<LogPage> {
        self.inner.read_log(after, limit, max)
    }
    fn log_head(&self) -> RemoteResult<u64> {
        self.inner.log_head()
    }
    fn wait_log(&self, after: u64, timeout: u32) -> RemoteResult<u64> {
        self.inner.wait_log(after, timeout)
    }
    fn get_blob(&self, id: &BlobId) -> RemoteResult<Vec<u8>> {
        self.inner.get_blob(id)
    }
    fn has_blob(&self, id: &BlobId) -> RemoteResult<bool> {
        self.inner.has_blob(id)
    }
    fn missing_blobs(&self, ids: &[BlobId]) -> RemoteResult<Vec<BlobId>> {
        self.inner.missing_blobs(ids)
    }
}
fn busy(hint: Option<Duration>) -> RemoteError {
    RemoteError::RateLimited {
        code: "upload_busy".into(),
        retry_after: hint,
    }
}

#[test]
fn per_call_policy_preserves_default_budget_other_errors_and_ciphertext() {
    // Plain-server fallback, non-small single PUT, and batch. Test both public
    // entry points; no mutation of a Vault-wide/global retry setting.
    for (batch, size) in [(false, 5), (true, 256 * 1024), (true, 5)] {
        for queue in [false, true] {
            let f = Fixture::new();
            let probe = Probe::new(f.remote.clone(), batch);
            let v = configured(&f, probe.clone());
            v.set_writer_options(WriterOptions {
                compression: false,
                delta: false,
            })
            .unwrap();
            let bytes = Fixed(vec![42; size]);
            let id = v.transfer_enqueue(skip(0, "policy.bin", &bytes.0)).unwrap();
            let invoke = |options| {
                if queue {
                    v.transfer_run_queue_with_options(
                        1,
                        &bytes,
                        &Log::default(),
                        &CancelToken::new(),
                        options,
                    )
                    .map(|_| ())
                } else {
                    v.transfer_run_with_options(
                        id,
                        &bytes,
                        &Log::default(),
                        &CancelToken::new(),
                        options,
                    )
                    .map(|_| ())
                }
            };
            let attempts = || {
                let s = probe.state.lock().unwrap();
                s.calls.len() + s.batches
            };
            for hint in [
                None,
                Some(Duration::ZERO),
                Some(Duration::from_secs(1)),
                Some(Duration::from_secs(6)),
            ] {
                probe.state.lock().unwrap().replies = [Some(busy(hint))].into();
                let before = attempts();
                let start = Instant::now();
                let err = invoke(DEFER).unwrap_err();
                assert_eq!(err, SsyncError::UploadBusy { retry_after: hint });
                assert_eq!(err.to_string(), "upload_busy");
                assert!(start.elapsed() < Duration::from_secs(1));
                assert_eq!(attempts() - before, 1);
                assert_eq!(job(&v, id).state, TransferState::Queued);
            }
            for error in [
                RemoteError::RateLimited {
                    code: "rate_limited".into(),
                    retry_after: Some(Duration::from_secs(1)),
                },
                RemoteError::Protocol("bad reply".into()),
                RemoteError::NotFound,
            ] {
                probe.state.lock().unwrap().replies = [Some(error.clone())].into();
                let before = attempts();
                assert_eq!(invoke(DEFER), Err(SsyncError::from(error)));
                assert_eq!(attempts() - before, 1);
            }
            assert_eq!(
                SsyncError::from(RemoteError::RateLimited {
                    code: "rate_limited".into(),
                    retry_after: Some(Duration::from_secs(7)),
                }),
                SsyncError::RateLimited {
                    retry_after: Some(Duration::from_secs(7)),
                }
            );
            // The old method still makes three total individual busy attempts;
            // the batch default still makes only one.
            probe.state.lock().unwrap().replies = vec![Some(busy(Some(Duration::ZERO))); 3].into();
            let before = attempts();
            let result = if queue {
                v.transfer_run_queue(1, &bytes, &Log::default(), &CancelToken::new())
                    .map(|_| ())
            } else {
                v.transfer_run(id, &bytes, &Log::default(), &CancelToken::new())
                    .map(|_| ())
            };
            assert_eq!(
                result,
                Err(SsyncError::UploadBusy {
                    retry_after: Some(Duration::ZERO)
                })
            );
            assert_eq!(attempts() - before, if batch && size == 5 { 1 } else { 3 });
            // Network errors still use the complete three-attempt budget even
            // under Defer, preserving exact ciphertext on each PUT.
            let network = RemoteError::Network("transient reset".into());
            probe.state.lock().unwrap().replies = vec![Some(network.clone()); 3].into();
            let before = attempts();
            assert_eq!(invoke(DEFER), Err(SsyncError::from(network.clone())));
            assert_eq!(attempts() - before, 3);
            probe.state.lock().unwrap().replies =
                [Some(network.clone()), Some(network), None].into();
            let before = attempts();
            assert_eq!(invoke(DEFER), Ok(()));
            assert_eq!(attempts() - before, 3);
            assert_eq!(job(&v, id).state, TransferState::Done);
            let s = probe.state.lock().unwrap();
            if !(batch && size == 5) {
                let last_attempts = &s.calls[s.calls.len() - 3..];
                assert!(last_attempts.windows(2).all(|pair| pair[0] == pair[1]));
            }
        }
    }
}

#[test]
fn first_busy_journals_parallel_acknowledgements_and_reopen_never_resends_them() {
    let f = Fixture::new();
    let probe = Probe::new(f.remote.clone(), true);
    let v = configured(&f, probe.clone());
    v.set_writer_options(WriterOptions {
        compression: false,
        delta: false,
    })
    .unwrap();
    let bytes = Fixed(large(3, 19)); // one window, four PUTs
    let id = v
        .transfer_enqueue(skip(0, "journal.bin", &bytes.0))
        .unwrap();
    probe.state.lock().unwrap().replies = [None, Some(busy(Some(Duration::from_secs(1))))].into();
    assert_eq!(
        v.transfer_run_queue_with_options(1, &bytes, &Log::default(), &CancelToken::new(), DEFER),
        Err(SsyncError::UploadBusy {
            retry_after: Some(Duration::from_secs(1))
        })
    );
    let acked = probe.state.lock().unwrap().acked.clone();
    assert_eq!(acked.len(), 3);
    assert_eq!(probe.state.lock().unwrap().calls.len(), 4);
    let queued = job(&v, id);
    assert_eq!(queued.state, TransferState::Queued);
    assert!(queued.bytes_done > 0 && queued.bytes_done < queued.size);
    let key = v.export_session_key().unwrap();
    v.lock().unwrap();
    drop(v);
    let reopened = f.open_remote(probe.clone());
    reopened.unlock_with_session_key(key).unwrap();
    assert_eq!(job(&reopened, id), queued);
    let result = reopened
        .transfer_run_with_options(id, &bytes, &Log::default(), &CancelToken::new(), DEFER)
        .unwrap();
    assert_eq!(
        (result.id, result.state, result.bytes_done),
        (id, TransferState::Done, queued.size)
    );
    let s = probe.state.lock().unwrap();
    assert_eq!(s.calls.len(), 5);
    for id in acked {
        assert_eq!(s.calls.iter().filter(|(blob, _)| *blob == id).count(), 1);
    }
    drop(s);
    assert_eq!(
        reopened.read_file(result.node_id, 0, 100).unwrap(),
        bytes.0[..100]
    );
}

#[test]
fn scoped_default_retry_inline_busy_exhaustion_keeps_eligible_rows_queued_and_excluded_untouched() {
    struct Opens(Map, Mutex<Vec<u64>>);
    impl TransferSources for Opens {
        fn open<'s>(&'s self, job: u64) -> ssync_core::Result<Box<dyn ByteSource + 's>> {
            self.1.lock().unwrap().push(job);
            self.0.open(job)
        }
    }
    let f = Fixture::new();
    let probe = Probe::new(f.remote.clone(), false); // plain v1: individual PUTs
    let v = configured(&f, probe.clone());
    let sources = Opens(Map::default(), Mutex::new(Vec::new()));
    let x = v.transfer_enqueue(skip(0, "x.txt", b"excluded")).unwrap();
    let a = v.transfer_enqueue(skip(0, "a.txt", b"alpha")).unwrap();
    let b = v.transfer_enqueue(skip(0, "b.txt", b"bravo")).unwrap();
    for (id, bytes) in [(x, &b"excluded"[..]), (a, b"alpha"), (b, b"bravo")] {
        sources.0.insert(id, bytes.to_vec());
    }
    let x_before = job(&v, x);
    let opts = TransferRunOptions::default();
    assert_eq!(opts.upload_busy, UploadBusyPolicy::RetryInline);
    let cancel = CancelToken::new();
    let hint = Some(Duration::ZERO);
    probe.state.lock().unwrap().replies = vec![Some(busy(hint)); 3].into();
    let err = v
        .transfer_run_queue_eligible(&[a, b], 2, &sources, &Log::default(), &cancel, opts)
        .unwrap_err();
    let (calls, acked) = {
        let s = probe.state.lock().unwrap();
        (s.calls.clone(), s.acked.clone())
    };
    let (ja, jb) = (job(&v, a), job(&v, b));
    assert_eq!(err, SsyncError::UploadBusy { retry_after: hint });
    assert_eq!(
        calls.len(),
        3,
        "default RetryInline: three total busy attempts"
    );
    assert!(calls.windows(2).all(|p| p[0] == p[1]), "same ciphertext");
    assert!(acked.is_empty());
    assert_eq!([ja.state, jb.state], [TransferState::Queued; 2]);
    assert_eq!([ja.bytes_done, jb.bytes_done], [0, 0]);
    assert_eq!([&ja.error, &jb.error], [&None, &None]);
    assert_eq!(job(&v, x), x_before, "excluded row never mutated");
    assert_eq!(
        *sources.1.lock().unwrap(),
        [a],
        "only first eligible job opened"
    );
    // Retained queued state drains on the next scoped call, still excluding x.
    assert_eq!(
        v.transfer_run_queue_eligible(&[a, b], 2, &sources, &Log::default(), &cancel, opts),
        Ok(2)
    );
    let (ja, jb) = (job(&v, a), job(&v, b));
    assert_eq!(probe.state.lock().unwrap().calls.len(), 5);
    assert_eq!([ja.state, jb.state], [TransferState::Done; 2]);
    assert_eq!(v.read_file(ja.node_id, 0, 99).unwrap(), b"alpha");
    assert_eq!(v.read_file(jb.node_id, 0, 99).unwrap(), b"bravo");
    assert_eq!(job(&v, x), x_before);
    assert_eq!(*sources.1.lock().unwrap(), [a, a, b]);
}
