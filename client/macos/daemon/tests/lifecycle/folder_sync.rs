use super::*;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;
use std::time::Instant;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct RemoteCounts {
    blob_puts: usize,
    batch_reqs: usize,
    log_appends: usize,
}

/// Independent HTTP request-counting proxy in front of `TestServer` / `Gate`.
/// Counts every incoming blob PUT, batch, and log append request line
/// (including rejected attempts) before forwarding upstream.
struct RequestCounter {
    url: String,
    blob_puts: Arc<AtomicUsize>,
    batch_reqs: Arc<AtomicUsize>,
    log_appends: Arc<AtomicUsize>,
    closing: Arc<AtomicBool>,
}

impl RequestCounter {
    fn start(upstream_url: &str) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let upstream: std::net::SocketAddr =
            upstream_url.trim_start_matches("http://").parse().unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let blob_puts = Arc::new(AtomicUsize::new(0));
        let batch_reqs = Arc::new(AtomicUsize::new(0));
        let log_appends = Arc::new(AtomicUsize::new(0));
        let closing = Arc::new(AtomicBool::new(false));
        let (bp, br, la, done) = (
            blob_puts.clone(),
            batch_reqs.clone(),
            log_appends.clone(),
            closing.clone(),
        );
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                if done.load(Ordering::Acquire) {
                    break;
                }
                let (bp, br, la) = (bp.clone(), br.clone(), la.clone());
                std::thread::spawn(move || {
                    let Ok(mut up) = std::net::TcpStream::connect(upstream) else {
                        return;
                    };
                    let Ok(mut client_read) = conn.try_clone() else {
                        return;
                    };
                    let Ok(mut up_read) = up.try_clone() else {
                        return;
                    };
                    let mut client_write = conn;
                    let t = std::thread::spawn(move || {
                        let _ = std::io::copy(&mut up_read, &mut client_write);
                    });
                    let mut reader = BufReader::new(&mut client_read);
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_ok() && !line.is_empty() {
                        let mut parts = line.split_whitespace();
                        let method = parts.next().unwrap_or("");
                        let path = parts.next().unwrap_or("");
                        if method == "PUT" && path.contains("/blobs/") {
                            bp.fetch_add(1, Ordering::SeqCst);
                        } else if method == "POST" && path.contains("/blobs/batch") {
                            br.fetch_add(1, Ordering::SeqCst);
                        } else if method == "POST" && path.contains("/log") {
                            la.fetch_add(1, Ordering::SeqCst);
                        }
                        let _ = up.write_all(line.as_bytes());
                        let _ = std::io::copy(&mut reader, &mut up);
                    }
                    let _ = t.join();
                });
            }
        });
        Self {
            url,
            blob_puts,
            batch_reqs,
            log_appends,
            closing,
        }
    }

    fn snapshot(&self) -> RemoteCounts {
        RemoteCounts {
            blob_puts: self.blob_puts.load(Ordering::SeqCst),
            batch_reqs: self.batch_reqs.load(Ordering::SeqCst),
            log_appends: self.log_appends.load(Ordering::SeqCst),
        }
    }
}

impl Drop for RequestCounter {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(self.url.trim_start_matches("http://"));
    }
}

/// File names published to the server log by folder sync records, decrypted
/// with the vault password. This observes the shipping effect (records the
/// server actually committed), not daemon RPC acceptance.
fn synced_names(server: &TestServer) -> Vec<String> {
    use ssync_net::Remote as _;
    let store = server.store();
    let net_header = store.get_vault().unwrap().unwrap();
    let header = ssync_format::VaultHeader::from_json(&net_header.bytes).unwrap();
    let key = header
        .open_with_password("secure-test-password")
        .unwrap()
        .log_key();
    let mut names = Vec::new();
    for entry in store.read_log(0, 4096, 64 << 20).unwrap().entries {
        let record =
            ssync_format::open_record(&key, header.vault_id(), &entry.record_id, &entry.payload)
                .unwrap();
        for op in record.ops {
            if let Some(ssync_format::record::op::Kind::Put(put)) = op.kind {
                names.push(put.name.clone());
            }
        }
    }
    names
}

