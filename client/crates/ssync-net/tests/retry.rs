use ssync_net::*;
use std::time::{Duration, Instant};

#[test]
fn retries_only_network_and_honors_bound() {
    let m = MemoryRemote::new();
    let r = RetryRemote::with_policy(m.clone(), 2, Duration::ZERO, Duration::ZERO);
    for e in [
        RemoteError::Unauthorized,
        RemoteError::NotFound,
        RemoteError::BadRequest("x".into()),
        RemoteError::PreconditionFailed,
        RemoteError::RecordIdConflict,
        RemoteError::HeadMismatch { head: 42 },
        RemoteError::HashMismatch,
        RemoteError::TooLarge,
        RemoteError::InsufficientStorage,
        RemoteError::Protocol("x".into()),
    ] {
        m.fail_after(0, 3, e.clone());
        let start = m.call_count(CallKind::LogHead);
        assert_eq!(r.log_head(), Err(e));
        assert_eq!(m.call_count(CallKind::LogHead), start + 1);
    }
    let e = RemoteError::Network("injected".into());
    m.fail_after(0, 3, e.clone());
    let start = m.call_count(CallKind::LogHead);
    assert_eq!(r.log_head(), Err(e));
    assert_eq!(m.call_count(CallKind::LogHead), start + 3);
}

#[test]
fn conditional_writes_do_not_retry_an_arbitrary_remote() {
    let m = MemoryRemote::new();
    let r = RetryRemote::new(m.clone());
    let err = RemoteError::Network("application-specific reason".into());
    m.fail_after(0, 1, err.clone());
    assert_eq!(r.create_vault(b"first"), Err(err.clone()));
    assert_eq!(m.call_count(CallKind::CreateVault), 1);
    m.create_vault(b"old").unwrap();
    m.fail_after(0, 1, err.clone());
    assert_eq!(
        r.replace_vault(b"new", &blake3::hash(b"old").to_hex()),
        Err(err)
    );
    assert_eq!(m.call_count(CallKind::ReplaceVault), 1);
}

#[test]
fn recovers_from_transient_failures() {
    let m = MemoryRemote::new();
    m.create_vault(b"h").unwrap();
    let r = RetryRemote::with_policy(
        m.clone(),
        3,
        Duration::from_millis(2),
        Duration::from_millis(3),
    );
    m.fail_after(0, 3, RemoteError::Network("injected".into()));
    let t = Instant::now();
    assert_eq!(r.append_log(&[42; 16], b"x", Some(0)), Ok(1));
    assert!(t.elapsed() >= Duration::from_millis(8));
    assert_eq!(m.call_count(CallKind::AppendLog), 4);
    assert_eq!(m.log_head(), Ok(1));
}

fn limited(code: &str, secs: Option<Duration>) -> RemoteError {
    RemoteError::RateLimited {
        code: code.into(),
        retry_after: secs,
    }
}

fn policy(attempts: u32, max_wait: Duration, budget: Duration) -> RateLimitRetry {
    RateLimitRetry {
        attempts,
        max_wait,
        budget,
    }
}

#[test]
fn rate_refusal_is_returned_unchanged_without_opt_in() {
    let m = MemoryRemote::new();
    let r = RetryRemote::with_policy(m.clone(), 3, Duration::ZERO, Duration::ZERO);
    let e = limited("rate_limited", Some(Duration::ZERO));
    m.fail_after(0, 1, e.clone());
    assert_eq!(r.log_head(), Err(e));
    assert_eq!(m.call_count(CallKind::LogHead), 1);
}

