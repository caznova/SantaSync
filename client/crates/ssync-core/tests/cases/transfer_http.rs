//! On-wire interruption regressions. Normal Vault::open (no injected Remote),
//! with a loopback HTTP proxy that withholds selected replies from TestServer.
use super::*;
use ssync_testserver::{TEST_TOKEN, TestServer};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    time::Instant,
};

static NEXT_CONNECTION_ID: AtomicU64 = AtomicU64::new(1);

const BOUND: Duration = Duration::from_secs(2);

struct Completion<T> {
    dispatch: Instant,
    end: Instant,
    value: T,
}
struct Task<T> {
    queued: Instant,
    started: mpsc::Receiver<Instant>,
    done: mpsc::Receiver<Completion<T>>,
    worker: thread::JoinHandle<()>,
}
fn spawn<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Task<T> {
    let queued = Instant::now();
    let (started_tx, started) = mpsc::channel();
    let (done_tx, done) = mpsc::channel();
    let worker = thread::spawn(move || {
        let began = Instant::now();
        let _ = started_tx.send(began);
        // The dispatch boundary is after the start notification, immediately
        // before entering the timed closure (not before a diagnostic log).
        let dispatch = Instant::now();
        let value = f();
        let end = Instant::now();
        let _ = done_tx.send(Completion {
            dispatch,
            end,
            value,
        });
    });
    Task {
        queued,
        started,
        done,
        worker,
    }
}
impl<T> Task<T> {
    fn finish(self, label: &str, start: Instant, hold: Option<&Hold>) -> T {
        self.finish_after_timeout(label, start, hold, || {})
    }

    // The hook only runs AFTER the real first receive has timed out. Controls
    // can release a delivery/dispatch gate without racing a sleep against recv.
    // All callers, including controls, use the same waits and assertions below.
    fn finish_after_timeout(
        self,
        label: &str,
        start: Instant,
        hold: Option<&Hold>,
        after_timeout: impl FnOnce(),
    ) -> T {
        let wait_start = Instant::now();
        let first = self.done.recv_timeout(BOUND);
        let first_observed = Instant::now();
        let consumer_deadline_missed = matches!(first, Err(mpsc::RecvTimeoutError::Timeout));
        let result = if consumer_deadline_missed {
            eprintln!(
                "{label}: first_receive_timeout reference={start:?} queued={:?} wait_start={wait_start:?} first_observed={first_observed:?} hold={:?}",
                self.queued,
                hold.map(Hold::status),
            );
            after_timeout();
            self.done.recv_timeout(TEN)
        } else {
            first
        };
        let observed = Instant::now();
        // The start signal is sent before completion. Do not add another wait
        // on a disconnected or hung producer just to obtain diagnostics.
        let producer_start = self.started.try_recv();
        let receipt = format!(
            "{label}: reference={start:?} queued={:?} worker_start={producer_start:?} wait_start={wait_start:?} first_observed={first_observed:?} observed={observed:?} first_wait={:?} consumer_deadline_missed={consumer_deadline_missed} hold={:?}",
            self.queued,
            first_observed.duration_since(wait_start),
            hold.map(Hold::status),
        );
        let completion = result.unwrap_or_else(|error| {
            panic!("{receipt}: completion unavailable: {error:?} (diagnostic grace only after first timeout)")
        });
        let elapsed = completion.end.saturating_duration_since(start);
        let timing = format!(
            "{receipt} dispatch={:?} producer_end={:?} queue_to_dispatch={:?} producer_operation={:?} producer_elapsed={elapsed:?} consumer_lag={:?} hold_to_dispatch={:?} held_at_completion={:?}",
            completion.dispatch,
            completion.end,
            completion.dispatch.saturating_duration_since(self.queued),
            completion
                .end
                .saturating_duration_since(completion.dispatch),
            observed.saturating_duration_since(completion.end),
            hold.and_then(|h| h
                .status()
                .ready
                .and_then(|at| completion.dispatch.checked_duration_since(at))),
            hold.map(|h| h.status().held_at(completion.end)),
        );
        eprintln!("{timing}");
        // A retired driver's dispatch precedes the hold, so hold_to_dispatch
        // is None for that task; its elapsed reference remains the hold time.
        assert!(elapsed < BOUND, "{timing}: producer exceeded {BOUND:?}");
        // Grace is diagnostic only: timely production with late delivery MUST
        // still fail the original relative receiver deadline.
        assert!(
            !consumer_deadline_missed,
            "{timing}: consumer did not receive completion within {BOUND:?}"
        );
        self.worker.join().unwrap();
        completion.value
    }
}
#[cfg(test)]
mod timing_tests {
    use super::*;

    pub(super) fn panic_text(f: impl FnOnce()) -> String {
        let error = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
            .expect_err("the real Task::finish acceptance path must reject this completion");
        if let Some(text) = error.downcast_ref::<String>() {
            text.clone()
        } else {
            error.downcast_ref::<&str>().unwrap().to_string()
        }
    }

    // Inject timestamps, not a second acceptance predicate. Completion is
    // already in the channel before finish starts, irrespective of scheduling.
    fn ready_task(start: Instant, elapsed: Duration) -> Task<u32> {
        let (started_tx, started) = mpsc::channel();
        let (done_tx, done) = mpsc::channel();
        started_tx.send(start).unwrap();
        done_tx
            .send(Completion {
                dispatch: start,
                end: start + elapsed,
                value: 7,
            })
            .unwrap();
        Task {
            queued: start,
            started,
            done,
            worker: thread::spawn(|| {}),
        }
    }