/// Deterministic barrier: poll the server log until `name` is observed.
fn wait_for_sync(server: &TestServer, name: &str, limit: Duration) {
    let start = Instant::now();
    loop {
        let names = synced_names(server);
        if names.iter().any(|n| n == name) {
            return;
        }
        assert!(
            start.elapsed() < limit,
            "{name} did not reach the server within {limit:?}: {names:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn folder_sync_observed_lifecycle_through_daemon() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let gate = Gate::start(&server);
    let mut c = Client::open(&tmp.path().join("state"));
    let mut setup = config(&server);
    setup["url"] = json!(gate.url);
    let password = setup["password"].clone();
    c.call("init_vault", setup);

    // Admission refusal: an unenrollable root is surfaced, never accepted.
    let missing = tmp.path().join("missing-root");
    assert_eq!(
        c.request(
            "folder_sync_start",
            json!({"root": missing, "remote_id": "0".repeat(32)}),
        )["ok"],
        json!(false)
    );

    // Bootstrap: start must produce a worker whose first pass is observed on
    // the server. The barrier is the committed record, not a sleep or the RPC.
    let sync_root = tmp.path().join("sync_root");
    fs::create_dir_all(&sync_root).unwrap();
    fs::write(sync_root.join("initial.txt"), b"initial").unwrap();
    c.call(
        "folder_sync_start",
        json!({"root": sync_root, "remote_id": "0".repeat(32)}),
    );
    wait_for_sync(&server, "initial.txt", Duration::from_secs(30));

    // A real filesystem event after bootstrap produces another observed pass.
    fs::write(sync_root.join("event.txt"), b"event").unwrap();
    wait_for_sync(&server, "event.txt", Duration::from_secs(30));

    // Healthy replacement with a fresh token: reconfiguring a live worker must
    // produce a worker that actually syncs, not one reporting success while
    // every pass is cancelled by a retired, permanently-stopped state.
    let sync_root_b = tmp.path().join("sync_root_b");
    fs::create_dir_all(&sync_root_b).unwrap();
    fs::write(sync_root_b.join("b_before.txt"), b"b").unwrap();
    c.call(
        "folder_sync_start",
        json!({"root": sync_root_b, "remote_id": "0".repeat(32)}),
    );
    wait_for_sync(&server, "b_before.txt", Duration::from_secs(30));

    // In-flight stop through the shipping daemon: hold a blob write so the
    // pass is mid-publication, then lock. The lock must not block on the
    // worker (nonblocking request_stop under the session lock), and the armed
    // append of the retired pass may commit later (narrow transport guarantee).
    gate.drain_hits();
    gate.hold();
    let big = vec![7u8; 2 << 20];
    fs::write(sync_root_b.join("big.bin"), &big).unwrap();
    gate.wait_hit(10);
    let lock = c.send("lock", json!({}));
    let stop_started = Instant::now();
    assert_eq!(c.reply_to(lock)["ok"], json!(true));
    assert!(
        stop_started.elapsed() < Duration::from_secs(5),
        "lock with an in-flight folder sync pass blocked on the worker"
    );
    gate.release();
    assert_eq!(c.call("status", json!({}))["vault_state"], json!("locked"));

    // Unlock must converge without duplicates: the retired pass's armed commit
    // either landed (skip) or not (sync once) - exactly one Put per name.
    c.call("unlock_password", json!({"password": password}));
    wait_for_sync(&server, "big.bin", Duration::from_secs(30));
    let mut counts: HashMap<String, u32> = HashMap::new();
    for name in synced_names(&server) {
        *counts.entry(name).or_insert(0) += 1;
    }
    for name in ["initial.txt", "event.txt", "b_before.txt", "big.bin"] {
        assert_eq!(
            counts.get(name),
            Some(&1),
            "expected exactly one commit of {name}: {counts:?}"
        );
    }

    // Bounded live-idle stop with real handshake: drain buffered events, write
    // a probe file, wait for its committed record and the current worker's
    // pass-correlated `folder_sync_idle` event (`pass >= 1`), then lock.
    let _ = c.call("status", json!({}));
    c.events.clear();
    let sync_root_b_canon = fs::canonicalize(&sync_root_b)
        .unwrap()
        .display()
        .to_string();
    fs::write(sync_root_b.join("idle_probe.txt"), b"idle").unwrap();
    wait_for_sync(&server, "idle_probe.txt", Duration::from_secs(30));
    let idle_wait = Instant::now();
    loop {
        if c.events.iter().any(|e| {
            e["event"] == "folder_sync_idle"
                && e["data"]["root"] == sync_root_b_canon
                && e["data"]["pass"].as_u64().is_some_and(|p| p >= 1)
        }) {
            break;
        }
        assert!(
            idle_wait.elapsed() < Duration::from_secs(10),
            "worker did not emit folder_sync_idle after idle_probe.txt: {:?}",
            c.events
        );
        let _ = c.call("status", json!({}));
        std::thread::sleep(Duration::from_millis(20));
    }
    let idle_lock = Instant::now();
    c.call("lock", json!({}));
    assert!(
        idle_lock.elapsed() < Duration::from_secs(2),
        "idle lock blocked"
    );
    assert_eq!(c.call("status", json!({}))["vault_state"], json!("locked"));
    c.call("unlock_password", json!({"password": password}));
    // Exercise actual daemon unlock -> lock -> unlock on the same root.
    c.call("lock", json!({}));
    assert_eq!(c.call("status", json!({}))["vault_state"], json!("locked"));
    c.call("unlock_password", json!({"password": password}));

    // Forced stale completion of an actual in-flight pass after replacement
    // through the daemon: hold a blob PUT in-flight, replace the worker with a
    // new root, then release the held blob PUT and verify the replacement syncs.
    let sync_root_c = tmp.path().join("sync_root_c");
    fs::create_dir_all(&sync_root_c).unwrap();
    c.call(
        "folder_sync_start",
        json!({"root": sync_root_c, "remote_id": "0".repeat(32)}),
    );
    gate.drain_hits();
    while gate.blob_replies.try_recv().is_ok() {}
    gate.hold();
    fs::write(sync_root_c.join("stale_inflight.txt"), b"stale").unwrap();
    let hit = gate.wait_for_hit(30);
    assert!(
        matches!(hit, GateHit::BlobWrite),
        "expected held blob write for stale_inflight.txt"
    );
    let sync_root_d = tmp.path().join("sync_root_d");
    fs::create_dir_all(&sync_root_d).unwrap();
    c.call(
        "folder_sync_start",
        json!({"root": sync_root_d, "remote_id": "0".repeat(32)}),
    );
    gate.release();
    let stale_status = gate
        .blob_replies
        .recv_timeout(Duration::from_secs(10))
        .expect("held stale blob request did not complete after release");
    assert!(
        matches!(stale_status, 200 | 201),
        "unexpected stale blob status: {stale_status}"
    );
    fs::write(sync_root_d.join("d_after.txt"), b"d_after").unwrap();
    wait_for_sync(&server, "d_after.txt", Duration::from_secs(30));
    assert!(
        !synced_names(&server)
            .iter()
            .any(|n| n == "stale_inflight.txt"),
        "stale in-flight pass published after replacement"
    );

    c.call("shutdown", json!({}));
    c.eof();
}

#[test]
fn folder_sync_idle_payload_batch_counter_positive_control() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    let setup = config(&server);
    let password = setup["password"].clone();
    c.call("init_vault", setup);
    c.call("unlock_password", json!({"password": password}));

    let sync_root = tmp.path().join("sync_root_idle_counter");
    fs::create_dir_all(&sync_root).unwrap();
    let sync_root_canon = fs::canonicalize(&sync_root).unwrap().display().to_string();

    c.events.clear();
    c.call(
        "folder_sync_start",
        json!({"root": sync_root, "remote_id": "0".repeat(32)}),
    );

    let wait_idle_min_pass = |c: &mut Client, min_pass: u64| -> u64 {
        let start = Instant::now();
        loop {
            if let Some(pass) = c.events.iter().find_map(|e| {
                if e["event"] == "folder_sync_idle" && e["data"]["root"] == sync_root_canon {
                    e["data"]["pass"].as_u64().filter(|&p| p >= min_pass)
                } else {
                    None
                }
            }) {
                return pass;
            }
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "timed out waiting for folder_sync_idle with pass >= {min_pass}: {:?}",
                c.events
            );
            let _ = c.call("status", json!({}));
            std::thread::sleep(Duration::from_millis(50));
        }
    };

    let pass_0 = wait_idle_min_pass(&mut c, 0);
    assert_eq!(pass_0, 0, "expected initial folder_sync_idle pass == 0");

    c.events.clear();
    fs::write(sync_root.join("batch_one.txt"), b"batch_one").unwrap();
    wait_for_sync(&server, "batch_one.txt", Duration::from_secs(30));
    let pass_1 = wait_idle_min_pass(&mut c, 1);
    assert!(
        pass_1 >= 1,
        "expected pass >= 1 after first batch, got {pass_1}"
    );

    c.events.clear();
    fs::write(sync_root.join("batch_two.txt"), b"batch_two").unwrap();
    wait_for_sync(&server, "batch_two.txt", Duration::from_secs(30));
    let pass_2 = wait_idle_min_pass(&mut c, pass_1 + 1);
    assert!(
        pass_2 >= 2 && pass_2 > pass_1,
        "expected pass >= 2 and > {pass_1} after second batch, got {pass_2}"
    );

    c.call("shutdown", json!({}));
    c.eof();
}