#[test]
fn safe_reads_wait_out_rate_refusals_up_to_the_attempt_ceiling() {
    let m = MemoryRemote::new();
    let r = RetryRemote::with_policy(m.clone(), 0, Duration::ZERO, Duration::ZERO)
        .with_rate_limit_retry(policy(2, Duration::ZERO, Duration::ZERO));
    let e = limited("rate_limited", Some(Duration::ZERO));
    m.fail_after(0, 2, e.clone());
    assert_eq!(r.log_head(), Ok(0));
    assert_eq!(m.call_count(CallKind::LogHead), 3);
    m.fail_after(0, 3, e.clone());
    assert_eq!(r.log_head(), Err(e.clone()));
    assert_eq!(m.call_count(CallKind::LogHead), 6);
    let reads: [(CallKind, &dyn Fn() -> bool); 8] = [
        (CallKind::Stats, &|| r.stats().is_ok()),
        (CallKind::Health, &|| r.health().is_ok()),
        (CallKind::GetVault, &|| r.get_vault().is_ok()),
        (CallKind::HasBlob, &|| r.has_blob(&[1; 32]).is_ok()),
        (CallKind::MissingBlobs, &|| {
            r.missing_blobs(&[[1; 32]]).is_ok()
        }),
        (CallKind::ReadLog, &|| r.read_log(0, 1, 1 << 20).is_ok()),
        (CallKind::WaitLog, &|| r.wait_log(0, 0).is_ok()),
        (CallKind::BatchFetch, &|| {
            r.fetch_blobs_batch(&[[1; 32]]).is_ok()
        }),
    ];
    for (kind, call) in reads {
        let before = m.call_count(kind);
        m.fail_after(0, 1, e.clone());
        call();
        assert_eq!(m.call_count(kind) - before, 2, "{kind:?}");
    }
}

#[test]
fn rate_retry_stops_at_the_single_wait_and_total_budget_bounds() {
    let m = MemoryRemote::new();
    // One declared delay above max_wait: returned at once, no wait, no resend.
    let r = RetryRemote::with_policy(m.clone(), 0, Duration::ZERO, Duration::ZERO)
        .with_rate_limit_retry(policy(10, Duration::from_secs(2), Duration::from_secs(60)));
    let long = limited("rate_limited", Some(Duration::from_secs(3600)));
    m.fail_after(0, 1, long.clone());
    let t = Instant::now();
    assert_eq!(r.log_head(), Err(long));
    assert!(t.elapsed() < Duration::from_secs(1));
    assert_eq!(m.call_count(CallKind::LogHead), 1);

    // Summed declared delays: 2 x 4ms fit a 10ms budget; the third does not.
    let r = RetryRemote::with_policy(m.clone(), 0, Duration::ZERO, Duration::ZERO)
        .with_rate_limit_retry(policy(
            10,
            Duration::from_millis(4),
            Duration::from_millis(10),
        ));
    let short = limited("rate_limited", Some(Duration::from_millis(4)));
    m.fail_after(0, 5, short.clone());
    let t = Instant::now();
    assert_eq!(r.log_head(), Err(short));
    assert!(t.elapsed() >= Duration::from_millis(8));
    assert_eq!(m.call_count(CallKind::LogHead), 4);
}

#[test]
fn only_typed_rate_limited_with_a_delay_is_resent() {
    let m = MemoryRemote::new();
    let r = RetryRemote::with_policy(m.clone(), 3, Duration::ZERO, Duration::ZERO)
        .with_rate_limit_retry(policy(5, Duration::from_secs(5), Duration::from_secs(5)));
    for e in [
        limited("rate_limited", None),
        limited("upload_busy", Some(Duration::ZERO)),
        RemoteError::RequestTimeout,
    ] {
        let before = m.call_count(CallKind::LogHead);
        m.fail_after(0, 1, e.clone());
        assert_eq!(r.log_head(), Err(e));
        assert_eq!(m.call_count(CallKind::LogHead) - before, 1);
    }
}

#[test]
fn writes_are_never_resent_on_rate_refusal() {
    let m = MemoryRemote::new();
    m.create_vault(b"old").unwrap();
    let r = RetryRemote::with_policy(m.clone(), 3, Duration::ZERO, Duration::ZERO)
        .with_rate_limit_retry(policy(5, Duration::from_secs(5), Duration::from_secs(5)));
    let blob = *blake3::hash(b"b").as_bytes();
    let etag = blake3::hash(b"old").to_hex();
    for code in ["rate_limited", "upload_busy"] {
        let e = limited(code, Some(Duration::ZERO));
        let writes: [(CallKind, &dyn Fn() -> RemoteResult<()>); 5] = [
            (CallKind::PutBlob, &|| r.put_blob(&blob, b"b").map(drop)),
            (CallKind::BatchPut, &|| {
                r.put_blobs_batch(&[(blob, b"b")]).map(drop)
            }),
            (CallKind::AppendLog, &|| {
                r.append_log(&[7; 16], b"r", None).map(drop)
            }),
            (CallKind::CreateVault, &|| r.create_vault(b"new")),
            (CallKind::ReplaceVault, &|| r.replace_vault(b"new", &etag)),
        ];
        for (kind, call) in writes {
            let before = m.call_count(kind);
            m.fail_after(0, 1, e.clone());
            assert_eq!(call(), Err(e.clone()), "{kind:?}");
            assert_eq!(m.call_count(kind) - before, 1, "{kind:?} {code}");
        }
    }
    assert_eq!(m.log_head(), Ok(0));
    assert_eq!(m.has_blob(&blob), Ok(false));
    assert_eq!(m.get_vault().unwrap().unwrap().bytes, b"old");
}

