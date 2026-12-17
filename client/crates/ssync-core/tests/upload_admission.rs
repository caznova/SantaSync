//! Loopback integration tests for shared endpoint/credential upload admission.
//! Verifies that 429 Retry-After floors are published at the HTTP boundary
//! before local cancellation/lock masking, enforced across concurrent lanes
//! and successors, never shortened by missing/shorter hints, and isolated
//! across distinct endpoints or credentials.

use ssync_core::Vault;
use ssync_net::{HttpRemote, Remote};
use ssync_testserver::TEST_TOKEN;
use std::{
    io::Read,
    net::TcpListener,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[test]
fn admission_scope_canonicalizes_effective_port_but_preserves_isolation() {
    let a = HttpRemote::new("https://EXAMPLE.test", TEST_TOKEN).unwrap();
    let b = HttpRemote::new("https://example.test:443/v1", TEST_TOKEN).unwrap();
    assert!(Arc::ptr_eq(
        &a.upload_admission().unwrap(),
        &b.upload_admission().unwrap()
    ));
    for isolated in [
        HttpRemote::new("http://example.test:443", TEST_TOKEN).unwrap(),
        HttpRemote::new("https://example.test:444", TEST_TOKEN).unwrap(),
        HttpRemote::new("https://example.test/deploy", TEST_TOKEN).unwrap(),
    ] {
        assert!(!Arc::ptr_eq(
            &a.upload_admission().unwrap(),
            &isolated.upload_admission().unwrap()
        ));
    }
    let mut other_token = TEST_TOKEN.to_string();
    other_token.pop();
    other_token.push('Z');
    let credential = HttpRemote::new("https://example.test:443/v1", &other_token).unwrap();
    assert!(!Arc::ptr_eq(
        &a.upload_admission().unwrap(),
        &credential.upload_admission().unwrap()
    ));
}

#[derive(Clone, Debug)]
struct UploadWireEvent {
    at: Instant,
    response_at: Option<Instant>,
    method: String,
    path: String,
    status: Option<u16>,
}

/// A real HTTP relay around TestServer. It injects one protocol-valid upload
/// refusal, timestamps the 429 as it is written to the client, then records
/// subsequent upload request headers at relay ingress. No test-side wait is
/// used to enforce admission; production Vault paths decide when to send.
struct UploadRelay {
    url: String,
    events: Arc<Mutex<Vec<UploadWireEvent>>>,
    refuse: Arc<AtomicBool>,
    retry_after: Arc<Mutex<Option<Option<String>>>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}
impl UploadRelay {
    fn start(upstream: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let upstream = upstream
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .to_owned();
        let events = Arc::new(Mutex::new(Vec::new()));
        let refuse = Arc::new(AtomicBool::new(false));
        let retry_after = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let (events_bg, refuse_bg, retry_bg, stop_bg) = (
            events.clone(),
            refuse.clone(),
            retry_after.clone(),
            stop.clone(),
        );
        let worker = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((client, _)) => {
                        // Accepted sockets can inherit nonblocking mode. The worker
                        // uses blocking reads with timeouts, including between body chunks.
                        client.set_nonblocking(false).unwrap();
                        let upstream = upstream.clone();
                        let events = events_bg.clone();
                        let refuse = refuse_bg.clone();
                        let retry_after = retry_bg.clone();
                        thread::spawn(move || {
                            relay_exchange(client, &upstream, &events, &refuse, &retry_after)
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url: format!("http://{addr}"),
            events,
            refuse,
            retry_after,
            stop,
            worker: Some(worker),
        }
    }
    fn refuse_next_upload(&self) {
        self.refuse_next_upload_with(Some("1"));
    }
    fn refuse_next_upload_with(&self, hint: Option<&str>) {
        *self.retry_after.lock().unwrap() = Some(hint.map(str::to_owned));
        self.refuse.store(true, Ordering::Release);
    }
    fn upload_events(&self) -> Vec<UploadWireEvent> {
        self.events.lock().unwrap().clone()
    }
}
impl Drop for UploadRelay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
fn relay_exchange(
    mut client: std::net::TcpStream,
    upstream: &str,
    events: &Mutex<Vec<UploadWireEvent>>,
    refuse: &AtomicBool,
    retry_after: &Mutex<Option<Option<String>>>,
) {
    use std::io::Write;
    let _ = client.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = client.set_write_timeout(Some(Duration::from_secs(5)));
    let mut bytes = Vec::new();
    let mut buf = [0u8; 8192];
    let header_end = loop {
        let n = match client.read(&mut buf) {
            Ok(n) if n > 0 => n,
            _ => return,
        };
        bytes.extend_from_slice(&buf[..n]);
        if let Some(i) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8_lossy(&bytes[..header_end]).into_owned();
    let first = head.lines().next().unwrap_or("");
    let mut words = first.split_whitespace();
    let method = words.next().unwrap_or("");
    let path = words.next().unwrap_or("");
    let content_len = head
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    let ingress = Instant::now();
    let upload = (method == "PUT" && path.starts_with("/v1/blobs/"))
        || (method == "POST" && path == "/v1/blobs/batch");
    let event_index = if upload {
        let mut events = events.lock().unwrap();
        let index = events.len();
        events.push(UploadWireEvent {
            at: ingress,
            response_at: None,
            method: method.to_owned(),
            path: path.to_owned(),
            status: None,
        });
        Some(index)
    } else {
        None
    };
    while bytes.len() < header_end + content_len {
        let n = match client.read(&mut buf) {
            Ok(n) if n > 0 => n,
            _ => return,
        };
        bytes.extend_from_slice(&buf[..n]);
    }
    if upload
        && refuse
            .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    {
        let body = br#"{"error":{"code":"upload_busy","message":"busy"}}"#;
        let hint = retry_after
            .lock()
            .unwrap()
            .take()
            .unwrap_or(Some("1".to_owned()));
        let header = hint.map_or(String::new(), |value| format!("Retry-After: {}\r\n", value));
        let reply = format!(
            "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\n{header}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        if client.write_all(reply.as_bytes()).is_ok() {
            let response_at = Instant::now();
            if let Some(index) = event_index {
                let mut events = events.lock().unwrap();
                let event = &mut events[index];
                event.response_at = Some(response_at);
                event.status = Some(429);
            }
            let _ = client.write_all(body);
        }
        return;
    }
    let Ok(mut remote) = std::net::TcpStream::connect(upstream) else {
        return;
    };
    let _ = remote.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = remote.set_write_timeout(Some(Duration::from_secs(5)));
    for line in head
        .lines()
        .filter(|l| !l.is_empty() && !l.to_ascii_lowercase().starts_with("connection:"))
    {
        if writeln!(remote, "{line}").is_err() {
            return;
        }
    }
    if remote.write_all(b"Connection: close\r\n\r\n").is_err()
        || remote.write_all(&bytes[header_end..]).is_err()
    {
        return;
    }
    let mut response = Vec::new();
    if remote.read_to_end(&mut response).is_ok() {
        if let Some(index) = event_index {
            let mut events = events.lock().unwrap();
            let event = &mut events[index];
            event.status = response
                .split(|b| *b == b' ')
                .nth(1)
                .and_then(|s| std::str::from_utf8(s).ok())
                .and_then(|s| s.parse().ok());
        }
        let _ = client.write_all(&response);
    }
}

fn production_vault(server_url: &str, dir: &std::path::Path) -> Vault {
    let vault = Vault::open(
        dir.join("data").to_string_lossy().into_owned(),
        dir.join("cache").to_string_lossy().into_owned(),
    )
    .unwrap();
    vault
        .configure(
            server_url.to_owned(),
            TEST_TOKEN.to_owned(),
            "admission-test".into(),
        )
        .unwrap();
    vault
        .unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    vault
}

static SECRETS: std::sync::LazyLock<(
    ssync_format::VaultHeader,
    ssync_format::MasterKey,
    ssync_format::RecoveryKey,
)> = std::sync::LazyLock::new(|| {
    ssync_format::VaultHeader::create("admission test passphrase").unwrap()
});

fn request(name: &str, bytes: &[u8]) -> ssync_core::UploadRequest {
    ssync_core::UploadRequest {
        parent_id: ssync_core::ROOT_ID.into(),
        name: name.into(),
        mime: "text/plain".into(),
        size: bytes.len() as u64,
        mtime_ms: 1_700_000_000_000,
        taken_at_ms: 0,
        width: 0,
        height: 0,
        duration_ms: 0,
        thumb: None,
        conflict_policy: ssync_core::ConflictPolicy::Skip,
    }
}
#[derive(Default)]
struct NoopProgress;
impl ssync_core::TransferProgress for NoopProgress {
    fn on_progress(&self, _: u64, _: u64) {}
}

#[test]
fn scheduling_owner_defers_first_single_put_busy() {
    use ssync_core::{CancelToken, Fixed, SsyncError, TransferState, WriterOptions};
    use ssync_net::MemoryRemote;
    let tmp = tempfile::tempdir().unwrap();
    let memory = MemoryRemote::new();
    memory.create_vault(&SECRETS.0.to_json().unwrap()).unwrap();
    let peer = ssync_testserver::TestServer::with_store(TEST_TOKEN, memory).unwrap();
    let relay = UploadRelay::start(peer.url());
    let vault = production_vault(&relay.url, tmp.path());
    vault
        .set_writer_options(WriterOptions {
            compression: false,
            delta: false,
        })
        .unwrap();
    let bytes = vec![0x53; 256 * 1024];
    let id = vault
        .transfer_enqueue(request("single.bin", &bytes))
        .unwrap();
    relay.refuse_next_upload();
    let options = ssync_core::TransferRunOptions {
        upload_busy: ssync_core::UploadBusyPolicy::Defer,
    };
    let source = Fixed(bytes);
    let result = vault.transfer_run_queue_with_options(
        1,
        &source,
        &NoopProgress,
        &CancelToken::new(),
        options,
    );
    let returned = Instant::now();
    let events = relay.upload_events();
    assert_eq!(
        result,
        Err(SsyncError::UploadBusy {
            retry_after: Some(Duration::from_secs(1))
        })
    );
    assert_eq!(
        events.len(),
        1,
        "first busy must defer without another attempt: {events:?}"
    );
    assert_eq!(events[0].method, "PUT");
    assert_eq!(events[0].status, Some(429));
    assert!(returned.duration_since(events[0].response_at.unwrap()) < Duration::from_secs(1));
    assert_eq!(vault.transfer_list(0, 10).unwrap()[0].id, id);
    assert_eq!(
        vault.transfer_list(0, 10).unwrap()[0].state,
        TransferState::Queued
    );

    // The floor must already be published when the opted-in call returns.
    // Cancel another lane inside that floor, then drop the final Vault/remote
    // and reopen before dispatching both a successor lane and the SAME job.
    let refusal_at = events[0].response_at.unwrap();
    let cancel = Arc::new(CancelToken::new());
    let peer_cancel = cancel.clone();
    let peer_vault = vault.clone();
    let waiter = thread::spawn(move || {
        peer_vault.upload_stream(
            request("cancelled.txt", b"cancel"),
            &Fixed(b"cancel".to_vec()),
            &NoopProgress,
            &peer_cancel,
        )
    });
    thread::sleep(Duration::from_millis(100));
    cancel.cancel();
    assert_eq!(waiter.join().unwrap(), Err(SsyncError::Cancelled));
    assert_eq!(relay.upload_events().len(), 1);
    let key = vault.export_session_key().unwrap();
    vault.lock().unwrap();
    drop(vault);
    let reopened = Vault::open(
        tmp.path().join("data").to_string_lossy().into_owned(),
        tmp.path().join("cache").to_string_lossy().into_owned(),
    )
    .unwrap();
    reopened.unlock_with_session_key(key).unwrap();
    assert_eq!(
        reopened.transfer_list(0, 10).unwrap()[0].state,
        TransferState::Queued
    );
    let peer_vault = reopened.clone();
    let lane = thread::spawn(move || {
        peer_vault.upload_stream(
            request("peer.txt", b"peer"),
            &Fixed(b"peer".to_vec()),
            &NoopProgress,
            &CancelToken::new(),
        )
    });
    let retry_vault = reopened.clone();
    let retry = thread::spawn(move || {
        retry_vault.transfer_run_with_options(
            id,
            &source,
            &NoopProgress,
            &CancelToken::new(),
            options,
        )
    });
    assert!(lane.join().unwrap().is_ok());
    let done = retry.join().unwrap().unwrap();
    assert_eq!((done.id, done.state), (id, TransferState::Done));
    let events = relay.upload_events();
    assert_eq!(events.len(), 3);
    for event in &events[1..] {
        assert_eq!(event.status, Some(201));
        assert!(event.at.duration_since(refusal_at) >= Duration::from_secs(1));
    }
}

#[test]
fn production_vault_lock_drops_last_remote_but_preserves_wire_deadline() {
    use ssync_net::{MemoryRemote, Remote};
    let tmp = tempfile::tempdir().unwrap();
    let memory = MemoryRemote::new();
    memory.create_vault(&SECRETS.0.to_json().unwrap()).unwrap();
    let peer = ssync_testserver::TestServer::with_store(TEST_TOKEN, memory).unwrap();
    let relay = UploadRelay::start(peer.url());
    let vault = production_vault(&relay.url, tmp.path());
    let key = vault.export_session_key().unwrap();
    vault
        .set_writer_options(ssync_core::WriterOptions {
            compression: false,
            delta: false,
        })
        .unwrap();

    relay.refuse_next_upload();
    let first_bytes = b"first upload";
    let first = vault.upload_stream(
        request("first.txt", first_bytes),
        &ssync_core::Fixed(first_bytes.to_vec()),
        &NoopProgress,
        &ssync_core::CancelToken::new(),
    );
    assert!(
        matches!(first, Err(ssync_core::SsyncError::UploadBusy { .. })),
        "{first:?}"
    );
    let events = relay.upload_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].status, Some(429));
    let refusal_at = events[0]
        .response_at
        .expect("monotonic 429 header write timestamp");

    // Lock retires the session and its only strong HttpRemote owner. Unlock
    // constructs a fresh remote; it must recover the registry's live deadline.
    vault.lock().unwrap();
    vault.unlock_with_session_key(key).unwrap();
    let before = relay.upload_events().len();
    let peer_vault = vault.clone();
    let one = thread::spawn(move || {
        let data = b"eligible successor";
        peer_vault.upload_stream(
            request("successor.txt", data),
            &ssync_core::Fixed(data.to_vec()),
            &NoopProgress,
            &ssync_core::CancelToken::new(),
        )
    });
    let other_vault = vault.clone();
    let two = thread::spawn(move || {
        let data = b"second lane";
        other_vault.upload_stream(
            request("second-lane.txt", data),
            &ssync_core::Fixed(data.to_vec()),
            &NoopProgress,
            &ssync_core::CancelToken::new(),
        )
    });
    assert!(one.join().unwrap().is_ok());
    assert!(two.join().unwrap().is_ok());
    let events = relay.upload_events();
    let successors = &events[before..];
    assert_eq!(successors.len(), 2, "wire requests: {events:?}");
    for event in successors {
        assert_eq!(
            event.status,
            Some(201),
            "eligible retries must succeed: {events:?}"
        );
        let elapsed = event.at.duration_since(refusal_at);
        assert!(
            elapsed >= Duration::from_secs(1),
            "write dispatched {elapsed:?} after actual 429 headers"
        );
    }
}

#[test]
fn production_batch_queue_cancel_lock_and_durable_retry_respect_floor() {
    use ssync_core::{CancelToken, SsyncError, TransferState};
    use ssync_net::{MemoryRemote, Remote};
    let tmp = tempfile::tempdir().unwrap();
    let memory = MemoryRemote::new();
    memory.create_vault(&SECRETS.0.to_json().unwrap()).unwrap();
    let peer = ssync_testserver::TestServer::with_store(TEST_TOKEN, memory).unwrap();
    let relay = UploadRelay::start(peer.url());
    let vault = production_vault(&relay.url, tmp.path());
    let key = vault.export_session_key().unwrap();
    let bytes = b"durable batch job".to_vec();
    let id = vault
        .transfer_enqueue(request("queued.txt", &bytes))
        .unwrap();
    let source = ssync_core::Fixed(bytes.clone());

    relay.refuse_next_upload();
    let owner = vault.transfer_run(id, &source, &NoopProgress, &CancelToken::new());
    assert!(
        matches!(owner, Err(SsyncError::UploadBusy { .. })),
        "{owner:?}"
    );
    assert_eq!(
        vault.transfer_list(0, 10).unwrap()[0].state,
        TransferState::Queued
    );
    let first = relay.upload_events();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].status, Some(429));
    assert_eq!(first[0].method, "POST");
    assert_eq!(first[0].path, "/v1/blobs/batch");
    let refusal_at = first[0].response_at.unwrap();

    // Deliver shorter then absent Retry-After values from actual 429 responses
    // on an equivalent remote. Neither may erase the original live deadline.
    let alias = HttpRemote::new(&relay.url, TEST_TOKEN).unwrap();
    relay.refuse_next_upload_with(Some("0"));
    let short = alias.put_blob(blake3::hash(b"short hint").as_bytes(), b"short hint");
    assert!(
        matches!(short, Err(ssync_net::RemoteError::RateLimited { retry_after: Some(d), .. }) if d.is_zero())
    );
    relay.refuse_next_upload_with(None);
    let missing = alias.put_blob(blake3::hash(b"missing hint").as_bytes(), b"missing hint");
    assert!(matches!(missing, Err(ssync_net::RemoteError::Protocol(_))));
    let remaining = alias.upload_admission().unwrap().remaining();
    assert!(
        remaining > Duration::from_millis(500),
        "short/missing hints shortened floor to {remaining:?}"
    );
    drop(alias); // Do not keep a hidden remote owner alive across lock/unlock.

    // A waiter is cancellation-responsive while the shared production floor
    // is live. It performs no blob write and leaves the durable row queued.
    let cancel = std::sync::Arc::new(CancelToken::new());
    let waiter_vault = vault.clone();
    let waiter_cancel = cancel.clone();
    let waiter = thread::spawn(move || {
        let waiting_bytes = b"cancel waiter".to_vec();
        waiter_vault.upload_stream(
            request("cancel-waiter.txt", &waiting_bytes),
            &ssync_core::Fixed(waiting_bytes),
            &NoopProgress,
            &waiter_cancel,
        )
    });
    thread::sleep(Duration::from_millis(100));
    cancel.cancel();
    assert!(matches!(waiter.join().unwrap(), Err(SsyncError::Cancelled)));
    assert_eq!(relay.upload_events().len(), 3);

    // A production queue worker enters its admission wait. Lock interrupts it;
    // after joining it, unlock drops/recreates the last remote owner before the
    // durable batch retry and independent single-PUT lane are dispatched.
    let waiter_vault = vault.clone();
    let waiter_source = ssync_core::Fixed(bytes.clone());
    let lock_waiter = thread::spawn(move || {
        waiter_vault.transfer_run(id, &waiter_source, &NoopProgress, &CancelToken::new())
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while vault.transfer_list(0, 10).unwrap()[0].state != TransferState::Running {
        assert!(
            Instant::now() < deadline,
            "queue worker never became durable Running"
        );
        thread::sleep(Duration::from_millis(5));
    }
    vault.lock().unwrap();
    assert!(matches!(
        lock_waiter.join().unwrap(),
        Err(SsyncError::Locked)
    ));
    vault.unlock_with_session_key(key.clone()).unwrap();
    assert_eq!(
        vault.transfer_list(0, 10).unwrap()[0].state,
        TransferState::Running,
        "lock preserves the durable interrupted Running row for recovery"
    );
    let before = relay.upload_events().len();
    let lane_vault = vault.clone();
    let lane = thread::spawn(move || {
        let data = b"parallel single lane";
        lane_vault.upload_stream(
            request("parallel.txt", data),
            &ssync_core::Fixed(data.to_vec()),
            &NoopProgress,
            &CancelToken::new(),
        )
    });
    let queued_vault = vault.clone();
    let queued = thread::spawn(move || {
        queued_vault.transfer_run(id, &source, &NoopProgress, &CancelToken::new())
    });
    assert!(lane.join().unwrap().is_ok());
    assert_eq!(queued.join().unwrap().unwrap().state, TransferState::Done);
    let events = relay.upload_events();
    let successors = &events[before..];
    assert_eq!(successors.len(), 2, "wire requests: {events:?}");
    assert!(
        successors
            .iter()
            .any(|event| event.method == "POST" && event.path == "/v1/blobs/batch")
    );
    assert!(
        successors
            .iter()
            .any(|event| event.method == "PUT" && event.path.starts_with("/v1/blobs/"))
    );
    for event in successors {
        assert!(
            matches!(event.status, Some(200 | 201)),
            "request must become eligible and succeed: {events:?}"
        );
        let elapsed = event.at.duration_since(refusal_at);
        assert!(
            elapsed >= Duration::from_secs(1),
            "batch/single dispatch at {elapsed:?} from actual 429 headers"
        );
    }
    assert_eq!(
        vault.transfer_list(0, 10).unwrap()[0].state,
        TransferState::Done
    );
    let durable = vault.transfer_list(0, 10).unwrap();
    vault.lock().unwrap();
    drop(vault);
    let reopened = Vault::open(
        tmp.path().join("data").to_string_lossy().into_owned(),
        tmp.path().join("cache").to_string_lossy().into_owned(),
    )
    .unwrap();
    reopened.unlock_with_session_key(key).unwrap();
    assert_eq!(reopened.transfer_list(0, 10).unwrap(), durable);
}
