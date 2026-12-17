use ssync_net::{
    CallKind, HttpRemote, MemoryRemote, PutOutcome, Remote, RemoteError, RemoteResult, RetryRemote,
};
use ssync_testserver::{Disconnect, TEST_TOKEN, TestServer};
use std::{
    thread,
    time::{Duration, Instant},
};

#[test]
fn default_server_closes_a_silent_connection() {
    use std::{io::Read, net::TcpStream};
    let server = TestServer::start().unwrap();
    let mut socket = TcpStream::connect(server.url().strip_prefix("http://").unwrap()).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(45)))
        .unwrap();
    let mut buf = Vec::new();
    socket.read_to_end(&mut buf).unwrap();
    assert!(buf.is_empty() || buf.starts_with(b"HTTP/1.1 408"));
}

#[test]
fn stalled_upload_body_expires_before_dispatch() {
    use std::{
        io::{Read, Write},
        net::TcpStream,
    };
    let server = TestServer::with_idle_limit(Duration::from_millis(250)).unwrap();
    let host = server.url().strip_prefix("http://").unwrap();
    let mut socket = TcpStream::connect(host).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(socket, "PUT /v1/vault HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {TEST_TOKEN}\r\nIf-None-Match: *\r\nContent-Length: 2\r\n\r\na").unwrap();
    let mut buf = Vec::new();
    socket.read_to_end(&mut buf).unwrap();
    assert_eq!(server.store().call_count(CallKind::CreateVault), 0);
}

#[test]
fn shutdown_answers_dispatched_long_poll_with_current_head() {
    let server = TestServer::start().unwrap();
    let client = HttpRemote::new(server.url(), TEST_TOKEN).unwrap();
    client.create_vault(b"h").unwrap();
    client.append_log(&[1; 16], b"record", None).unwrap();
    let waiter = thread::spawn(move || client.wait_log(1, 60));
    let deadline = Instant::now() + Duration::from_secs(10);
    while server.store().call_count(CallKind::WaitLog) == 0 {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    let start = Instant::now();
    drop(server);
    assert_eq!(waiter.join().unwrap(), Ok(1));
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "waiter outlived teardown"
    );
}

#[test]
fn consumed_puts_stay_pooled_but_an_early_reply_half_closes_before_linger() {
    use std::{
        io::{Read, Write},
        net::TcpStream,
        sync::mpsc,
    };
    let server = TestServer::start().unwrap();
    let client = HttpRemote::new(server.url(), TEST_TOKEN).unwrap();
    client.create_vault(b"h").unwrap();
    client
        .put_blob(blake3::hash(b"b").as_bytes(), b"b")
        .unwrap();
    assert_eq!(client.log_head(), Ok(0));
    assert_eq!(server.accepted_connections(), 1);

    let host = server.url().strip_prefix("http://").unwrap();
    let mut peer = TcpStream::connect(host).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    // No credential and no client FIN. The client can see the entire refusal
    // *and EOF* before sending the rest of the upload or closing its socket.
    write!(
        peer,
        "PUT /v1/vault HTTP/1.1\r\nHost: {host}\r\nIf-None-Match: *\r\nContent-Length: 1\r\n\r\n"
    )
    .unwrap();
    let mut reply = String::new();
    peer.read_to_string(&mut reply).unwrap();
    let (head, _) = reply.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 401 "));
    assert!(
        head.lines()
            .any(|l| l.eq_ignore_ascii_case("connection: close"))
    );

    let (done, rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        drop(server);
        done.send(())
    });
    let shutdown = rx.recv_timeout(Duration::from_secs(10));
    drop(peer);
    worker.join().unwrap().unwrap();
    shutdown.expect("server waited for lingering client at shutdown");
}

#[test]
fn client_expires_an_otherwise_healthy_idle_socket() {
    let server = TestServer::without_idle_limit().unwrap();
    let idle = Duration::from_millis(50);
    let client = HttpRemote::with_idle_limit(
        server.url(),
        TEST_TOKEN,
        Duration::from_secs(10),
        Duration::from_secs(75),
        idle,
    )
    .unwrap();
    client.log_head().unwrap();
    assert_eq!(server.accepted_connections(), 1);
    thread::sleep(idle); // Age starts no later than the return from log_head.
    client.log_head().unwrap();
    assert_eq!(server.accepted_connections(), 2);
}

