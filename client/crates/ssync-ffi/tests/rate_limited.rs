//! Production FFI -> Core -> HTTP regression. Real peer and malformed-wire controls
//! are deliberately separate: synthetic responses are not evidence of peer behavior.
use ssync_ffi::{SsyncError, Vault};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

struct Peer(Child);
impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn vault(dir: &tempfile::TempDir) -> Arc<Vault> {
    Vault::open(
        dir.path().join("client-data").to_str().unwrap().into(),
        dir.path().join("client-cache").to_str().unwrap().into(),
    )
    .unwrap()
}

#[test]
fn release_server_configure_preserves_rate_limit_without_inline_retry() {
    let Some(binary) = std::env::var_os("SSYNC_SERVER_BIN") else {
        eprintln!("set SSYNC_SERVER_BIN to run the pinned-peer FFI regression");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let ops = dir.path().join("ops.toml");
    std::fs::write(&ops, "[limits]\nrequests_per_second = 1\nrequest_burst = 1\nglobal_requests_per_second = 10\nglobal_request_burst = 10\nauth_denials_per_second = 10\nauth_denial_burst = 10\nuploads_per_credential = 1\nuploads_global = 1\n").unwrap();
    let data = dir.path().join("peer");
    std::fs::create_dir(&data).unwrap();
    let audit_path = dir.path().join("audit.jsonl");
    let mut peer = Peer(
        Command::new(binary)
            .arg("--data-dir")
            .arg(data)
            .args([
                "--listen",
                "127.0.0.1:0",
                "--enable-limits",
                "--audit-json",
                "--ops-config-file",
            ])
            .arg(ops)
            .env("SSYNC_TOKENS", ssync_testserver::TEST_TOKEN)
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&audit_path).unwrap())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(peer.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let addr: SocketAddr = line
        .trim()
        .strip_prefix("listening on ")
        .unwrap()
        .parse()
        .unwrap();
    assert!(addr.ip().is_loopback());
    let url = format!("http://{addr}");
    let v = vault(&dir);
    v.probe_server(url.clone(), ssync_testserver::TEST_TOKEN.into())
        .unwrap();
    let mut calls = 0;
    // A descheduled host may refill the one-token bucket. Permit a bounded number
    // of NotFound reads, but never accept a test run that did not observe a refusal.
    loop {
        calls += 1;
        let result = v.configure(
            url.clone(),
            ssync_testserver::TEST_TOKEN.into(),
            "rate-regression".into(),
        );
        match result {
            Err(SsyncError::RateLimited { retry_after }) => {
                assert_eq!(retry_after, Some(Duration::from_secs(1)));
                break;
            }
            Err(SsyncError::NotFound) if calls < 3 => (),
            other => panic!("expected bounded rate refusal, got {other:?}"),
        }
    }
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(
        v.configure(
            url,
            ssync_testserver::TEST_TOKEN.into(),
            "rate-regression".into()
        ),
        Err(SsyncError::NotFound)
    );
    // Audit is asynchronous to response delivery. Poll for completion before stopping
    // only our own peer; count the actual requests, not an elapsed-time approximation.
    let until = Instant::now() + Duration::from_secs(5);
    let audit = loop {
        let text = std::fs::read_to_string(&audit_path).unwrap();
        if text
            .lines()
            .filter(|l| l.contains("\"event\":\"request_end\""))
            .count()
            >= calls + 2
        {
            break text;
        }
        assert!(Instant::now() < until, "missing peer audit");
        std::thread::sleep(Duration::from_millis(10));
    };
    let requests: Vec<_> = audit
        .lines()
        .filter(|l| l.contains("\"event\":\"request_end\""))
        .collect();
    assert_eq!(
        requests.len(),
        calls + 2,
        "Core must not retry rate_limited inline"
    );
    assert_eq!(
        requests
            .iter()
            .filter(|l| l.contains("\"route\":\"vault_get\""))
            .count(),
        calls + 1
    );
    assert!(requests.iter().any(|l| l.contains("pre_entry_denied")));
    eprintln!(
        "FFI configure: RateLimited(Some(1s)); recovery=NotFound; configure_calls={}; wire_requests={}; inline_retries=0",
        calls + 1,
        requests.len()
    );
    for line in requests {
        eprintln!("{line}");
    }
}

#[test]
fn configure_rejects_missing_invalid_hints_and_read_upload_busy() {
    for (code, headers, expected) in [
        ("rate_limited", "", "missing Retry-After"),
        (
            "rate_limited",
            "Retry-After: abc\r\n",
            "invalid Retry-After",
        ),
        ("rate_limited", "Retry-After: -1\r\n", "invalid Retry-After"),
        (
            "rate_limited",
            "Retry-After: Wed, 21 Oct 2015 07:28:00 GMT\r\n",
            "invalid Retry-After",
        ),
        (
            "rate_limited",
            "Retry-After: 1\r\nRetry-After: 2\r\n",
            "duplicate Retry-After",
        ),
        (
            "upload_busy",
            "Retry-After: 1\r\n",
            "unexpected HTTP error code",
        ),
        (
            "unauthorized",
            "Retry-After: 1\r\n",
            "unexpected HTTP error code",
        ),
        ("rate_limited", "Retry-After: 0\r\n", "zero"),
        ("rate_limited", "Retry-After: 999999\r\n", "capped"),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let count = Arc::new(AtomicUsize::new(0));
        let worker_stop = stop.clone();
        let worker_count = count.clone();
        let peer = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(15);
            while !worker_stop.load(Ordering::SeqCst) && Instant::now() < deadline {
                let Ok((mut conn, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                };
                // Darwin inherits O_NONBLOCK from the listener on accepted sockets.
                conn.set_nonblocking(false).unwrap();
                conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") {
                    conn.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                    assert!(request.len() < 16384);
                }
                assert!(request.starts_with(b"GET /v1/vault "));
                worker_count.fetch_add(1, Ordering::SeqCst);
                let body = format!(r#"{{"error":{{"code":"{code}","message":"fixture"}}}}"#);
                write!(conn, "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}", body.len()).unwrap();
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let result = vault(&dir).configure(
            url,
            ssync_testserver::TEST_TOKEN.into(),
            "hint-contract".into(),
        );
        stop.store(true, Ordering::SeqCst);
        peer.join().unwrap();
        assert_eq!(
            count.load(Ordering::SeqCst),
            1,
            "{expected}: no inline retry"
        );
        match expected {
            "zero" => assert_eq!(
                result,
                Err(SsyncError::RateLimited {
                    retry_after: Some(Duration::ZERO)
                })
            ),
            "capped" => assert_eq!(
                result,
                Err(SsyncError::RateLimited {
                    retry_after: Some(Duration::from_secs(3600))
                })
            ),
            reason => assert!(
                matches!(&result, Err(SsyncError::Protocol(s)) if s.contains(reason)),
                "{reason}: {result:?}"
            ),
        }
        eprintln!("synthetic configure: {expected}: {result:?}; requests=1");
    }
}