    #[test]
    fn finish_accepts_ready_completion_strictly_before_bound() {
        let start = Instant::now() - BOUND;
        assert_eq!(
            ready_task(start, BOUND - Duration::from_nanos(1)).finish("ready-before", start, None),
            7
        );
    }

    #[test]
    fn finish_rejects_ready_completion_at_and_after_bound() {
        for elapsed in [BOUND, BOUND + Duration::from_nanos(1)] {
            let start = Instant::now() - elapsed;
            let message = panic_text(|| {
                ready_task(start, elapsed).finish("ready-late", start, None);
            });
            assert!(
                message.contains("ready-late") && message.contains("producer exceeded 2s"),
                "{message}"
            );
            assert!(
                message.contains("consumer_deadline_missed=false"),
                "{message}"
            );
        }
    }

    #[test]
    fn finish_rejects_timely_producer_delivered_after_first_receive_timeout() {
        let start = Instant::now();
        let (started_tx, started) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (done_tx, done) = mpsc::channel();
        started_tx.send(start).unwrap();
        let worker = thread::spawn(move || {
            // No delivery is possible until finish observes its actual 2s
            // timeout. Synthetic timely production isolates receiver policy.
            release_rx.recv_timeout(TEN).unwrap();
            done_tx
                .send(Completion {
                    dispatch: start,
                    end: start,
                    value: (),
                })
                .unwrap();
        });
        let task = Task {
            queued: start,
            started,
            done,
            worker,
        };
        let message = panic_text(|| {
            task.finish_after_timeout("late-delivery", start, None, || {
                release_tx.send(()).unwrap()
            });
        });
        assert!(
            message.contains("consumer did not receive completion within 2s"),
            "{message}"
        );
        assert!(
            message.contains("producer_elapsed=0ns")
                && message.contains("consumer_deadline_missed=true"),
            "{message}"
        );
        assert!(!message.contains("producer exceeded"), "{message}");
    }

    #[test]
    fn finish_attributes_disconnected_producer() {
        let start = Instant::now();
        let (started_tx, started) = mpsc::channel();
        let (done_tx, done) = mpsc::channel::<Completion<()>>();
        started_tx.send(start).unwrap();
        drop(done_tx);
        let task = Task {
            queued: start,
            started,
            done,
            worker: thread::spawn(|| {}),
        };
        let message = panic_text(|| {
            task.finish("strand=control phase=disconnect", start, None);
        });
        for field in [
            "strand=control phase=disconnect",
            "queued=",
            "worker_start=Ok",
            "first_wait=",
            "consumer_deadline_missed=false",
            "completion unavailable: Disconnected",
        ] {
            assert!(message.contains(field), "missing {field}: {message}");
        }
    }