#[test]
fn long_poll_is_in_use_not_idle_then_expires_normally() {
    let idle = Duration::from_millis(50);
    let server = TestServer::with_idle_limit(Duration::from_millis(500)).unwrap();
    let client = HttpRemote::with_idle_limit(
        server.url(),
        TEST_TOKEN,
        Duration::from_secs(10),
        Duration::from_secs(75),
        idle,
    )
    .unwrap();
    let start = Instant::now();
    assert_eq!(client.wait_log(0, 1), Ok(0));
    assert!(start.elapsed() >= Duration::from_secs(1));
    assert_eq!(server.accepted_connections(), 1);
    thread::sleep(idle);
    assert_eq!(client.log_head(), Ok(0));
    assert_eq!(server.accepted_connections(), 2);
}

const OPERATIONS: [CallKind; 9] = [
    CallKind::PutBlob,
    CallKind::GetBlob,
    CallKind::HasBlob,
    CallKind::AppendLog,
    CallKind::ReadLog,
    CallKind::WaitLog,
    CallKind::GetVault,
    CallKind::ReplaceVault,
    CallKind::CreateVault,
];

fn seed(store: &MemoryRemote, kind: CallKind) {
    if kind != CallKind::CreateVault {
        store.create_vault(b"old").unwrap();
    }
    if matches!(kind, CallKind::GetBlob | CallKind::HasBlob) {
        store
            .put_blob(blake3::hash(b"blob").as_bytes(), b"blob")
            .unwrap();
    }
    if matches!(kind, CallKind::WaitLog | CallKind::ReadLog) {
        store.append_log(&[1; 16], b"record", None).unwrap();
    }
}

fn call(client: &dyn Remote, kind: CallKind, replayed: bool) -> RemoteResult<()> {
    let hash = blake3::hash(b"blob");
    let id = hash.as_bytes();
    match kind {
        CallKind::PutBlob => assert_eq!(
            client.put_blob(id, b"blob")?,
            if replayed {
                PutOutcome::AlreadyPresent
            } else {
                PutOutcome::Created
            }
        ),
        CallKind::GetBlob => assert_eq!(client.get_blob(id)?, b"blob"),
        CallKind::HasBlob => assert!(client.has_blob(id)?),
        CallKind::AppendLog => assert_eq!(client.append_log(&[1; 16], b"record", Some(0))?, 1),
        CallKind::ReadLog => {
            let p = client.read_log(0, 1, 100)?;
            assert_eq!(p.head_seq, 1);
            assert_eq!(p.entries[0].payload, b"record");
        }
        CallKind::WaitLog => assert_eq!(client.wait_log(0, 0)?, 1),
        CallKind::GetVault => assert_eq!(client.get_vault()?.unwrap().bytes, b"old"),
        CallKind::CreateVault => client.create_vault(b"new")?,
        CallKind::ReplaceVault => client.replace_vault(b"new", &blake3::hash(b"old").to_hex())?,
        _ => panic!("unexpected operation: {kind:?}"),
    }
    Ok(())
}

// On Darwin close(2) returning on the server thread need not mean the local
// TCP stack has delivered the FIN to the pooled client's descriptor yet. Check
// only this process and the fixture's ephemeral port, never other processes.
#[cfg(target_os = "macos")]
fn client_observed_close(server: &TestServer) -> bool {
    let addr = server.url().strip_prefix("http://").unwrap();
    let out = std::process::Command::new("/usr/sbin/lsof")
        .args(["-nP", "-a", "-p", &std::process::id().to_string()])
        .args([&format!("-iTCP@{addr}"), "-F", "nT"])
        .output()
        .unwrap();
    // The server's listener must still be open, even if the pool has already
    // discarded its connection. Do not mistake a tool error for that event.
    assert!(out.status.success());
    let fields = std::str::from_utf8(&out.stdout).unwrap();
    assert!(fields.lines().any(|v| v == "TST=LISTEN"));
    let arrow = format!("->{addr}");
    let mut client = false;
    for field in fields.lines() {
        if field.starts_with('n') {
            client = field.ends_with(&arrow);
        } else if client && let Some(state) = field.strip_prefix("TST=") {
            return state == "CLOSE_WAIT";
        }
    }
    true
}

