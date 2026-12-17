use super::*;
use ssync_net::{LogPage, PutOutcome, RemoteResult, ServerStats, VaultHeader};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

const MS: Duration = Duration::from_millis(1);
const X: Hash = [1; 32];
const B: Hash = [2; 32];
const C: Hash = [3; 32];

enum Step {
    Accept,
    Refuse(RemoteError),
    /// Keep the request in flight, and so its permit active, until `Peer::release`.
    Hold,
}

fn refusal(code: &str, delay: Duration) -> RemoteError {
    RemoteError::RateLimited {
        code: code.into(),
        retry_after: Some(delay),
    }
}

type Script = Box<dyn Fn(usize, &Hash) -> Step + Send + Sync>;

/// Publishes a refusal on the shared floor before returning it, like `HttpRemote`.
struct Peer {
    floor: Arc<UploadAdmission>,
    script: Script,
    arrivals: AtomicUsize,
    active: AtomicUsize,
    peak: AtomicUsize,
    arrived: Mutex<mpsc::Sender<Hash>>,
    released: Mutex<bool>,
    wake: Condvar,
}
impl Peer {
    fn new(script: impl Fn(usize, &Hash) -> Step + Send + Sync + 'static) -> (Self, Arrivals) {
        let (tx, rx) = mpsc::channel();
        let peer = Self {
            floor: Arc::default(),
            script: Box::new(script),
            arrivals: 0.into(),
            active: 0.into(),
            peak: 0.into(),
            arrived: Mutex::new(tx),
            released: Mutex::new(false),
            wake: Condvar::new(),
        };
        (peer, Arrivals(rx))
    }
    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.wake.notify_all();
    }
    fn uploads<'a>(&'a self, stop: Option<&'a TransportInterrupt>, limits: Limits) -> Uploads<'a> {
        Uploads {
            limits,
            ..Uploads::new(self, stop)
        }
    }
}

struct Arrivals(mpsc::Receiver<Hash>);
impl Arrivals {
    fn next(&self) -> Hash {
        self.0
            .recv_timeout(Duration::from_secs(30))
            .expect("an upload reaches the peer")
    }
}

impl Remote for Peer {
    fn upload_admission(&self) -> Option<Arc<UploadAdmission>> {
        Some(self.floor.clone())
    }
    fn put_blob(&self, id: &Hash, _: &[u8]) -> RemoteResult<PutOutcome> {
        let pos = self.arrivals.fetch_add(1, Ordering::SeqCst);
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        let step = (self.script)(pos, id);
        // Published before the arrival is announced, so nothing started after it can miss it.
        if let Step::Refuse(RemoteError::RateLimited {
            code,
            retry_after: Some(delay),
        }) = &step
        {
            self.floor.record_refusal(code, *delay);
        }
        self.arrived.lock().unwrap().send(*id).unwrap();
        let result = match step {
            Step::Accept => Ok(PutOutcome::Created),
            Step::Refuse(e) => Err(e),
            Step::Hold => {
                let mut released = self.released.lock().unwrap();
                while !*released {
                    released = self.wake.wait(released).unwrap();
                }
                Ok(PutOutcome::Created)
            }
        };
        self.active.fetch_sub(1, Ordering::SeqCst);
        result
    }
    fn stats(&self) -> RemoteResult<ServerStats> {
        unreachable!()
    }
    fn get_blob(&self, _: &Hash) -> RemoteResult<Vec<u8>> {
        unreachable!()
    }
    fn has_blob(&self, _: &Hash) -> RemoteResult<bool> {
        unreachable!()
    }
    fn missing_blobs(&self, _: &[Hash]) -> RemoteResult<Vec<Hash>> {
        unreachable!()
    }
    fn get_vault(&self) -> RemoteResult<Option<VaultHeader>> {
        unreachable!()
    }
    fn create_vault(&self, _: &[u8]) -> RemoteResult<()> {
        unreachable!()
    }
    fn replace_vault(&self, _: &[u8], _: &str) -> RemoteResult<()> {
        unreachable!()
    }
    fn append_log(&self, _: &Id, _: &[u8], _: Option<u64>) -> RemoteResult<u64> {
        unreachable!()
    }
    fn read_log(&self, _: u64, _: u32, _: u64) -> RemoteResult<LogPage> {
        unreachable!()
    }
    fn log_head(&self) -> RemoteResult<u64> {
        unreachable!()
    }
    fn wait_log(&self, _: u64, _: u32) -> RemoteResult<u64> {
        unreachable!()
    }
}

fn rate_limited(result: Result<()>) -> (String, Duration) {
    match result {
        Err(Error::Remote(RemoteError::RateLimited {
            code,
            retry_after: Some(left),
        })) => (code, left),
        other => panic!("expected a refusal with a delay, got {other:?}"),
    }
}

fn interrupted(result: &Result<()>) -> bool {
    matches!(result, Err(Error::Remote(RemoteError::BadRequest(m))) if m == "import interrupted")
}