#[test]
fn interrupt_ends_rate_and_network_waits_without_resending() {
    use std::sync::Arc;
    let m = MemoryRemote::new();
    let stop = Arc::new(TransportInterrupt::new());
    let r = RetryRemote::with_policy(
        m.clone(),
        3,
        Duration::from_secs(3600),
        Duration::from_secs(3600),
    )
    .with_rate_limit_retry(policy(
        3,
        Duration::from_secs(3600),
        Duration::from_secs(3600),
    ))
    .with_interrupt(stop.clone());
    let rate = limited("rate_limited", Some(Duration::from_secs(3600)));
    let net = RemoteError::Network("injected".into());
    std::thread::scope(|s| {
        for (e, kind) in [
            (rate.clone(), CallKind::LogHead),
            (net.clone(), CallKind::PutBlob),
        ] {
            let fresh = Arc::new(TransportInterrupt::new());
            let r = r.clone().with_interrupt(fresh.clone());
            m.fail_after(0, 1, e.clone());
            let before = m.call_count(kind);
            let t = Instant::now();
            let waiter = s.spawn(move || match kind {
                CallKind::LogHead => r.log_head().map(drop),
                _ => r.put_blob(blake3::hash(b"x").as_bytes(), b"x").map(drop),
            });
            fresh.interrupt();
            assert_eq!(waiter.join().unwrap(), Err(e));
            assert!(t.elapsed() < Duration::from_secs(60));
            assert_eq!(m.call_count(kind) - before, 1, "{kind:?}");
        }
    });
    // Already interrupted: the first attempt runs, its refusal is returned at once.
    stop.interrupt();
    m.fail_after(0, 1, rate.clone());
    assert_eq!(r.log_head(), Err(rate));
    assert_eq!(m.call_count(CallKind::LogHead), 2);
}