    #[test]
    fn finish_attributes_producer_missing_through_grace() {
        let start = Instant::now();
        let (started_tx, started) = mpsc::channel();
        let (done_tx, done) = mpsc::channel::<Completion<()>>();
        started_tx.send(start).unwrap();
        let task = Task {
            queued: start,
            started,
            done,
            worker: thread::spawn(|| {}),
        };
        let message = panic_text(|| {
            task.finish("strand=control phase=missing", start, None);
        });
        // Keep the sender connected through BOTH real waits (2s + 10s).
        drop(done_tx);
        for field in [
            "strand=control phase=missing",
            "queued=",
            "worker_start=Ok",
            "first_wait=",
            "consumer_deadline_missed=true",
            "completion unavailable: Timeout",
        ] {
            assert!(message.contains(field), "missing {field}: {message}");
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Phase {
    Stats,
    StatsFinal,
    Checkpoint,
    Blob,
    BlobFinal,
    BatchFinal,
    AppendFinal,
    PostAppendHeader,
    PostAppendLog,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReleaseReason {
    Explicit,
    SafetyTimeout,
    ConsumerDropped,
}
#[derive(Clone, Copy, Debug, Default)]
struct HoldStatus {
    ready: Option<Instant>,
    released: Option<(Instant, ReleaseReason)>,
}
impl HoldStatus {
    fn held_at(self, at: Instant) -> bool {
        self.ready.is_some_and(|ready| ready <= at)
            && self.released.is_none_or(|(released, _)| at < released)
    }
}
struct Rule {
    strand: &'static str,
    phase: Phase,
    seen: usize,
    retry_bytes: Option<Vec<u8>>,
    ready: mpsc::Sender<Instant>,
    release: mpsc::Receiver<()>,
    released: mpsc::Sender<()>,
    status: Arc<Mutex<HoldStatus>>,
    expected: usize,
    seen_count: Arc<AtomicUsize>,
}
struct Hold {
    strand: &'static str,
    phase: Phase,
    ready: mpsc::Receiver<Instant>,
    expected: usize,
    seen_count: Arc<AtomicUsize>,
    release: mpsc::Sender<()>,
    released: mpsc::Receiver<()>,
    status: Arc<Mutex<HoldStatus>>,
}
impl Hold {
    fn label(&self, operation: &str) -> String {
        format!(
            "strand={} phase={:?} operation={operation}",
            self.strand, self.phase
        )
    }
    fn status(&self) -> HoldStatus {
        *self.status.lock().unwrap()
    }
    fn ready(&self) -> Instant {
        let ready = self.ready.recv_timeout(TEN).unwrap_or_else(|error| {
            let seen = self.seen_count.load(Ordering::SeqCst);
            panic!(
                "{}: {error:?} status={:?} required_matching_requests={} observed_matching_requests={seen}",
                self.label("wait hold ready"),
                self.status(),
                self.expected,
            )
        });
        // Timestamp AFTER recv: includes wakeup/scheduling latency for a waiter
        // that was blocked before the proxy finished reading the upstream reply.
        let received = Instant::now();
        eprintln!(
            "{} proxy_hold_ready={ready:?} consumer_received={received:?} hold_ready_to_receipt={:?} status={:?}",
            self.label("barrier"),
            received.duration_since(ready),
            self.status(),
        );
        ready
    }
    fn timed<T: Send + 'static>(
        &self,
        operation: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let start = Instant::now();
        spawn(f).finish(&self.label(operation), start, Some(self))
    }
    fn assert_held(&self) {
        let status = self.status();
        assert!(
            status.ready.is_some() && status.released.is_none(),
            "{}: response was not still held: {status:?}",
            self.label("held progress")
        );
    }
    fn release(self) {
        self.assert_held();
        self.release.send(()).unwrap();
        self.released.recv_timeout(TEN).unwrap_or_else(|error| {
            panic!(
                "{}: {error:?} status={:?}",
                self.label("release ack"),
                self.status()
            )
        });
        assert_eq!(
            self.status().released.map(|(_, reason)| reason),
            Some(ReleaseReason::Explicit),
            "{}: fixture safety release is not evidence of progress while held",
            self.label("release")
        );
    }
}
struct Proxy {
    url: String,
    rule: Arc<Mutex<Option<Rule>>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Proxy {
    fn new(server: &TestServer) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let upstream = server
            .url()
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .to_owned();
        let rule = Arc::new(Mutex::new(None::<Rule>));
        let stop = Arc::new(AtomicBool::new(false));
        let worker = thread::spawn({
            let rule = rule.clone();
            let stop = stop.clone();
            move || {
                let mut workers = Vec::new();
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((socket, _address)) => {
                            let connection_id = NEXT_CONNECTION_ID.fetch_add(1, Ordering::SeqCst);
                            eprintln!(
                                "proxy connection_id={connection_id} phase=accept event=open"
                            );
                            let upstream = upstream.clone();
                            let rule = rule.clone();
                            workers.push(thread::spawn(move || {
                                exchange(connection_id, socket, &upstream, &rule)
                            }));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2))
                        }
                        Err(e) => panic!("accept: {e}"),
                    }
                }
                for worker in workers {
                    worker.join().unwrap();
                }
            }
        });
        Self {
            url,
            rule,
            stop,
            worker: Some(worker),
        }
    }
    fn arm(&self, strand: &'static str, phase: Phase) -> Hold {
        let (tx, ready) = mpsc::channel();
        let (release, rx) = mpsc::channel();
        let (done, released) = mpsc::channel();
        let status = Arc::new(Mutex::new(HoldStatus::default()));
        let expected = target_for_phase(phase);
        let seen_count = Arc::new(AtomicUsize::new(0));
        *self.rule.lock().unwrap() = Some(Rule {
            strand,
            phase,
            seen: 0,
            retry_bytes: None,
            ready: tx,
            release: rx,
            released: done,
            status: status.clone(),
            expected,
            seen_count: seen_count.clone(),
        });
        Hold {
            strand,
            phase,
            ready,
            expected,
            seen_count,
            release,
            released,
            status,
        }
    }
}
impl Drop for Proxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let result = self.worker.take().unwrap().join();
        if !thread::panicking() {
            result.unwrap();
        }
    }
}
fn target_for_phase(phase: Phase) -> usize {
    match phase {
        Phase::StatsFinal => 4,
        Phase::BlobFinal | Phase::BatchFinal | Phase::AppendFinal => 3,
        Phase::PostAppendHeader | Phase::PostAppendLog => 2,
        _ => 1,
    }
}

fn verify_required_requests(expected: usize, seen: usize) -> Result<(), String> {
    if seen == expected {
        Ok(())
    } else {
        Err(format!(
            "required proxy requests missing: expected={expected} observed={seen}"
        ))
    }
}

#[cfg(test)]
mod proxy_diagnostic_tests {
    use super::*;

    #[test]
    fn zero_byte_accepted_socket_is_distinct_from_partial_header() {
        assert_eq!(
            header_timeout_disposition(0),
            HeaderTimeoutDisposition::ZeroByteAcceptedSocket
        );
        assert_eq!(
            header_timeout_disposition(1),
            HeaderTimeoutDisposition::IncompleteRequiredHeader
        );
        assert_eq!(
            header_timeout_disposition(3),
            HeaderTimeoutDisposition::IncompleteRequiredHeader
        );
        // Zero bytes means no request header was observed, not proof whether
        // the client left an unused socket or cancelled before writing. A
        // partial header is never classified as idle and remains an error.
    }