/// X is refused once, which makes dispatch serial and publishes a floor that B and C observe.
/// The first of B and C to be dispatched is then held in flight for twice the whole budget.
/// The other was never refused and by then has no floor to wait for: it is only queued.
#[test]
fn time_queued_behind_an_active_upload_is_not_a_retry_wait() {
    let limits = Limits {
        max_wait: 300 * MS,
        budget: 1000 * MS,
    };
    let others = AtomicUsize::new(0);
    let (peer, arrivals) = Peer::new(move |pos, id| match (pos, *id == X) {
        (0, _) => Step::Refuse(refusal("upload_busy", 200 * MS)),
        (_, true) => Step::Accept,
        (_, false) => match others.fetch_add(1, Ordering::SeqCst) {
            0 => Step::Hold,
            // The queued blob's own later refusal still has its whole budget to wait out.
            1 => Step::Refuse(refusal("upload_busy", 100 * MS)),
            _ => Step::Accept,
        },
    });
    let uploads = peer.uploads(None, limits);
    std::thread::scope(|s| {
        let x = s.spawn(|| uploads.put(&X, b""));
        assert_eq!(arrivals.next(), X);
        let b = s.spawn(|| uploads.put(&B, b""));
        let c = s.spawn(|| uploads.put(&C, b""));
        while arrivals.next() == X {}
        std::thread::sleep(limits.budget * 2);
        assert!(peer.floor.remaining().is_zero());
        let queued = (b.is_finished(), c.is_finished());
        peer.release();
        let results = [x.join(), b.join(), c.join()].map(|r| r.unwrap());
        assert!(
            results.iter().all(Result::is_ok),
            "finished while only queued (B, C) = {queued:?}: {results:?}"
        );
        assert_eq!(queued, (false, false));
    });
    // X twice, the held blob once, the queued blob refused once and then accepted.
    assert_eq!(peer.arrivals.load(Ordering::SeqCst), 5);
    assert_eq!(peer.peak.load(Ordering::SeqCst), 1);
}

/// A blob that was never refused itself reports the refusal that set the floor it cannot
/// wait out, with the delay actually left on it.
#[test]
fn a_new_contender_reports_the_refusal_that_set_the_floor() {
    for code in ["upload_busy", "rate_limited"] {
        let (peer, _arrivals) = Peer::new(|_, _| Step::Accept);
        let uploads = peer.uploads(None, Limits::default());
        // Another dispatcher of this endpoint and credential was just refused.
        peer.floor.record_refusal(code, Duration::from_secs(60));
        let (reported, left) = rate_limited(uploads.put(&B, b""));
        assert_eq!(reported, code);
        assert!(left > MAX_BUSY_WAIT && left <= Duration::from_secs(60));
        assert_eq!(peer.arrivals.load(Ordering::SeqCst), 0);
    }
}

/// Each floor is short enough to wait for, but together they exceed the budget.
#[test]
fn retry_waits_stay_bounded_by_the_budget_across_extended_floors() {
    for code in ["upload_busy", "rate_limited"] {
        let limits = Limits {
            max_wait: 5000 * MS,
            budget: 1000 * MS,
        };
        let (peer, _arrivals) = Peer::new(|_, _| Step::Accept);
        let uploads = peer.uploads(None, limits);
        peer.floor.record_refusal(code, 900 * MS);
        let began = Instant::now();
        let result = std::thread::scope(|s| {
            let put = s.spawn(|| uploads.put(&B, b""));
            std::thread::sleep(300 * MS);
            peer.floor.record_refusal(code, 900 * MS);
            put.join().unwrap()
        });
        let (reported, left) = rate_limited(result);
        assert_eq!(reported, code);
        assert!(!left.is_zero() && left <= 900 * MS, "{left:?}");
        assert!(began.elapsed() < limits.budget);
        assert_eq!(peer.arrivals.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn interruption_ends_a_queue_wait_and_a_retry_wait() {
    let limits = Limits {
        max_wait: 30_000 * MS,
        budget: 30_000 * MS,
    };
    // Queued behind an upload that stays in flight; no floor is live.
    let stop = TransportInterrupt::new();
    let (peer, arrivals) = Peer::new(|pos, _| match pos {
        0 => Step::Refuse(refusal("upload_busy", 20 * MS)),
        _ => Step::Hold,
    });
    let uploads = peer.uploads(Some(&stop), limits);
    std::thread::scope(|s| {
        let x = s.spawn(|| uploads.put(&X, b""));
        assert_eq!((arrivals.next(), arrivals.next()), (X, X));
        let b = s.spawn(|| uploads.put(&B, b""));
        std::thread::sleep(150 * MS);
        assert!(!b.is_finished());
        stop.interrupt();
        assert!(interrupted(&b.join().unwrap()));
        assert!(!x.is_finished());
        peer.release();
        x.join().unwrap().unwrap();
    });
    assert_eq!(peer.arrivals.load(Ordering::SeqCst), 2);

    // Waiting out a floor that is within both limits.
    let stop = TransportInterrupt::new();
    let (peer, _arrivals) = Peer::new(|_, _| Step::Accept);
    let uploads = peer.uploads(Some(&stop), limits);
    peer.floor
        .record_refusal("upload_busy", Duration::from_secs(20));
    let began = Instant::now();
    std::thread::scope(|s| {
        let b = s.spawn(|| uploads.put(&B, b""));
        std::thread::sleep(150 * MS);
        assert!(!b.is_finished());
        stop.interrupt();
        assert!(interrupted(&b.join().unwrap()));
    });
    assert!(began.elapsed() < Duration::from_secs(10));
    assert_eq!(peer.arrivals.load(Ordering::SeqCst), 0);
}