mod disposable {
    use super::*;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    /// Bounded offline fake: a private pool is a `MemoryRemote` handle that
    /// refuses once its own interrupt fires, like the HTTP pool.
    #[derive(Clone)]
    struct Fake {
        shared: MemoryRemote,
        built: Arc<AtomicUsize>,
        stops: Arc<Mutex<Vec<Arc<TransportInterrupt>>>>,
        stoppable: bool,
    }
    struct Private(Fake, Arc<TransportInterrupt>);
    impl Private {
        fn gate(&self) -> RemoteResult<()> {
            if self.1.is_interrupted() {
                return Err(RemoteError::Network("transport retired".into()));
            }
            Ok(())
        }
    }
    impl Remote for Fake {
        fn disposable(&self, stop: Arc<TransportInterrupt>) -> Option<Arc<dyn Remote>> {
            if !self.stoppable {
                return None;
            }
            self.built.fetch_add(1, Ordering::SeqCst);
            self.stops.lock().unwrap().push(stop.clone());
            Some(Arc::new(Private(self.clone(), stop)))
        }
        fn stats(&self) -> RemoteResult<ServerStats> {
            self.shared.stats()
        }
        fn put_blob(&self, id: &BlobId, b: &[u8]) -> RemoteResult<PutOutcome> {
            self.shared.put_blob(id, b)
        }
        fn get_blob(&self, id: &BlobId) -> RemoteResult<Vec<u8>> {
            self.shared.get_blob(id)
        }
        fn has_blob(&self, id: &BlobId) -> RemoteResult<bool> {
            self.shared.has_blob(id)
        }
        fn missing_blobs(&self, ids: &[BlobId]) -> RemoteResult<Vec<BlobId>> {
            self.shared.missing_blobs(ids)
        }
        fn get_vault(&self) -> RemoteResult<Option<VaultHeader>> {
            self.shared.get_vault()
        }
        fn create_vault(&self, b: &[u8]) -> RemoteResult<()> {
            self.shared.create_vault(b)
        }
        fn replace_vault(&self, b: &[u8], e: &str) -> RemoteResult<()> {
            self.shared.replace_vault(b, e)
        }
        fn append_log(&self, id: &RecordId, b: &[u8], x: Option<u64>) -> RemoteResult<u64> {
            self.shared.append_log(id, b, x)
        }
        fn read_log(&self, a: u64, l: u32, m: u64) -> RemoteResult<LogPage> {
            self.shared.read_log(a, l, m)
        }
        fn log_head(&self) -> RemoteResult<u64> {
            self.shared.log_head()
        }
        fn wait_log(&self, a: u64, t: u32) -> RemoteResult<u64> {
            self.shared.wait_log(a, t)
        }
    }
    impl Remote for Private {
        fn disposable(&self, stop: Arc<TransportInterrupt>) -> Option<Arc<dyn Remote>> {
            self.0.disposable(stop)
        }
        fn stats(&self) -> RemoteResult<ServerStats> {
            self.gate()?;
            self.0.stats()
        }
        fn put_blob(&self, id: &BlobId, b: &[u8]) -> RemoteResult<PutOutcome> {
            self.gate()?;
            self.0.put_blob(id, b)
        }
        fn get_blob(&self, id: &BlobId) -> RemoteResult<Vec<u8>> {
            self.gate()?;
            self.0.get_blob(id)
        }
        fn has_blob(&self, id: &BlobId) -> RemoteResult<bool> {
            self.gate()?;
            self.0.has_blob(id)
        }
        fn missing_blobs(&self, ids: &[BlobId]) -> RemoteResult<Vec<BlobId>> {
            self.gate()?;
            self.0.missing_blobs(ids)
        }
        fn get_vault(&self) -> RemoteResult<Option<VaultHeader>> {
            self.gate()?;
            self.0.get_vault()
        }
        fn create_vault(&self, b: &[u8]) -> RemoteResult<()> {
            self.gate()?;
            self.0.create_vault(b)
        }
        fn replace_vault(&self, b: &[u8], e: &str) -> RemoteResult<()> {
            self.gate()?;
            self.0.replace_vault(b, e)
        }
        fn append_log(&self, id: &RecordId, b: &[u8], x: Option<u64>) -> RemoteResult<u64> {
            self.gate()?;
            self.0.append_log(id, b, x)
        }
        fn read_log(&self, a: u64, l: u32, m: u64) -> RemoteResult<LogPage> {
            self.gate()?;
            self.0.read_log(a, l, m)
        }
        fn log_head(&self) -> RemoteResult<u64> {
            self.gate()?;
            self.0.log_head()
        }
        fn wait_log(&self, a: u64, t: u32) -> RemoteResult<u64> {
            self.gate()?;
            self.0.wait_log(a, t)
        }
    }

    fn fake(stoppable: bool) -> Fake {
        Fake {
            shared: MemoryRemote::new(),
            built: Default::default(),
            stops: Default::default(),
            stoppable,
        }
    }

    #[test]
    fn retry_remote_keeps_the_inner_private_stoppable_pool() {
        let f = fake(true);
        let r = RetryRemote::with_policy(f.clone(), 2, Duration::ZERO, Duration::ZERO);
        let stop = Arc::new(TransportInterrupt::new());
        let private = r
            .disposable(stop.clone())
            .expect("a retrying handle over a stoppable transport stays stoppable");
        assert_eq!(f.built.load(Ordering::SeqCst), 1);
        assert!(Arc::ptr_eq(&f.stops.lock().unwrap()[0], &stop));
        assert_eq!(private.log_head(), Ok(0));

        // Retry semantics carry over: reads retry within the bound...
        let e = RemoteError::Network("injected".into());
        f.shared.fail_after(0, 2, e.clone());
        let before = f.shared.call_count(CallKind::LogHead);
        assert_eq!(private.log_head(), Ok(0));
        assert_eq!(f.shared.call_count(CallKind::LogHead) - before, 3);
        // ...and conditional writes are still never replayed.
        f.shared.fail_after(0, 1, e.clone());
        assert_eq!(private.create_vault(b"h"), Err(e));
        assert_eq!(f.shared.call_count(CallKind::CreateVault), 1);

        // After the run's interrupt fires no further exchange is attempted.
        stop.interrupt();
        let before = f.shared.call_count(CallKind::LogHead);
        assert!(private.log_head().is_err());
        assert_eq!(f.shared.call_count(CallKind::LogHead), before);
    }