    #[test]
    fn missing_expected_request_remains_a_failure() {
        assert!(verify_required_requests(2, 2).is_ok());
        let error = verify_required_requests(2, 1).unwrap_err();
        assert!(error.contains("expected=2 observed=1"));
    }
}

#[derive(Debug, PartialEq, Eq)]
enum HeaderTimeoutDisposition {
    ZeroByteAcceptedSocket,
    IncompleteRequiredHeader,
}
fn header_timeout_disposition(header_bytes: usize) -> HeaderTimeoutDisposition {
    if header_bytes == 0 {
        HeaderTimeoutDisposition::ZeroByteAcceptedSocket
    } else {
        HeaderTimeoutDisposition::IncompleteRequiredHeader
    }
}

struct ConnectionTrace {
    id: u64,
    phase: &'static str,
    bytes: usize,
}
impl Drop for ConnectionTrace {
    fn drop(&mut self) {
        eprintln!(
            "proxy connection_id={} phase={} event=close bytes={}",
            self.id, self.phase, self.bytes
        );
    }
}

fn exchange(
    connection_id: u64,
    mut client: TcpStream,
    upstream: &str,
    rules: &Mutex<Option<Rule>>,
) {
    let mut phase = "open";
    let mut bytes_read = 0usize;
    let mut trace = ConnectionTrace {
        id: connection_id,
        phase,
        bytes: bytes_read,
    };
    eprintln!("proxy connection_id={connection_id} phase={phase} event=socket_open");
    client.set_nonblocking(false).unwrap();
    client.set_read_timeout(Some(TEN)).unwrap();
    client.set_write_timeout(Some(TEN)).unwrap();
    let mut bytes = Vec::new();
    let mut buf = [0; 8192];
    phase = "header_read";
    trace.phase = phase;
    let end = loop {
        let read_started = Instant::now();
        let read_result = client.read(&mut buf);
        let read_elapsed = read_started.elapsed();
        match read_result {
            Ok(0) => {
                eprintln!(
                    "proxy connection_id={connection_id} phase={phase} event=cancel_or_peer_close bytes={bytes_read} elapsed={read_elapsed:?} cause=unknown disposition={:?}",
                    header_timeout_disposition(bytes_read)
                );
                if bytes_read == 0 {
                    return;
                }
                panic!(
                    "proxy connection_id={connection_id} phase={phase} incomplete header bytes={bytes_read} on EOF"
                );
            }
            Ok(n) => {
                bytes_read += n;
                trace.bytes = bytes_read;
                eprintln!(
                    "proxy connection_id={connection_id} phase={phase} event=read bytes={n} total_bytes={bytes_read} elapsed={read_elapsed:?}"
                );
                bytes.extend_from_slice(&buf[..n]);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) && bytes_read == 0 =>
            {
                let disposition = header_timeout_disposition(bytes_read);
                eprintln!(
                    "proxy connection_id={connection_id} phase={phase} event=read_timeout bytes={bytes_read} elapsed={read_elapsed:?} disposition={disposition:?}"
                );
                eprintln!(
                    "proxy connection_id={connection_id} phase={phase} event=cancel_or_idle_timeout bytes={bytes_read} cause=unknown"
                );
                return;
            }
            Err(error) => {
                eprintln!(
                    "proxy connection_id={connection_id} phase={phase} event=read_error bytes={bytes_read} elapsed={read_elapsed:?} kind={:?}",
                    error.kind()
                );
                panic!(
                    "proxy connection_id={connection_id} phase={phase} read failed after {bytes_read} bytes: {error}"
                );
            }
        }
        if let Some(i) = bytes.windows(4).position(|s| s == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let header = String::from_utf8(bytes[..end].to_vec()).unwrap();
    let first = header.lines().next().unwrap();
    if header
        .lines()
        .any(|line| line.eq_ignore_ascii_case("expect: 100-continue"))
    {
        client.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
    }
    let length = header
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0);
    while bytes.len() < end + length {
        let read_started = Instant::now();
        let n = client.read(&mut buf).unwrap_or_else(|error| {
            panic!("proxy connection_id={connection_id} phase=body_read bytes={bytes_read} read failed: {error}")
        });
        assert!(
            n > 0,
            "proxy connection_id={connection_id} phase=body_read unexpected EOF bytes={bytes_read}"
        );
        bytes_read += n;
        trace.bytes = bytes_read;
        eprintln!(
            "proxy connection_id={connection_id} phase=body_read event=read bytes={n} total_bytes={bytes_read} elapsed={:?}",
            read_started.elapsed()
        );
        bytes.extend_from_slice(&buf[..n]);
    }
    // Full request buffered at the proxy, not first-byte wire arrival.
    let request_complete = Instant::now();
    let mut held = None;
    let mut fail = false;
    {
        let mut guard = rules.lock().unwrap();
        if let Some(rule) = guard.as_mut() {
            let matches = match rule.phase {
                Phase::Stats | Phase::StatsFinal => first.starts_with("GET /v1/stats "),
                Phase::Checkpoint => first.starts_with("GET /v1/checkpoint "),
                Phase::Blob | Phase::BlobFinal => first.starts_with("PUT /v1/blobs/"),
                Phase::BatchFinal => first.starts_with("POST /v1/blobs/batch "),
                Phase::AppendFinal => first.starts_with("POST /v1/log "),
                Phase::PostAppendHeader => first.starts_with("GET /v1/vault "),
                Phase::PostAppendLog => first.starts_with("GET /v1/log?"),
            };
            if matches {
                rule.seen += 1;
                rule.seen_count.fetch_add(1, Ordering::SeqCst);
                let target = rule.expected;
                eprintln!(
                    "proxy connection_id={connection_id} phase=request_accounting event=matched required={target} observed={} request_bytes={}",
                    rule.seen,
                    bytes.len()
                );
                let retry = matches!(
                    rule.phase,
                    Phase::StatsFinal | Phase::BlobFinal | Phase::BatchFinal | Phase::AppendFinal
                );
                if retry {
                    if let Some(previous) = &rule.retry_bytes {
                        assert_eq!(&bytes, previous, "retries must send exact request bytes");
                    } else {
                        rule.retry_bytes = Some(bytes.clone());
                    }
                }
                fail = retry && rule.seen < target;
                if rule.seen == target {
                    held = guard.take();
                }
            }
        }
    }
    if fail {
        client.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        return;
    }
    phase = "upstream_open";
    trace.phase = phase;
    eprintln!(
        "proxy connection_id={connection_id} phase={phase} event=open upstream_request_bytes={}",
        bytes.len()
    );
    let mut remote = TcpStream::connect(upstream).unwrap();
    remote.set_read_timeout(Some(TEN)).unwrap();
    remote.set_write_timeout(Some(TEN)).unwrap();
    // Force one exchange per connection so EOF delimits the forwarded response.
    for line in header.lines().filter(|line| {
        !line.is_empty()
            && !line.to_ascii_lowercase().starts_with("connection:")
            && !line.to_ascii_lowercase().starts_with("expect:")
    }) {
        write!(remote, "{line}\r\n").unwrap();
    }
    remote.write_all(b"Connection: close\r\n\r\n").unwrap();
    remote.write_all(&bytes[end..]).unwrap();
    let mut reply = Vec::new();
    remote.read_to_end(&mut reply).unwrap();
    if let Some(hold) = held {
        verify_required_requests(hold.expected, hold.seen_count.load(Ordering::SeqCst))
            .unwrap_or_else(|error| {
                panic!("proxy connection_id={connection_id} phase=request_accounting {error}")
            });
        phase = "held_response";
        trace.phase = phase;
        eprintln!(
            "proxy connection_id={connection_id} phase={phase} event=open response_bytes={}",
            reply.len()
        );
        // The upstream response is fully buffered and will not be written to
        // the client until release. Record this boundary BEFORE any logging.
        let ready = {
            let mut status = hold.status.lock().unwrap();
            let ready = Instant::now();
            *status = HoldStatus {
                ready: Some(ready),
                released: None,
            };
            ready
        };
        let _ = hold.ready.send(ready);
        eprintln!(
            "strand={} phase={:?} proxy_request_complete={request_complete:?} proxy_hold_ready={ready:?} request_complete_to_hold={:?} request=matched",
            hold.strand,
            hold.phase,
            ready.duration_since(request_complete),
        );
        // Finite even if the assertion thread fails; never hide a hang in Drop.
        let reason = match hold.release.recv_timeout(TEN) {
            Ok(()) => ReleaseReason::Explicit,
            Err(mpsc::RecvTimeoutError::Timeout) => ReleaseReason::SafetyTimeout,
            Err(mpsc::RecvTimeoutError::Disconnected) => ReleaseReason::ConsumerDropped,
        };
        // Publish the release boundary atomically with the status snapshot,
        // before logging or attempting a client write. Readers must never see
        // a stale "held" status paired with a completion after this boundary.
        let released = {
            let mut status = hold.status.lock().unwrap();
            let released = Instant::now();
            status.released = Some((released, reason));
            released
        };
        eprintln!(
            "proxy connection_id={connection_id} phase=held_response event=release reason={reason:?} held_for={:?} bytes={}",
            released.duration_since(ready),
            reply.len()
        );
        eprintln!(
            "strand={} phase={:?} proxy_release={released:?} reason={reason:?} held_for={:?}",
            hold.strand,
            hold.phase,
            released.duration_since(ready)
        );
        phase = "response_write";
        trace.phase = phase;
        client.write_all(&reply).unwrap_or_else(|error| {
            eprintln!("proxy connection_id={connection_id} phase={phase} event=write_error bytes={} kind={:?}", reply.len(), error.kind());
            panic!("proxy connection_id={connection_id} phase={phase} response write failed: {error}")
        });
        eprintln!(
            "proxy connection_id={connection_id} phase={phase} event=write bytes={}",
            reply.len()
        );
        let _ = hold.released.send(());
    } else {
        phase = "response_write";
        trace.phase = phase;
        client.write_all(&reply).unwrap_or_else(|error| {
            eprintln!("proxy connection_id={connection_id} phase={phase} event=write_error bytes={} kind={:?}", reply.len(), error.kind());
            panic!("proxy connection_id={connection_id} phase={phase} response write failed: {error}")
        });
        eprintln!(
            "proxy connection_id={connection_id} phase={phase} event=write bytes={}",
            reply.len()
        );
    }
    drop(trace);
}
fn open(f: &Fixture) -> Vault {
    Vault::open(
        f.tmp.path().join("data").to_str().unwrap().into(),
        f.tmp.path().join("cache").to_str().unwrap().into(),
    )
    .unwrap()
}
fn setup(f: &Fixture, proxy: &Proxy) -> Vault {
    let v = open(f);
    v.configure(
        proxy.url.clone(),
        TEST_TOKEN.into(),
        "production-http".into(),
    )
    .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    v.set_checkpoint_trust(true);
    // Lane selection is by sealed size; keep these repetitive payloads in their raw-size
    // lane (PUT vs batch) so each phase holds the intended request.
    v.set_writer_options(ssync_core::WriterOptions {
        compression: false,
        delta: true,
    })
    .unwrap();
    v
}
fn start(v: &Vault, sources: &Map, cancel: &Arc<CancelToken>) -> Task<ssync_core::Result<u32>> {
    let v = v.clone();
    let sources = sources.clone();
    let cancel = cancel.clone();
    spawn(move || v.transfer_run_queue(1, &sources, &Log::default(), &cancel))
}

// Controlled on-wire counterpart of the delivery regression. This is NOT a
// reproduction of an unforced Mac scheduler stall: only the completion message
// is gated, after real token cancellation has returned on a held HTTP request.
#[test]
fn on_wire_timely_cancel_with_late_delivery_still_fails_receiver_bound() {
    let f = Fixture::new();
    let server = TestServer::with_store(TEST_TOKEN, f.remote.clone()).unwrap();
    let proxy = Proxy::new(&server);
    let v = setup(&f, &proxy);
    let bytes = large(1, 17);
    let sources = Map::default();
    let id = v
        .transfer_enqueue(skip(0, "delivery-control.bin", &bytes))
        .unwrap();
    sources.insert(id, bytes);
    let hold = proxy.arm("delivery-control", Phase::Stats);
    let cancel = Arc::new(CancelToken::new());
    let old = start(&v, &sources, &cancel);
    hold.ready();

    let queued = Instant::now();
    let (started_tx, started) = mpsc::channel();
    let (done_tx, done) = mpsc::channel();
    let (produced_tx, produced) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        started_tx.send(Instant::now()).unwrap();
        let dispatch = Instant::now();
        cancel.cancel();
        let end = Instant::now();
        produced_tx.send(end).unwrap();
        // Deterministic ordering: cannot send until the actual first 2s wait
        // has returned Timeout, regardless of preemption before that wait.
        release_rx.recv_timeout(TEN).unwrap();
        done_tx
            .send(Completion {
                dispatch,
                end,
                value: (),
            })
            .unwrap();
    });
    let end = produced.recv_timeout(TEN).unwrap();
    assert!(
        end.duration_since(queued) < BOUND,
        "control setup: real token cancel was not timely"
    );
    let task = Task {
        queued,
        started,
        done,
        worker,
    };
    let message = timing_tests::panic_text(|| {
        task.finish_after_timeout(
            &hold.label("gated token delivery"),
            queued,
            Some(&hold),
            || release_tx.send(()).unwrap(),
        );
    });
    assert!(
        message.contains("consumer did not receive completion within 2s"),
        "{message}"
    );
    assert!(
        message.contains("held_at_completion=Some(true)"),
        "{message}"
    );
    assert!(!message.contains("producer exceeded"), "{message}");
    // Verify the real interrupted driver and durable queue, still without
    // releasing the reply. Its own producer AND receiver bounds remain 2s.
    assert_eq!(
        old.finish(&hold.label("cancelled driver"), queued, Some(&hold)),
        Err(SsyncError::Cancelled)
    );
    assert_eq!(job(&v, id).state, TransferState::Queued);
    hold.timed("durable row cancel", {
        let v = v.clone();
        move || v.transfer_cancel(id)
    })
    .unwrap();
    assert_eq!(job(&v, id).state, TransferState::Cancelled);
    hold.release();
    assert_eq!(run(&v, 10, &sources).unwrap(), 0);
    assert_eq!(job(&v, id).state, TransferState::Cancelled);
    assert_eq!(f.remote.log_head().unwrap(), 0);
}