#[test]
fn request_counter_single_batch_positive_control() {
    run_request_counter_single_batch(false);
}

#[test]
fn request_counter_single_batch_delayed_request_positive_control() {
    run_request_counter_single_batch(true);
}

fn run_request_counter_single_batch(delay_request: bool) {
    use std::io::ErrorKind;
    use std::net::{TcpListener, TcpStream};

    let limit = Duration::from_secs(5);
    let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
    upstream.set_nonblocking(true).unwrap();
    let counter = RequestCounter::start(&format!("http://{}", upstream.local_addr().unwrap()));
    let baseline = counter.snapshot();
    assert_eq!(
        baseline,
        RemoteCounts::default(),
        "baseline should be all zeros"
    );

    let mut stream = TcpStream::connect_timeout(
        &counter.url.trim_start_matches("http://").parse().unwrap(),
        limit,
    )
    .unwrap();
    stream.set_write_timeout(Some(limit)).unwrap();

    let deadline = Instant::now() + limit;
    let (mut conn, _) = loop {
        match upstream.accept() {
            Ok(accepted) => break accepted,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                assert!(
                    Instant::now() < deadline,
                    "counter did not connect upstream"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("upstream accept: {e}"),
        }
    };
    conn.set_nonblocking(false).unwrap();
    conn.set_read_timeout(Some(limit)).unwrap();
    conn.set_write_timeout(Some(limit)).unwrap();
    let stub = std::thread::spawn(move || {
        let mut reader = BufReader::new(&mut conn);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, "POST /v1/blobs/batch HTTP/1.1\r\n");
        loop {
            line.clear();
            assert_ne!(
                reader.read_line(&mut line).unwrap(),
                0,
                "EOF before headers ended"
            );
            if line == "\r\n" {
                break;
            }
        }
        conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
    });

    let assert_no_reply = |stream: &TcpStream, phase| {
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let result = stream.peek(&mut [0]);
        assert!(
            matches!(&result, Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)),
            "expected no response or EOF {phase}, got {result:?}"
        );
    };
    if delay_request {
        assert_no_reply(&stream, "before sending the request");
        assert_eq!(counter.snapshot(), baseline);
        stream
            .write_all(b"POST /v1/blobs/batch HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n")
            .unwrap();
        assert_no_reply(&stream, "before sending the header terminator");
        stream.write_all(b"\r\n").unwrap();
    } else {
        stream
            .write_all(
                b"POST /v1/blobs/batch HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n",
            )
            .unwrap();
    }

    stream.set_read_timeout(Some(limit)).unwrap();
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    assert_ne!(
        reader.read_line(&mut status_line).unwrap(),
        0,
        "EOF before HTTP status"
    );
    assert!(
        status_line.ends_with("\r\n"),
        "incomplete status: {status_line:?}"
    );
    let mut status_parts = status_line.split_whitespace();
    assert_eq!(status_parts.next(), Some("HTTP/1.1"));
    let status = status_parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .expect("invalid HTTP status code");
    assert_eq!(status, 200, "unexpected HTTP status: {status_line:?}");
    stub.join().unwrap();

    let after = counter.snapshot();
    assert_eq!(
        after.batch_reqs,
        baseline.batch_reqs + 1,
        "expected exactly +1 batch request"
    );
    assert_eq!(
        after.blob_puts, baseline.blob_puts,
        "PUT counter should be unchanged"
    );
    assert_eq!(
        after.log_appends, baseline.log_appends,
        "log append counter should be unchanged"
    );

    eprintln!(
        "request counter: uri=/v1/blobs/batch delay_request={delay_request} status={status} \
         counts_before={baseline:?} counts_after={after:?}"
    );
}