#[test]
fn draining_the_idle_fixture_clock_does_not_expire_a_new_connection() {
    use std::{
        io::{Read, Write},
        net::TcpStream,
    };
    let short = Duration::from_millis(30);
    let server = TestServer::with_first_keep_alive_limit(short).unwrap();
    let host = server.url().strip_prefix("http://").unwrap();
    let request = format!("GET /v1/health HTTP/1.1\r\nHost: {host}\r\n\r\n");
    let mut first = TcpStream::connect(host).unwrap();
    first
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    first.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    first.read_to_string(&mut response).unwrap(); // actual idle EOF
    assert!(response.starts_with("HTTP/1.1 200 "));
    let mut second = TcpStream::connect(host).unwrap();
    second
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while server.accepted_connections() != 2 {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    // Deliberately delay the *client*, rather than racing to write the first
    // request within the accelerated keep-alive budget of another connection.
    thread::sleep(short * 4);
    write!(
        second,
        "GET /v1/health HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    response.clear();
    second.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200 "));
}

#[test]
fn peer_closed_while_idle_all_calls_reconnect_before_send() {
    for kind in OPERATIONS {
        let server = TestServer::with_first_keep_alive_limit(Duration::from_millis(30)).unwrap();
        seed(server.store(), kind);
        let client = HttpRemote::new(server.url(), TEST_TOKEN).unwrap(); // No RetryRemote.
        client.log_head().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while server.idle_closes() == 0 {
            assert!(
                Instant::now() < deadline,
                "server did not close idle socket"
            );
            thread::sleep(Duration::from_millis(1));
        }
        #[cfg(target_os = "macos")]
        while !client_observed_close(&server) {
            assert!(Instant::now() < deadline, "FIN not delivered to client");
            thread::yield_now();
        }
        assert!(
            Instant::now() < deadline,
            "must not test client pool expiry"
        );
        let before = server.store().call_count(kind);
        call(&client, kind, false).unwrap_or_else(|e| {
            panic!(
                "{kind:?}: {e}; {} accepts, {} idle closes, {} operation dispatches",
                server.accepted_connections(),
                server.idle_closes(),
                server.store().call_count(kind) - before,
            )
        });
        assert_eq!(server.accepted_connections(), 2, "{kind:?}");
        assert_eq!(server.store().call_count(kind) - before, 1, "{kind:?}");
    }
}

#[test]
fn disconnect_during_request_replays_only_reconcilable_calls() {
    for point in [Disconnect::BeforeDispatch, Disconnect::AfterDispatch] {
        let executed = point == Disconnect::AfterDispatch;
        for kind in OPERATIONS {
            let server = TestServer::start().unwrap();
            seed(server.store(), kind);
            let http = HttpRemote::new(server.url(), TEST_TOKEN).unwrap();
            http.log_head().unwrap(); // Put a live connection in the pool.
            let c = RetryRemote::with_policy(http, 1, Duration::ZERO, Duration::ZERO);
            let before = server.store().call_count(kind);
            server.disconnect_once(point);
            let outcome = call(&c, kind, executed);
            if matches!(kind, CallKind::ReplaceVault | CallKind::CreateVault) {
                // The client cannot tell these disconnects apart. Don't turn a
                // lost success into a 412; let the caller read back the header.
                assert!(
                    matches!(outcome, Err(RemoteError::Network(_))),
                    "{kind:?}: {outcome:?}"
                );
                assert_eq!(server.accepted_connections(), 1, "{kind:?}");
                assert_eq!(
                    server.store().call_count(kind) - before,
                    usize::from(executed)
                );
                let header = c.get_vault().unwrap();
                if executed {
                    assert_eq!(header.unwrap().bytes, b"new");
                } else if kind == CallKind::ReplaceVault {
                    assert_eq!(header.unwrap().bytes, b"old");
                } else {
                    assert!(header.is_none());
                }
            } else {
                outcome.unwrap();
                assert_eq!(server.accepted_connections(), 2, "{kind:?}");
                assert_eq!(
                    server.store().call_count(kind) - before,
                    usize::from(executed) + 1
                );
                if kind == CallKind::AppendLog {
                    assert_eq!(server.store().log_head(), Ok(1));
                }
            }
        }
    }
}