// Controlled real producer overrun: deliberately do NOT interrupt this driver.
// The fixture releases the reply after TEN, during diagnostic grace. The result
// must fail, and must not be described as recovery while the reply was held.
#[test]
fn on_wire_uncancelled_driver_overrun_reports_fixture_safety_release() {
    let f = Fixture::new();
    let server = TestServer::with_store(TEST_TOKEN, f.remote.clone()).unwrap();
    let proxy = Proxy::new(&server);
    let v = setup(&f, &proxy);
    let bytes = large(1, 21);
    let sources = Map::default();
    let id = v
        .transfer_enqueue(skip(0, "overrun-control.bin", &bytes))
        .unwrap();
    sources.insert(id, bytes.clone());
    // Hold the post-publication read: the original full-size upload has really
    // run before the gate, so diagnostic grace need not include that upload.
    let hold = proxy.arm("overrun-control", Phase::PostAppendLog);
    let old = start(&v, &sources, &Arc::new(CancelToken::new()));
    let ready = hold.ready();
    let message = timing_tests::panic_text(|| {
        let _ = old.finish(&hold.label("uncancelled driver"), ready, Some(&hold));
    });
    for field in [
        "producer exceeded 2s",
        "consumer_deadline_missed=true",
        "SafetyTimeout",
        "held_at_completion=Some(false)",
    ] {
        assert!(message.contains(field), "missing {field}: {message}");
    }
    let (released, reason) = hold.status().released.expect("fixture released reply");
    assert_eq!(reason, ReleaseReason::SafetyTimeout);
    assert!(released.duration_since(ready) >= TEN);
    // Exercise the real held-progress guard, not just diagnostic formatting.
    let message = timing_tests::panic_text(|| hold.assert_held());
    assert!(message.contains("response was not still held"), "{message}");
    assert_eq!(job(&v, id).state, TransferState::Done);
    assert_eq!(
        v.read_file(job(&v, id).node_id, 0, bytes.len() as u32)
            .unwrap(),
        bytes
    );
    assert_eq!(run(&v, 10, &sources).unwrap(), 0);
    assert_eq!(f.remote.log_head().unwrap(), 1);
}