    #[test]
    fn nested_retry_private_pool_can_be_disposed_again_with_an_independent_stop() {
        let leaf = fake(true);
        let wrapper = RetryRemote::new(RetryRemote::new(leaf.clone()));
        let first_stop = Arc::new(TransportInterrupt::new());
        let first = wrapper.disposable(first_stop.clone()).unwrap();
        assert_eq!(first.log_head(), Ok(0));

        let second_stop = Arc::new(TransportInterrupt::new());
        let second = first.disposable(second_stop.clone()).unwrap();
        assert_eq!(leaf.built.load(Ordering::SeqCst), 2);
        assert!(Arc::ptr_eq(&leaf.stops.lock().unwrap()[1], &second_stop));
        first_stop.interrupt();
        let before = leaf.shared.call_count(CallKind::LogHead);
        assert!(matches!(first.log_head(), Err(RemoteError::Network(_))));
        assert_eq!(leaf.shared.call_count(CallKind::LogHead), before);
        assert_eq!(second.log_head(), Ok(0));
        second_stop.interrupt();
        assert!(matches!(second.log_head(), Err(RemoteError::Network(_))));
        assert_eq!(leaf.shared.call_count(CallKind::LogHead), before + 1);
        assert_eq!(wrapper.log_head(), Ok(0));
    }

    #[test]
    fn retry_remote_offers_no_private_pool_the_inner_lacks() {
        let r = RetryRemote::new(fake(false));
        assert!(r.disposable(Arc::new(TransportInterrupt::new())).is_none());
    }

    #[test]
    fn private_backoff_wakes_on_the_run_interrupt_without_replay() {
        let f = fake(true);
        let r = RetryRemote::with_policy(
            f.clone(),
            5,
            Duration::from_secs(30),
            Duration::from_secs(30),
        );
        let stop = Arc::new(TransportInterrupt::new());
        let private = r.disposable(stop.clone()).unwrap();
        let e = RemoteError::Network("first attempt outcome unknown".into());
        f.shared.fail_after(0, 1, e.clone());
        let fire = stop.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            fire.interrupt();
        });
        let start = Instant::now();
        assert_eq!(private.append_log(&[7; 16], b"x", Some(0)), Err(e));
        assert!(start.elapsed() < Duration::from_secs(5));
        t.join().unwrap();
        assert_eq!(f.shared.call_count(CallKind::AppendLog), 1);
        assert_eq!(f.shared.log_head(), Ok(0));
    }

    #[test]
    fn nested_private_rate_backoff_preserves_refusal_on_retirement() {
        let f = fake(true);
        let wait = Duration::from_secs(2);
        let r = RetryRemote::new(
            RetryRemote::new(f.clone()).with_rate_limit_retry(policy(1, wait, wait)),
        );
        let stop = Arc::new(TransportInterrupt::new());
        let private = r.disposable(stop.clone()).unwrap();
        let refusal = limited("rate_limited", Some(wait));
        f.shared.fail_after(0, 1, refusal.clone());
        std::thread::scope(|scope| {
            let call = scope.spawn(|| private.log_head());
            let start = Instant::now();
            while f.shared.call_count(CallKind::LogHead) == 0 {
                assert!(start.elapsed() < wait / 2);
                std::thread::sleep(Duration::from_millis(1));
            }
            stop.interrupt();
            assert_eq!(call.join().unwrap(), Err(refusal));
            assert!(start.elapsed() < wait / 2);
        });
        assert_eq!(f.shared.call_count(CallKind::LogHead), 1);
    }

    #[test]
    fn private_backoff_still_wakes_on_the_handle_interrupt() {
        let f = fake(true);
        let handle = Arc::new(TransportInterrupt::new());
        let r = RetryRemote::with_policy(
            f.clone(),
            5,
            Duration::from_secs(30),
            Duration::from_secs(30),
        )
        .with_interrupt(handle.clone());
        let private = r.disposable(Arc::new(TransportInterrupt::new())).unwrap();
        let e = RemoteError::Network("injected".into());
        f.shared.fail_after(0, 1, e.clone());
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            handle.interrupt();
        });
        let start = Instant::now();
        assert_eq!(private.log_head(), Err(e));
        assert!(start.elapsed() < Duration::from_secs(5));
        t.join().unwrap();
        assert_eq!(f.shared.call_count(CallKind::LogHead), 1);
    }
}