#[test]
fn folder_sync_refuses_replaced_root_and_unsafe_startup() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let gate = Gate::start(&server);
    let counter = RequestCounter::start(&gate.url);
    let mut c = Client::open(&tmp.path().join("state"));
    let mut setup = config(&server);
    setup["url"] = json!(counter.url);
    let password = setup["password"].clone();
    c.call("init_vault", setup);

    // Typed refusal before worker startup: missing path and symlink are rejected.
    let missing = tmp.path().join("missing-root");
    let missing_reply = c.request(
        "folder_sync_start",
        json!({"root": missing, "remote_id": "0".repeat(32)}),
    );
    assert_eq!(missing_reply["ok"], json!(false));
    assert!(
        missing_reply["error"]["code"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "expected typed error for missing root: {missing_reply:?}"
    );

    let real_target = tmp.path().join("real_target");
    fs::create_dir_all(&real_target).unwrap();
    let symlink_root = tmp.path().join("symlink_root");
    std::os::unix::fs::symlink(&real_target, &symlink_root).unwrap();
    let symlink_reply = c.request(
        "folder_sync_start",
        json!({"root": symlink_root, "remote_id": "0".repeat(32)}),
    );
    assert_eq!(symlink_reply["ok"], json!(false));
    assert!(
        symlink_reply["error"]["code"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "expected typed error for symlink root: {symlink_reply:?}"
    );

    // Enroll a valid root and wait for its baseline commit.
    let sync_root = tmp.path().join("sync_root");
    fs::create_dir_all(&sync_root).unwrap();
    fs::write(sync_root.join("initial.txt"), b"initial").unwrap();
    c.call(
        "folder_sync_start",
        json!({"root": sync_root, "remote_id": "0".repeat(32)}),
    );
    wait_for_sync(&server, "initial.txt", Duration::from_secs(30));

    // Positive control: verify independent request counters observe valid sync.
    use ssync_net::Remote as _;
    let baseline_entries = server
        .store()
        .read_log(0, 4096, 64 << 20)
        .unwrap()
        .entries
        .len();
    let baseline_names = synced_names(&server);
    assert_eq!(baseline_names, vec!["initial.txt".to_string()]);
    let baseline_counts = counter.snapshot();
    assert!(
        baseline_counts.blob_puts >= 1 && baseline_counts.log_appends >= 1,
        "positive control failed: counters did not observe initial sync: {baseline_counts:?}"
    );

    // Replace the enrolled directory: pass admission must refuse, and
    // unlock must NOT re-enroll the replaced root.
    let moved = tmp.path().join("sync_root_moved");
    fs::rename(&sync_root, &moved).unwrap();
    fs::create_dir_all(&sync_root).unwrap();
    fs::write(sync_root.join("impostor.txt"), b"impostor").unwrap();

    let refusal = Instant::now();
    while refusal.elapsed() < Duration::from_secs(4) {
        assert_eq!(
            server
                .store()
                .read_log(0, 4096, 64 << 20)
                .unwrap()
                .entries
                .len(),
            baseline_entries,
            "unexpected remote append after root replacement"
        );
        assert!(
            !synced_names(&server).iter().any(|n| n == "impostor.txt"),
            "worker published for a replaced root"
        );
        std::thread::sleep(Duration::from_millis(200));
    }

    // Lock + unlock must fail closed and NOT re-enroll the replaced root.
    c.call("lock", json!({}));
    c.call("unlock_password", json!({"password": password}));
    let after_unlock = Instant::now();
    while after_unlock.elapsed() < Duration::from_secs(3) {
        assert_eq!(
            server
                .store()
                .read_log(0, 4096, 64 << 20)
                .unwrap()
                .entries
                .len(),
            baseline_entries,
            "unlock re-enrolled replaced root and appended to remote"
        );
        assert!(
            !synced_names(&server).iter().any(|n| n == "impostor.txt"),
            "unlock published for a replaced root"
        );
        std::thread::sleep(Duration::from_millis(200));
    }

    // Explicit same-path reconfigure/start must also refuse the substituted root
    // with the exact documented typed error and never silently adopt it.
    let same_path_reply = c.request(
        "folder_sync_start",
        json!({"root": sync_root, "remote_id": "0".repeat(32)}),
    );
    assert_eq!(same_path_reply["ok"], json!(false));
    assert_eq!(
        same_path_reply["error"]["code"],
        json!("folder_sync_root_replaced"),
        "expected exact folder_sync_root_replaced error: {same_path_reply:?}"
    );

    // Alias paths (`.`, `..`, and symlinked ancestor) must also fail closed with the same typed error.
    let dotdot_alias = tmp.path().join("sync_root").join("..").join("sync_root");
    let ancestor_link = tmp.path().join("ancestor_link");
    std::os::unix::fs::symlink(tmp.path(), &ancestor_link).unwrap();
    let ancestor_alias = ancestor_link.join("sync_root");
    for alias in [sync_root.join("."), dotdot_alias, ancestor_alias] {
        let alias_reply = c.request(
            "folder_sync_start",
            json!({"root": alias, "remote_id": "0".repeat(32)}),
        );
        assert_eq!(alias_reply["ok"], json!(false));
        assert_eq!(
            alias_reply["error"]["code"],
            json!("folder_sync_root_replaced"),
            "expected exact folder_sync_root_replaced error for alias path: {alias_reply:?}"
        );
    }

    // Symlink root (bare, trailing slash, and trailing `/.`) must all be refused.
    let symlink_root_trail = tmp.path().join("symlink_root_trail");
    std::os::unix::fs::symlink(&sync_root, &symlink_root_trail).unwrap();
    for sym in [
        symlink_root_trail.to_string_lossy().into_owned(),
        format!("{}/", symlink_root_trail.display()),
        symlink_root_trail.join(".").to_string_lossy().into_owned(),
    ] {
        let sym_reply = c.request(
            "folder_sync_start",
            json!({"root": sym, "remote_id": "0".repeat(32)}),
        );
        assert_eq!(sym_reply["ok"], json!(false), "symlink root bypass: {sym}");
    }

    // Configuring another path and then back to the replaced root must NOT re-enroll it.
    let other_root = tmp.path().join("other_root");
    fs::create_dir_all(&other_root).unwrap();
    c.call(
        "folder_sync_start",
        json!({"root": other_root, "remote_id": "0".repeat(32)}),
    );
    let reenroll_reply = c.request(
        "folder_sync_start",
        json!({"root": sync_root, "remote_id": "0".repeat(32)}),
    );
    assert_eq!(reenroll_reply["ok"], json!(false));
    assert_eq!(
        reenroll_reply["error"]["code"],
        json!("folder_sync_root_replaced"),
        "re-enrolled replaced root via alternate path: {reenroll_reply:?}"
    );

    assert_eq!(
        counter.snapshot(),
        baseline_counts,
        "refused root replacement/unlock/reconfigure issued remote PUT/batch/log requests"
    );
    assert_eq!(
        server
            .store()
            .read_log(0, 4096, 64 << 20)
            .unwrap()
            .entries
            .len(),
        baseline_entries,
        "same-path reconfigure appended to remote for replaced root"
    );
    assert!(
        !synced_names(&server).iter().any(|n| n == "impostor.txt"),
        "same-path reconfigure published for a replaced root"
    );

    c.call("shutdown", json!({}));
    c.eof();
}

#[test]
fn folder_sync_failed_start_preserves_previous_worker_and_enrollment() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    c.call("init_vault", config(&server));

    // Baseline: an active worker on root A.
    let sync_root_a = tmp.path().join("failed_start_root_a");
    fs::create_dir_all(&sync_root_a).unwrap();
    fs::write(sync_root_a.join("a_baseline.txt"), b"a").unwrap();
    c.call(
        "folder_sync_start",
        json!({"root": sync_root_a, "remote_id": "0".repeat(32)}),
    );
    wait_for_sync(&server, "a_baseline.txt", Duration::from_secs(30));

    // A start whose worker cannot open (an invalid remote id passes admission
    // but fails inside FolderSyncEngine::open) must fail without retiring the
    // active worker and without enrolling the failed root.
    let sync_root_b = tmp.path().join("failed_start_root_b");
    fs::create_dir_all(&sync_root_b).unwrap();
    let failed = c.request(
        "folder_sync_start",
        json!({"root": sync_root_b, "remote_id": "not-a-valid-remote-id"}),
    );
    assert_eq!(failed["ok"], json!(false));
    assert_eq!(
        failed["error"]["code"],
        json!("invalid_argument"),
        "expected the refusal to come from worker startup, not admission: {failed:?}"
    );

    // The previous worker must still be active: a fresh write on root A syncs.
    fs::write(sync_root_a.join("a_after_failed_start.txt"), b"a2").unwrap();
    wait_for_sync(&server, "a_after_failed_start.txt", Duration::from_secs(30));

    // The failed start must not be enrolled: a recreated root B with a fresh
    // directory identity starts cleanly (a stale enrollment would refuse with
    // folder_sync_root_replaced).
    let discarded_b = tmp.path().join("failed_start_root_b_discarded");
    fs::rename(&sync_root_b, &discarded_b).unwrap();
    fs::create_dir_all(&sync_root_b).unwrap();
    fs::write(sync_root_b.join("b_fresh.txt"), b"b").unwrap();
    let restart = c.request(
        "folder_sync_start",
        json!({"root": sync_root_b, "remote_id": "0".repeat(32)}),
    );
    assert_eq!(
        restart["ok"],
        json!(true),
        "failed start must not be enrolled: {restart:?}"
    );
    wait_for_sync(&server, "b_fresh.txt", Duration::from_secs(30));

    c.call("shutdown", json!({}));
    c.eof();
}