#[test]
fn lock_stalls_successor_before_old_join_no_stale_writes() {
    for phase in [
        Phase::Stats,
        Phase::StatsFinal,
        Phase::Checkpoint,
        Phase::Blob,
        Phase::BlobFinal,
        Phase::BatchFinal,
        Phase::AppendFinal,
        Phase::PostAppendHeader,
        Phase::PostAppendLog,
    ] {
        eprintln!("strand=lock phase={phase:?} schedule_start");
        let schedule_setup_start = Instant::now();
        let f = Fixture::new();
        let server = TestServer::with_store(TEST_TOKEN, f.remote.clone()).unwrap();
        let proxy = Proxy::new(&server);
        let setup_start = Instant::now();
        let v = setup(&f, &proxy);
        eprintln!(
            "strand=lock phase={phase:?} setup={:?}",
            Instant::now().saturating_duration_since(setup_start)
        );
        let bytes = if matches!(phase, Phase::Blob) {
            large(1, 9)
        } else {
            vec![
                19;
                if matches!(phase, Phase::BlobFinal) {
                    100_000
                } else {
                    1000
                }
            ]
        };
        let sources = Map::default();
        let interrupted = v
            .transfer_enqueue(skip(0, "interrupted.bin", &bytes))
            .unwrap();
        sources.insert(interrupted, bytes.clone());
        let cancelled = v
            .transfer_enqueue(skip(0, "cancelled.txt", b"cancel me"))
            .unwrap();
        let successor = v
            .transfer_enqueue(skip(0, "successor.txt", b"successor"))
            .unwrap();
        sources.insert(successor, b"successor".to_vec());
        let key = v.export_session_key().unwrap();
        let hold = proxy.arm("lock", phase);
        let old = start(&v, &sources, &Arc::new(CancelToken::new()));
        let ready_at = hold.ready();
        eprintln!(
            "{} schedule_setup_through_hold_ready={:?}",
            hold.label("setup"),
            ready_at.duration_since(schedule_setup_start)
        );
        let retired = ready_at;
        hold.timed("lock", {
            let v = v.clone();
            move || v.lock()
        })
        .unwrap();
        hold.timed("successor unlock", {
            let v = v.clone();
            let key = key.clone();
            move || v.unlock_with_session_key(key)
        })
        .unwrap();
        hold.timed("successor durable cancel", {
            let v = v.clone();
            move || v.transfer_cancel(cancelled)
        })
        .unwrap();
        // Start AND finish the successor before receiving/joining the old run.
        assert_eq!(
            hold.timed("successor drain before old join", {
                let v = v.clone();
                let sources = sources.clone();
                move || run(&v, 10, &sources)
            })
            .unwrap(),
            2
        );
        assert!(matches!(
            old.finish(&hold.label("retired driver"), retired, Some(&hold)),
            Err(SsyncError::Locked | SsyncError::Cancelled)
        ));
        assert_eq!(job(&v, interrupted).state, TransferState::Done);
        assert_eq!(job(&v, successor).state, TransferState::Done);
        assert_eq!(job(&v, cancelled).state, TransferState::Cancelled);
        assert_eq!(
            v.read_file(job(&v, interrupted).node_id, 0, bytes.len() as u32)
                .unwrap(),
            bytes
        );
        assert_eq!(
            v.read_file(job(&v, successor).node_id, 0, 100).unwrap(),
            b"successor"
        );
        let snapshot = v.transfer_list(0, 10).unwrap();
        let head = f.remote.log_head().unwrap();
        let already_appended = matches!(
            phase,
            Phase::AppendFinal | Phase::PostAppendHeader | Phase::PostAppendLog
        );
        assert_eq!(
            head,
            if already_appended { 2 } else { 1 },
            "no republishing the interrupted file"
        );
        hold.release();
        assert_eq!(v.transfer_list(0, 10).unwrap(), snapshot);
        drop(v);
        let reopened = open(&f);
        reopened.unlock_with_session_key(key).unwrap();
        assert_eq!(reopened.transfer_list(0, 10).unwrap(), snapshot);
        assert_eq!(run(&reopened, 10, &sources).unwrap(), 0);
        assert_eq!(reopened.transfer_list(0, 10).unwrap(), snapshot);
        assert_eq!(
            f.remote.log_head().unwrap(),
            head,
            "no duplicate publication"
        );
    }
}

#[test]
fn ordinary_v2_blob_stall_is_interrupted_by_lock_or_cancel() {
    for lock in [false, true] {
        let f = Fixture::new();
        let server = TestServer::with_store(TEST_TOKEN, f.remote.clone()).unwrap();
        let proxy = Proxy::new(&server);
        let v = setup(&f, &proxy);
        let cancel = Arc::new(CancelToken::new());
        let hold = proxy.arm("upload", Phase::Blob);
        let task = spawn({
            let v = v.clone();
            let cancel = cancel.clone();
            move || {
                let bytes = vec![33; 100_000];
                v.upload_stream(
                    skip(0, "ordinary.bin", &bytes),
                    &Fixed(bytes),
                    &Log::default(),
                    &cancel,
                )
            }
        });
        let _ready = hold.ready();
        hold.assert_held();
        let start = Instant::now();
        if lock {
            v.lock().unwrap();
        } else {
            cancel.cancel();
        }
        let result = task.finish("ordinary upload interrupt", start, Some(&hold));
        assert!(matches!(
            (lock, result),
            (true, Err(SsyncError::Locked)) | (false, Err(SsyncError::Cancelled))
        ));
        assert_eq!(f.remote.log_head().unwrap(), 0);
        hold.release();
    }
}

#[test]
fn token_interrupt_then_durable_row_cancel_no_resurrection() {
    for phase in [
        Phase::Stats,
        Phase::StatsFinal,
        Phase::Checkpoint,
        Phase::Blob,
        Phase::BlobFinal,
        Phase::BatchFinal,
        Phase::AppendFinal,
        Phase::PostAppendHeader,
        Phase::PostAppendLog,
    ] {
        eprintln!("strand=cancel phase={phase:?} schedule_start");
        let schedule_setup_start = Instant::now();
        let f = Fixture::new();
        let server = TestServer::with_store(TEST_TOKEN, f.remote.clone()).unwrap();
        let proxy = Proxy::new(&server);
        let setup_start = Instant::now();
        let v = setup(&f, &proxy);
        eprintln!(
            "strand=cancel phase={phase:?} setup={:?}",
            Instant::now().saturating_duration_since(setup_start)
        );
        let bytes = if matches!(phase, Phase::Blob) {
            large(1, 13)
        } else {
            vec![
                23;
                if matches!(phase, Phase::BlobFinal) {
                    100_000
                } else {
                    1000
                }
            ]
        };
        let id = v
            .transfer_enqueue(skip(0, "cancel-me.bin", &bytes))
            .unwrap();
        let sources = Map::default();
        sources.insert(id, bytes.clone());
        let hold = proxy.arm("cancel", phase);
        let cancel = Arc::new(CancelToken::new());
        let old = start(&v, &sources, &cancel);
        let ready_at = hold.ready();
        eprintln!(
            "{} schedule_setup_through_hold_ready={:?}",
            hold.label("setup"),
            ready_at.duration_since(schedule_setup_start)
        );
        // Administrative row cancellation is not the active-driver interrupt API.
        assert!(matches!(
            hold.timed("active row cancel", {
                let v = v.clone();
                move || v.transfer_cancel(id)
            }),
            Err(SsyncError::Conflict(_))
        ));
        let started = Instant::now();
        hold.timed("token cancel", {
            let cancel = cancel.clone();
            move || cancel.cancel()
        });
        assert_eq!(
            old.finish(&hold.label("cancelled driver"), started, Some(&hold)),
            Err(SsyncError::Cancelled)
        );
        assert_eq!(job(&v, id).state, TransferState::Queued);
        hold.timed("durable row cancel", {
            let v = v.clone();
            move || v.transfer_cancel(id)
        })
        .unwrap();
        let snapshot = v.transfer_list(0, 10).unwrap();
        assert_eq!(job(&v, id).state, TransferState::Cancelled);
        let head = f.remote.log_head().unwrap();
        hold.release();
        assert_eq!(v.transfer_list(0, 10).unwrap(), snapshot);
        let key = v.export_session_key().unwrap();
        drop(v);
        let reopened = open(&f);
        reopened.unlock_with_session_key(key).unwrap();
        assert_eq!(reopened.transfer_list(0, 10).unwrap(), snapshot);
        assert_eq!(run(&reopened, 10, &sources).unwrap(), 0);
        assert_eq!(reopened.transfer_list(0, 10).unwrap(), snapshot);
        assert_eq!(f.remote.log_head().unwrap(), head);
        // Cancellation cannot undo an append already accepted by the peer.
        // A later ordinary sync may expose that file, never resurrect its row.
        reopened.sync_now().unwrap();
        let already_appended = matches!(
            phase,
            Phase::AppendFinal | Phase::PostAppendHeader | Phase::PostAppendLog
        );
        assert_eq!(head, u64::from(already_appended));
        if already_appended {
            assert_eq!(
                reopened
                    .read_file(job(&reopened, id).node_id, 0, bytes.len() as u32)
                    .unwrap(),
                bytes
            );
        } else {
            assert_eq!(
                reopened.get_node(job(&reopened, id).node_id),
                Err(SsyncError::NotFound)
            );
        }
        assert_eq!(reopened.transfer_list(0, 10).unwrap(), snapshot);
    }
}