#[test]
fn folder_sync_reset_clears_enrollment_and_known_roots() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    c.call("init_vault", config(&server));

    // Enroll a worker on root A against the first vault.
    let sync_root = tmp.path().join("reset_root");
    fs::create_dir_all(&sync_root).unwrap();
    fs::write(sync_root.join("pre_reset.txt"), b"pre").unwrap();
    c.call(
        "folder_sync_start",
        json!({"root": sync_root, "remote_id": "0".repeat(32)}),
    );
    wait_for_sync(&server, "pre_reset.txt", Duration::from_secs(30));

    // Reset erases the vault; the folder sync enrollment belongs to it.
    assert_eq!(c.call("reset", json!({}))["reset"], json!(true));

    // A fresh vault on a fresh server: the stale enrollment must not resurrect
    // a worker that would publish the old root's content into the new vault.
    let server2 = TestServer::start().unwrap();
    c.call("init_vault", config(&server2));
    let quiet = Instant::now();
    while quiet.elapsed() < Duration::from_secs(4) {
        let names = synced_names(&server2);
        assert!(
            names.is_empty(),
            "reset kept session.folder_sync: unlocking the new vault resurrected a worker: {names:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    // Known roots must also be cleared: re-creating the root with a fresh
    // directory identity and enrolling it under the new vault must succeed.
    let retired_root = tmp.path().join("reset_root_retired");
    fs::rename(&sync_root, &retired_root).unwrap();
    fs::create_dir_all(&sync_root).unwrap();
    fs::write(sync_root.join("post_reset.txt"), b"post").unwrap();
    let reenroll = c.request(
        "folder_sync_start",
        json!({"root": sync_root, "remote_id": "0".repeat(32)}),
    );
    assert_eq!(
        reenroll["ok"],
        json!(true),
        "reset must clear known_folder_sync_roots: {reenroll:?}"
    );
    wait_for_sync(&server2, "post_reset.txt", Duration::from_secs(30));

    c.call("shutdown", json!({}));
    c.eof();
}

#[test]
fn folder_sync_reset_clears_enrollment_even_when_post_erasure_cleanup_fails() {
    let tmp = tempdir().unwrap();
    let state_dir = tmp.path().join("state");
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&state_dir);
    c.call("init_vault", config(&server));

    // Enroll a worker on root A against the first vault.
    let sync_root = tmp.path().join("reset_err_root");
    fs::create_dir_all(&sync_root).unwrap();
    fs::write(sync_root.join("pre_reset.txt"), b"pre").unwrap();
    c.call(
        "folder_sync_start",
        json!({"root": sync_root, "remote_id": "0".repeat(32)}),
    );
    wait_for_sync(&server, "pre_reset.txt", Duration::from_secs(30));

    // Obstruct post-erasure file cleanup by placing a directory where remove_file expects a file.
    let obstruction = state_dir.join("pending.db-journal");
    fs::create_dir_all(&obstruction).unwrap();
    let failed_reset = c.request("reset", json!({}));
    assert_eq!(
        failed_reset["ok"],
        json!(false),
        "reset must fail when post-erasure cleanup is obstructed: {failed_reset:?}"
    );

    // Remove the obstruction and reinitialize a fresh vault on a fresh server.
    fs::remove_dir(&obstruction).unwrap();
    let server2 = TestServer::start().unwrap();
    c.call("init_vault", config(&server2));
    let quiet = Instant::now();
    while quiet.elapsed() < Duration::from_secs(4) {
        let names = synced_names(&server2);
        assert!(
            names.is_empty(),
            "post-erasure reset failure kept session.folder_sync: {names:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    // Known roots must also have been cleared: re-creating the root with a fresh
    // directory identity and enrolling it under the new vault must succeed.
    let retired_root = tmp.path().join("reset_err_root_retired");
    fs::rename(&sync_root, &retired_root).unwrap();
    fs::create_dir_all(&sync_root).unwrap();
    fs::write(sync_root.join("post_reset.txt"), b"post").unwrap();
    let reenroll = c.request(
        "folder_sync_start",
        json!({"root": sync_root, "remote_id": "0".repeat(32)}),
    );
    assert_eq!(
        reenroll["ok"],
        json!(true),
        "post-erasure reset failure must still clear known_folder_sync_roots: {reenroll:?}"
    );
    wait_for_sync(&server2, "post_reset.txt", Duration::from_secs(30));

    c.call("shutdown", json!({}));
    c.eof();
}

#[test]
fn folder_sync_reset_clears_enrollment_when_vault_reset_fails_after_header_erasure() {
    let tmp = tempdir().unwrap();
    let state_dir = tmp.path().join("state");
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&state_dir);
    c.call("init_vault", config(&server));

    // Enroll a worker on root A against the first vault.
    let sync_root = tmp.path().join("vault_reset_err_root");
    fs::create_dir_all(&sync_root).unwrap();
    fs::write(sync_root.join("pre_reset.txt"), b"pre").unwrap();
    c.call(
        "folder_sync_start",
        json!({"root": sync_root, "remote_id": "0".repeat(32)}),
    );
    wait_for_sync(&server, "pre_reset.txt", Duration::from_secs(30));

    // Obstruct Vault::reset() inside remove_store() after the vault header has been deleted:
    // placing a directory at store.db-journal makes remove_file() fail.
    let obstruction = state_dir.join("store.db-journal");
    fs::create_dir_all(&obstruction).unwrap();
    let failed_reset = c.request("reset", json!({}));
    assert_eq!(
        failed_reset["ok"],
        json!(false),
        "reset must fail when vault.reset() store cleanup is obstructed: {failed_reset:?}"
    );

    // Remove the obstruction and reinitialize a fresh vault on a fresh server.
    fs::remove_dir(&obstruction).unwrap();
    let server2 = TestServer::start().unwrap();
    c.call("init_vault", config(&server2));
    let quiet = Instant::now();
    while quiet.elapsed() < Duration::from_secs(4) {
        let names = synced_names(&server2);
        assert!(
            names.is_empty(),
            "vault.reset() failure after header erasure kept session.folder_sync: {names:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    // Known roots must also have been cleared: re-creating the root with a fresh
    // directory identity and enrolling it under the new vault must succeed.
    let retired_root = tmp.path().join("vault_reset_err_root_retired");
    fs::rename(&sync_root, &retired_root).unwrap();
    fs::create_dir_all(&sync_root).unwrap();
    fs::write(sync_root.join("post_reset.txt"), b"post").unwrap();
    let reenroll = c.request(
        "folder_sync_start",
        json!({"root": sync_root, "remote_id": "0".repeat(32)}),
    );
    assert_eq!(
        reenroll["ok"],
        json!(true),
        "vault.reset() failure after header erasure must still clear known_folder_sync_roots: {reenroll:?}"
    );
    wait_for_sync(&server2, "post_reset.txt", Duration::from_secs(30));

    c.call("shutdown", json!({}));
    c.eof();
}

#[test]
fn folder_sync_reset_preserves_enrollment_when_header_unlink_fails() {
    use std::os::unix::fs::PermissionsExt;

    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }

    struct ModeGuard {
        path: std::path::PathBuf,
        mode: u32,
    }
    impl Drop for ModeGuard {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.mode));
        }
    }

    let tmp = tempdir().unwrap();
    let state_dir = tmp.path().join("state");
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&state_dir);
    let setup = config(&server);
    let password = setup["password"].as_str().unwrap().to_string();
    c.call("init_vault", setup);

    // Enroll a worker on root A against the first vault.
    let sync_root = tmp.path().join("vault_reset_pre_unlink_root");
    fs::create_dir_all(&sync_root).unwrap();
    fs::write(sync_root.join("pre_reset.txt"), b"pre").unwrap();
    c.call(
        "folder_sync_start",
        json!({"root": sync_root, "remote_id": "0".repeat(32)}),
    );
    wait_for_sync(&server, "pre_reset.txt", Duration::from_secs(30));

    // Make state_dir read-only so Vault::reset() fails before unlinking the header.
    let orig_mode = fs::metadata(&state_dir).unwrap().permissions().mode();
    let _mode_guard = ModeGuard {
        path: state_dir.clone(),
        mode: orig_mode,
    };
    fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o555)).unwrap();
    let failed_reset = c.request("reset", json!({}));
    drop(_mode_guard);
    assert_eq!(
        failed_reset["ok"],
        json!(false),
        "reset must fail when header unlink is denied: {failed_reset:?}"
    );

    // Vault must remain configured (locked, not not_configured) when header unlink failed.
    let status = c.call("status", json!({}));
    assert_eq!(
        status["vault_state"],
        json!("locked"),
        "vault must remain configured when reset fails before header unlink: {status:?}"
    );

    // Unlocking the original vault must resume the old worker and keep root identity pinned.
    c.call("unlock_password", json!({"password": password}));
    fs::write(sync_root.join("post_failed_reset.txt"), b"resumed").unwrap();
    wait_for_sync(&server, "post_failed_reset.txt", Duration::from_secs(30));

    // Switch active worker to a second root so only known_folder_sync_roots remembers sync_root,
    // then replace sync_root with a different identity: folder_sync_start must still reject
    // with FOLDER_SYNC_ROOT_REPLACED, proving known_folder_sync_roots was preserved.
    let sync_root_2 = tmp.path().join("vault_reset_pre_unlink_root_2");
    fs::create_dir_all(&sync_root_2).unwrap();
    c.call(
        "folder_sync_start",
        json!({"root": sync_root_2, "remote_id": "0".repeat(32)}),
    );
    let moved = tmp.path().join("vault_reset_pre_unlink_root_moved");
    fs::rename(&sync_root, &moved).unwrap();
    fs::create_dir_all(&sync_root).unwrap();
    let replaced_reply = c.request(
        "folder_sync_start",
        json!({"root": sync_root, "remote_id": "0".repeat(32)}),
    );
    assert_eq!(
        replaced_reply["ok"],
        json!(false),
        "replaced root must be rejected after failed reset: {replaced_reply:?}"
    );
    assert_eq!(
        replaced_reply["error"]["code"],
        json!("folder_sync_root_replaced"),
        "failed reset must preserve known_folder_sync_roots: {replaced_reply:?}"
    );

    c.call("shutdown", json!({}));
    c.eof();
}
