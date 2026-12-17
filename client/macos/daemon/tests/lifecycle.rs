#[cfg(feature = "dial-test-fixture")]
#[path = "lifecycle/dial.rs"]
mod dial;
#[path = "lifecycle/durable.rs"]
mod durable;
#[path = "lifecycle/explorer.rs"]
mod explorer;
#[path = "lifecycle/fileinfo.rs"]
mod fileinfo;
#[path = "lifecycle/folder_sync.rs"]
mod folder_sync;
#[path = "lifecycle/gc_contract.rs"]
mod gc_contract;
#[path = "lifecycle/gc_legacy_negative.rs"]
mod gc_legacy_negative;
#[path = "lifecycle/maintenance.rs"]
mod maintenance;
#[path = "lifecycle/operations.rs"]
mod operations;
#[path = "lifecycle/password.rs"]
mod password;
#[cfg(target_os = "macos")]
#[path = "lifecycle/supervise.rs"]
mod supervise;
#[path = "lifecycle/transfers.rs"]
mod transfers;
#[path = "lifecycle/wave24.rs"]
mod wave24;
use serde_json::{Value, json};
use ssync_testserver::{TEST_TOKEN, TestServer};
use std::sync::mpsc;
use std::{
    fs,
    io::{self, BufRead, BufReader, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tempfile::tempdir;
// Darwin std creates a pipe and sets CLOEXEC in separate syscalls. Serialize every
// process launch in this test binary so no sibling inherits the transient writer.
fn spawn_raw(command: &mut Command) -> io::Result<Child> {
    static SPAWN: Mutex<()> = Mutex::new(());
    let _guard = SPAWN.lock().unwrap();
    command.spawn()
}
fn spawn_child(command: &mut Command) -> io::Result<OwnedChild> {
    spawn_raw(command).map(OwnedChild)
}

struct OwnedChild(Child);

impl Drop for OwnedChild {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        if let Err(error) = teardown(&mut self.0, Duration::ZERO) {
            let _ = writeln!(
                io::stderr().lock(),
                "lifecycle: pid={} cleanup failed: {error}",
                self.0.id()
            );
        }
    }
}

/// The real daemon over its stdio RPC. The matching-reply budget starts after the
/// request write; it does not bound stdin writes or synchronous mount I/O.
struct Client {
    child: OwnedChild,
    input: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    id: u64,
    events: Vec<Value>,
    trace: bool,
}
impl Client {
    fn open(state: &Path) -> Self {
        Self::open_with(
            state,
            &mut Command::new(env!("CARGO_BIN_EXE_ssync-mac-daemon")),
        )
    }
    #[cfg(target_os = "macos")]
    fn open_traced(state: &Path) -> Self {
        eprintln!("lifecycle mount: starting daemon");
        let mut client = Self::open(state);
        client.trace = true;
        client
    }
    fn open_with(state: &Path, command: &mut Command) -> Self {
        let mut child = spawn_child(
            command
                .arg("--state-dir")
                .arg(state)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )
        .unwrap();
        let input = child.0.stdin.take();
        let output = BufReader::new(child.0.stdout.take().unwrap());
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for l in output.lines() {
                let Ok(l) = l else { break };
                if tx.send(l).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            input,
            lines,
            id: 0,
            events: vec![],
            trace: false,
        }
    }
    fn send(&mut self, m: &str, p: Value) -> u64 {
        self.id += 1;
        let id = self.id;
        if self.trace {
            eprintln!(
                "lifecycle: pid={} writing RPC id={id} method={m}",
                self.child.0.id()
            );
        }
        writeln!(
            self.input.as_mut().unwrap(),
            "{}",
            json!({"id":id,"method":m,"params":p})
        )
        .unwrap();
        id
    }
    fn next_within(&mut self, limit: Duration) -> Value {
        self.try_next_within(limit).expect("daemon reply timed out")
    }
    fn try_next_within(&mut self, limit: Duration) -> Result<Value, mpsc::RecvTimeoutError> {
        read_message(&self.lines, limit)
    }
    fn next(&mut self) -> Value {
        self.next_within(Duration::from_secs(180))
    }
    fn request(&mut self, m: &str, p: Value) -> Value {
        let id = self.send(m, p);
        self.reply_to(id)
    }
    fn reply_to(&mut self, id: u64) -> Value {
        let pid = self.child.0.id();
        if self.trace {
            eprintln!("lifecycle: pid={pid} waiting for RPC reply id={id}");
        }
        receive_reply(
            &self.lines,
            &mut self.events,
            id,
            Duration::from_secs(180),
            Instant::now,
        )
        .unwrap_or_else(|error| panic!("lifecycle: pid={pid} RPC reply id={id}: {error:?}"))
    }
    fn call(&mut self, m: &str, p: Value) -> Value {
        let r = self.request(m, p);
        assert_eq!(r["ok"], true, "{m}: {}", r["error"]);
        r["result"].clone()
    }
    fn wait_exit(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = self.child.0.try_wait().unwrap() {
                assert!(status.success(), "daemon exited with {status}");
                return;
            }
            assert!(Instant::now() < deadline, "daemon did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    fn eof(&mut self) {
        if self.trace {
            eprintln!(
                "lifecycle: pid={} closing stdin and waiting for exit",
                self.child.0.id()
            );
        }
        drop(self.input.take());
        self.wait_exit();
    }
}
fn read_message(
    lines: &mpsc::Receiver<String>,
    limit: Duration,
) -> Result<Value, mpsc::RecvTimeoutError> {
    let l = lines.recv_timeout(limit)?;
    let v: Value = serde_json::from_str(&l).unwrap();
    if v.get("event").is_some() {
        assert!(!l.contains(TEST_TOKEN));
    }
    Ok(v)
}

fn receive_reply(
    lines: &mpsc::Receiver<String>,
    events: &mut Vec<Value>,
    id: u64,
    limit: Duration,
    now: impl Fn() -> Instant,
) -> Result<Value, mpsc::RecvTimeoutError> {
    let deadline = now() + limit;
    loop {
        let remaining = deadline.saturating_duration_since(now());
        if remaining.is_zero() {
            return Err(mpsc::RecvTimeoutError::Timeout);
        }
        let v = read_message(lines, remaining)?;
        if v.get("event").is_some() {
            events.push(v);
        } else {
            assert_eq!(v["id"], id);
            return Ok(v);
        }
    }
}

#[test]
fn matching_reply_deadline_survives_buffered_events() {
    let (tx, lines) = mpsc::channel();
    for seq in 0..8 {
        tx.send(json!({"event":"progress","seq":seq}).to_string())
            .unwrap();
    }
    let reply = json!({"id":1,"ok":true});
    tx.send(reply.to_string()).unwrap();

    let start = Instant::now();
    let elapsed = std::cell::Cell::new(Duration::ZERO);
    let tick = Duration::from_millis(10);
    let now = || {
        let elapsed_so_far = elapsed.get();
        elapsed.set(elapsed_so_far + tick);
        start + elapsed_so_far
    };
    let mut events = vec![];
    assert_eq!(
        receive_reply(&lines, &mut events, 1, 4 * tick, now),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["seq"], 0);
    assert_eq!(events[2]["seq"], 2);
    assert_eq!(
        receive_reply(&lines, &mut events, 1, Duration::from_secs(1), now),
        Ok(reply)
    );
    assert_eq!(events.len(), 8);

    // A reply received within the remaining budget is returned even if the clock
    // has reached the deadline by the time it is inspected.
    tx.send(json!({"id":2,"ok":true}).to_string()).unwrap();
    assert_eq!(
        receive_reply(&lines, &mut events, 2, 2 * tick, now),
        Ok(json!({"id":2,"ok":true}))
    );
}

#[test]
fn spawn_failure_does_not_poison_spawn_lock() {
    let dir = tempdir().unwrap();
    let missing = dir.path().join("missing-executable");
    let error = match spawn_child(&mut Command::new(missing)) {
        Ok(_) => panic!("spawning a missing executable unexpectedly succeeded"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), io::ErrorKind::NotFound);

    let mut helper = spawn_child(&mut Command::new("/usr/bin/true")).unwrap();
    assert!(poll_exit(&mut helper.0, Duration::from_secs(2)).unwrap());
    assert!(helper.0.try_wait().unwrap().unwrap().success());
}

#[test]
fn concurrent_clients_receive_eof_while_siblings_are_alive() {
    const CLIENTS: usize = 12;
    let dirs: Vec<_> = (0..CLIENTS).map(|_| tempdir().unwrap()).collect();
    let start = std::sync::Barrier::new(CLIENTS);
    let mut clients = std::thread::scope(|scope| {
        let threads: Vec<_> = dirs
            .iter()
            .map(|dir| {
                scope.spawn(|| {
                    start.wait();
                    Client::open(&dir.path().join("state"))
                })
            })
            .collect();
        threads
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect::<Vec<_>>()
    });
    // Do not close all inputs at once: a sibling exiting could release the leaked writer.
    for client in &mut clients {
        client.eof();
    }
}

fn poll_exit(child: &mut Child, limit: Duration) -> io::Result<bool> {
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return Ok(true),
            Ok(None) => (),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
            Err(error) => return Err(error),
        }
        if start.elapsed() >= limit {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn teardown(child: &mut Child, grace: Duration) -> io::Result<bool> {
    if poll_exit(child, grace)? {
        return Ok(false);
    }
    let _ = writeln!(
        io::stderr().lock(),
        "lifecycle: pid={} still running {grace:?} after EOF; killing direct child",
        child.id()
    );
    let signal = child.kill();
    if !poll_exit(child, Duration::from_secs(2))? {
        signal?;
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "not reaped after kill",
        ));
    }
    Ok(true)
}

impl Drop for Client {
    fn drop(&mut self) {
        if self.trace && self.input.is_some() {
            let _ = writeln!(
                io::stderr().lock(),
                "lifecycle: pid={} closing stdin in teardown",
                self.child.0.id()
            );
        }
        drop(self.input.take());
        let result = teardown(&mut self.child.0, Duration::from_secs(5));
        if !matches!(result, Ok(false)) {
            let message = format!(
                "lifecycle teardown pid={} request_id={} result={result:?}",
                self.child.0.id(),
                self.id
            );
            if std::thread::panicking() {
                let _ = writeln!(io::stderr().lock(), "{message}");
            } else {
                panic!("{message}");
            }
        }
    }
}

#[test]
fn stuck_child_is_reaped_without_signalling_sibling() {
    let mut sibling = spawn_child(Command::new("/bin/cat").stdin(Stdio::piped())).unwrap();
    let mut stuck =
        spawn_child(Command::new("/bin/sleep").arg("60").stdin(Stdio::piped())).unwrap();
    drop(stuck.0.stdin.take());
    let start = Instant::now();
    assert!(teardown(&mut stuck.0, Duration::from_millis(100)).unwrap());
    assert!(start.elapsed() < Duration::from_secs(3));
    assert!(!stuck.0.try_wait().unwrap().unwrap().success());
    assert!(sibling.0.try_wait().unwrap().is_none());
    drop(sibling.0.stdin.take());
    assert!(!teardown(&mut sibling.0, Duration::from_secs(2)).unwrap());
    assert!(sibling.0.try_wait().unwrap().unwrap().success());
}

#[test]
fn owned_helpers_are_reaped_on_unwind() {
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};

    let mut pids = vec![];
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let sibling = spawn_child(Command::new("/bin/cat").stdin(Stdio::piped())).unwrap();
        let stuck = spawn_child(Command::new("/bin/sleep").arg("60")).unwrap();
        pids.extend([sibling.0.id(), stuck.0.id()]);
        std::panic::resume_unwind(Box::new("synthetic assertion failure"));
    }));
    assert_eq!(
        result.unwrap_err().downcast_ref::<&str>(),
        Some(&"synthetic assertion failure")
    );
    for pid in pids {
        // NOWAIT: never consume another child's status even if the pid were reused.
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG;
        let pid = Pid::from_raw(pid as i32).unwrap();
        assert_eq!(
            waitid(WaitId::Pid(pid), options).unwrap_err(),
            rustix::io::Errno::CHILD
        );
    }
}
/// A TCP gate in front of the test server that can hold blob writes (PUT …/blobs/<id>,
/// POST …/blobs/batch) or GC create replies until released.
/// Exchanges are relayed byte-for-byte, one request per connection (`Connection: close`),
/// so the server's framing (lengths, ETags, HEAD without body) reaches Core unchanged.
struct Gate {
    url: String,
    hits: mpsc::Receiver<GateHit>,
    blob_replies: mpsc::Receiver<u16>,
    hold: Arc<(Mutex<bool>, Condvar)>,
    closing: Arc<AtomicBool>,
    listener: Option<std::thread::JoinHandle<()>>,
}
enum GateHit {
    BlobWrite,
    GcCreate(HeldGcCreate),
}
struct HeldGcCreate {
    request: Value,
    status: u16,
    client: std::net::TcpStream,
}
impl Gate {
    fn start(server: &TestServer) -> Self {
        Self::start_with_gc_gate(server, false)
    }
    fn start_with_gc_gate(server: &TestServer, gc_reply: bool) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let upstream: std::net::SocketAddr =
            server.url().trim_start_matches("http://").parse().unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, hits) = mpsc::channel();
        let (blob_reply, blob_replies) = mpsc::channel();
        let hold = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_hold = hold.clone();
        let closing = Arc::new(AtomicBool::new(false));
        let done = closing.clone();
        let listener = std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                if done.load(Ordering::Acquire) {
                    break;
                }
                let (tx, blob_reply, hold) = (tx.clone(), blob_reply.clone(), worker_hold.clone());
                std::thread::spawn(move || relay(conn, upstream, tx, blob_reply, hold, gc_reply));
            }
        });
        Self {
            url,
            hits,
            blob_replies,
            hold,
            closing,
            listener: Some(listener),
        }
    }
    fn hold(&self) {
        *self.hold.0.lock().unwrap() = true;
    }

    /// Discard hits recorded before the region under test, so the next
    /// `wait_hit` observes traffic generated inside that region only.
    fn drain_hits(&self) {
        while self.hits.try_recv().is_ok() {}
    }
    fn release(&self) {
        *self.hold.0.lock().unwrap() = false;
        self.hold.1.notify_all();
    }
    fn wait_hit(&self, secs: u64) {
        assert!(matches!(self.wait_for_hit(secs), GateHit::BlobWrite));
    }
    fn wait_gc_create(&self) -> HeldGcCreate {
        let GateHit::GcCreate(create) = self.wait_for_hit(5) else {
            panic!("expected the gate to hold a GC create reply");
        };
        create
    }
    fn wait_for_hit(&self, secs: u64) -> GateHit {
        self.hits
            .recv_timeout(Duration::from_secs(secs))
            .expect("request did not reach the gate")
    }
}
impl Drop for Gate {
    fn drop(&mut self) {
        self.release();
        self.closing.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(self.url.trim_start_matches("http://"));
        self.listener.take().unwrap().join().unwrap();
    }
}
fn relay(
    mut client: std::net::TcpStream,
    upstream: std::net::SocketAddr,
    hits: mpsc::Sender<GateHit>,
    blob_reply: mpsc::Sender<u16>,
    hold: Arc<(Mutex<bool>, Condvar)>,
    gc_reply: bool,
) {
    use std::io::Read;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        match client.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let content_length: usize = head
        .split("\r\n")
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .map_or(0, |(_, v)| v.trim().parse().unwrap());
    while buf.len() < head_end + content_length {
        match client.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let mut first = head.split(' ');
    let (method, path) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
    let blob_write = (method == "PUT" && path.contains("/blobs/"))
        || (method == "POST" && path.ends_with("/blobs/batch"));
    if blob_write && !gc_reply {
        let _ = hits.send(GateHit::BlobWrite);
        let mut holding = hold.0.lock().unwrap();
        while *holding {
            holding = hold.1.wait(holding).unwrap();
        }
    }
    let Ok(mut up) = std::net::TcpStream::connect(upstream) else {
        return;
    };
    let mut out = String::new();
    for l in head.split("\r\n").take_while(|l| !l.is_empty()) {
        if !l
            .split_once(':')
            .is_some_and(|(k, _)| k.eq_ignore_ascii_case("connection"))
        {
            out.push_str(l);
            out.push_str("\r\n");
        }
    }
    out.push_str("Connection: close\r\n\r\n");
    if up.write_all(out.as_bytes()).is_err() || up.write_all(&buf[head_end..]).is_err() {
        return;
    }
    let mut up = BufReader::new(up);
    if gc_reply && method == "POST" && path.ends_with("/gc/plans") {
        // Consume the upstream status line, but forward none of it until release.
        let mut status = String::new();
        if up.read_line(&mut status).map_or(true, |n| n == 0) {
            return;
        }
        {
            let mut holding = hold.0.lock().unwrap();
            if *holding {
                let _ = hits.send(GateHit::GcCreate(HeldGcCreate {
                    request: serde_json::from_slice(&buf[head_end..head_end + content_length])
                        .unwrap(),
                    status: status.split_whitespace().nth(1).unwrap().parse().unwrap(),
                    client: client.try_clone().unwrap(),
                }));
                while *holding {
                    holding = hold.1.wait(holding).unwrap();
                }
            }
        }
        if client.write_all(status.as_bytes()).is_err() {
            return;
        }
    }
    if blob_write {
        // Observe the upstream reply even when the retired helper has closed its end.
        let mut status = String::new();
        if up.read_line(&mut status).is_ok()
            && let Some(code) = status
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse().ok())
        {
            let _ = blob_reply.send(code);
        }
        if client.write_all(status.as_bytes()).is_err() {
            return;
        }
    }
    let _ = std::io::copy(&mut up, &mut client);
    let _ = client.shutdown(std::net::Shutdown::Write);
}
fn config(s: &TestServer) -> Value {
    json!({"url":s.url(),"token":TEST_TOKEN,"device_name":"test Mac","password":"secure-test-password"})
}
#[test]
fn lifecycle() {
    let tmp = tempdir().unwrap();
    let state = tmp.path().join("vault");
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&state);
    assert_eq!(c.call("status", json!({}))["vault_state"], "not_configured");
    assert_eq!(
        fs::metadata(&state).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let info = c.call("probe_server", config(&server));
    assert_eq!(info["protocol"], 1);
    assert_eq!(info["vault_initialized"], false);
    let new = c.call("init_vault", config(&server));
    assert_eq!(new["unconfirmed"], false);
    assert_eq!(new["vault_id"].as_str().unwrap().len(), 32);
    let key = c.call("export_session_key", json!({}));
    assert_eq!(
        data_encoding::BASE64
            .decode(key["session_key_b64"].as_str().unwrap().as_bytes())
            .unwrap()
            .len(),
        32
    );
    c.call("lock", json!({}));
    assert_eq!(
        c.request("unlock_password", json!({"password":"wrong"}))["error"]["code"],
        "wrong_password"
    );
    c.call("unlock_session_key", key.clone());
    c.call("lock", json!({}));
    c.call(
        "unlock_recovery_key",
        json!({"recovery_key":new["recovery_key"]}),
    );
    c.call("lock", json!({}));
    c.call("unlock_password", config(&server));
    c.call("sync_now", json!({}));
    let src = tmp.path().join("source");
    fs::create_dir(&src).unwrap();
    let single = src.join("example.txt");
    fs::write(&single, b"lifecycle fixture").unwrap();
    for (path, dir) in [(&src, "/folder"), (&single, "/single")] {
        let r = c.call(
            "import_folder",
            json!({"local_path":path,"remote_dir":dir,"jobs":2,"thumbnails":false}),
        );
        assert_eq!(r["imported_files"], 1);
        assert_eq!(r["failed_count"], 0);
    }
    assert!(
        c.call("storage_stats", json!({}))["index_bytes"]
            .as_u64()
            .unwrap()
            > 0
    );
    c.call("clear_cache", json!({}));
    assert!(
        c.events
            .iter()
            .any(|v| v["event"] == "upload_progress" && v["data"]["phase"] == "done")
    );
    c.eof();
    let mut c = Client::open(&state);
    assert_eq!(c.call("status", json!({}))["vault_state"], "locked");
    c.call("unlock_session_key", key);
    c.call("reset", json!({}));
    assert!(!state.join("writer.db").exists());
    assert_eq!(c.call("status", json!({}))["vault_state"], "not_configured");
    let joined = c.call("configure_and_join", config(&server));
    assert!(joined["head_seq"].as_u64().unwrap() >= 2);
    c.call("shutdown", json!({}));
    c.eof();
}

#[test]
fn import_folder_compression_codec_and_readback() {
    let tmp = tempdir().unwrap();
    let state = tmp.path().join("state");
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&state);
    c.call("init_vault", config(&server));

    let plaintext = vec![b'a'; 64 << 10];
    let default_dir = tmp.path().join("default");
    let true_dir = tmp.path().join("true");
    let false_dir = tmp.path().join("false");
    let invalid_dir = tmp.path().join("invalid");
    for (dir, name) in [
        (&default_dir, "default.txt"),
        (&true_dir, "true.txt"),
        (&false_dir, "false.txt"),
        (&invalid_dir, "invalid.txt"),
    ] {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join(name), &plaintext).unwrap();
    }

    let r_default = c.call(
        "import_folder",
        json!({"local_path": default_dir, "remote_dir": "/cmp_default", "jobs": 1, "thumbnails": false}),
    );
    assert_eq!(r_default["imported_files"], 1);
    assert_eq!(r_default["failed_count"], 0);

    let r_true = c.call(
        "import_folder",
        json!({"local_path": true_dir, "remote_dir": "/cmp_true", "jobs": 1, "thumbnails": false, "compression": true}),
    );
    assert_eq!(r_true["imported_files"], 1);
    assert_eq!(r_true["failed_count"], 0);

    let r_false = c.call(
        "import_folder",
        json!({"local_path": false_dir, "remote_dir": "/cmp_false", "jobs": 1, "thumbnails": false, "compression": false}),
    );
    assert_eq!(r_false["imported_files"], 1);
    assert_eq!(r_false["failed_count"], 0);

    let r_invalid = c.request(
        "import_folder",
        json!({"local_path": invalid_dir, "remote_dir": "/cmp_invalid", "jobs": 1, "thumbnails": false, "compression": "yes"}),
    );
    assert_eq!(r_invalid["ok"], false);
    assert_eq!(r_invalid["error"]["code"], "invalid_argument");

    // Verify stored chunk flags in server blobs (blob[1]: 1 = Zstd, 0 = raw).
    use ssync_net::Remote as _;
    let store = server.store();
    let net_header = store.get_vault().unwrap().unwrap();
    let header = ssync_format::VaultHeader::from_json(&net_header.bytes).unwrap();
    let key = header
        .open_with_password("secure-test-password")
        .unwrap()
        .log_key();
    let mut seen = std::collections::HashMap::new();
    let mut ids = std::collections::HashMap::new();
    for entry in store.read_log(0, 256, 32 << 20).unwrap().entries {
        let record =
            ssync_format::open_record(&key, header.vault_id(), &entry.record_id, &entry.payload)
                .unwrap();
        for op in record.ops {
            if let Some(ssync_format::record::op::Kind::Put(put)) = op.kind
                && let Some(file) = put.file
                && ["default.txt", "true.txt", "false.txt"].contains(&put.name.as_str())
            {
                assert_eq!(file.format_version, 2);
                let blob = store.get_blob(&file.chunk_id(0).unwrap()).unwrap();
                seen.insert(put.name.clone(), blob[1]);
                ids.insert(put.name, hex::encode(&put.id));
            }
        }
    }
    assert_eq!(seen.get("default.txt"), Some(&1));
    assert_eq!(seen.get("true.txt"), Some(&1));
    assert_eq!(seen.get("false.txt"), Some(&0));

    // Verify byte-exact readback via daemon RPC.
    let expected_b64 = data_encoding::BASE64.encode(&plaintext);
    for name in ["default.txt", "true.txt", "false.txt"] {
        let id = &ids[name];
        let read = c.call(
            "read_file_range",
            json!({"id": id, "offset": 0, "length": plaintext.len()}),
        );
        assert_eq!(read["data_b64"], expected_b64);
        assert_eq!(read["eof"], true);
    }

    c.call("shutdown", json!({}));
    c.eof();
}

#[cfg(target_os = "macos")]
#[test]
fn live_mount() {
    let Some(tmp) = supervise::mount_fixture(module_path!(), "live_mount") else {
        return;
    };
    let state = tmp.join("state");
    let server = TestServer::start().unwrap();
    let mut c = Client::open_traced(&state);
    c.call("init_vault", config(&server));
    let src = tmp.join("source.txt");
    fs::write(&src, b"read via the kernel").unwrap();
    c.call(
        "import_folder",
        json!({"local_path":src,"remote_dir":"/nested"}),
    );
    let mount = tmp.join("drive");
    c.call("mount", json!({"mount_path":mount}));
    eprintln!("lifecycle mount: reading nested/source.txt");
    assert_eq!(
        fs::read(mount.join("nested/source.txt")).unwrap(),
        b"read via the kernel"
    );
    eprintln!("lifecycle mount: checking .metadata_never_index");
    assert!(mount.join(".metadata_never_index").is_file());
    eprintln!("lifecycle mount: writing upload.txt");
    fs::write(mount.join("upload.txt"), b"write via the kernel").unwrap();
    eprintln!("lifecycle mount: opening upload.txt");
    let file = fs::File::open(mount.join("upload.txt")).unwrap();
    eprintln!("lifecycle mount: syncing upload.txt");
    file.sync_all().unwrap();
    eprintln!("lifecycle mount: closing upload.txt");
    drop(file);
    c.call("flush_uploads", json!({}));
    c.call("unmount", json!({}));
    eprintln!("lifecycle mount: checking directory after explicit unmount");
    assert_eq!(mount.read_dir().unwrap().count(), 0);
    // A mount point touched by Finder (.DS_Store) or created with 0755 by NSOpenPanel must mount.
    eprintln!("lifecycle mount: preparing Finder metadata fixture");
    fs::write(mount.join(".DS_Store"), b"finder metadata").unwrap();
    fs::set_permissions(&mount, fs::Permissions::from_mode(0o755)).unwrap();
    c.call("mount", json!({"mount_path":mount}));
    eprintln!("lifecycle mount: reading upload.txt after remount");
    assert_eq!(
        fs::read(mount.join("upload.txt")).unwrap(),
        b"write via the kernel"
    );
    // A non-empty folder with real user files must still be refused without changing its permissions.
    eprintln!("lifecycle mount: preparing populated-folder fixture");
    let populated = tmp.join("populated");
    fs::create_dir(&populated).unwrap();
    fs::set_permissions(&populated, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(populated.join("keep.txt"), b"important").unwrap();
    c.call("unmount", json!({}));
    assert_eq!(
        c.request("mount", json!({"mount_path":populated}))["error"]["code"],
        "invalid_argument"
    );
    eprintln!("lifecycle mount: checking rejected mount directory");
    assert_eq!(
        fs::metadata(&populated).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert_eq!(fs::read(populated.join("keep.txt")).unwrap(), b"important");
    c.call("mount", json!({"mount_path":mount}));
    // A stuck remote request must not delay EOF cleanup of a live kernel mount.
    let stalled = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    stalled.set_nonblocking(true).unwrap();
    c.send(
        "probe_server",
        json!({"url":format!("http://{}", stalled.local_addr().unwrap()), "token":TEST_TOKEN}),
    );
    eprintln!("lifecycle mount: waiting for stalled probe connection");
    let deadline = Instant::now() + Duration::from_secs(5);
    let _held = loop {
        match stalled.accept() {
            Ok((socket, _)) => break socket,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "probe did not connect");
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("probe accept: {error}"),
        }
    };
    let start = std::time::Instant::now();
    c.eof();
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
    eprintln!("lifecycle mount: checking directory after daemon EOF");
    assert_eq!(mount.read_dir().unwrap().count(), 0);
}

#[cfg(target_os = "macos")]
fn mount_line(path: &str) -> String {
    eprintln!("lifecycle mount: reading mount table");
    let needle = format!(" on {path} (");
    supervise::mount_table()
        .expect("/sbin/mount failed or exceeded its bound")
        .lines()
        .find(|l| l.contains(&needle))
        .unwrap_or_else(|| panic!("{path} not in mount table"))
        .to_owned()
}

#[cfg(target_os = "macos")]
#[test]
fn mount_modes() {
    let Some(tmp) = supervise::mount_fixture(module_path!(), "mount_modes") else {
        return;
    };
    let state = tmp.join("state");
    let server = TestServer::start().unwrap();
    let mut c = Client::open_traced(&state);
    c.call("init_vault", config(&server));
    let mount = tmp.join("modes");
    assert_eq!(c.call("status", json!({}))["mount_mode"], Value::Null);
    assert_eq!(
        c.request("mount", json!({"mount_path":mount,"mount_mode":"bogus"}))["error"]["code"],
        "invalid_argument"
    );
    // Omitted mount_mode defaults to folder.
    let r = c.call("mount", json!({"mount_path":mount}));
    assert_eq!(r["mount_mode"], "folder");
    c.call("unmount", json!({}));
    for (mode, nobrowse) in [("folder", true), ("drive", false)] {
        let r = c.call("mount", json!({"mount_path":mount,"mount_mode":mode}));
        assert_eq!(r["mounted"], true);
        assert_eq!(r["mount_mode"], mode);
        assert_eq!(c.call("status", json!({}))["mount_mode"], mode);
        let line = mount_line(r["mount_path"].as_str().unwrap());
        assert_eq!(line.contains("nobrowse"), nobrowse, "{mode}: {line}");
        let ev = c
            .events
            .iter()
            .rev()
            .find(|v| v["event"] == "mount_changed")
            .unwrap();
        assert_eq!(ev["data"]["mount_mode"], mode);
        c.call("unmount", json!({}));
        let ev = c
            .events
            .iter()
            .rev()
            .find(|v| v["event"] == "mount_changed")
            .unwrap();
        assert_eq!(
            ev["data"],
            json!({"mounted":false,"mount_path":null,"mount_mode":null})
        );
        assert_eq!(c.call("status", json!({}))["mount_mode"], Value::Null);
    }
    // unlock_* with auto_mount honours and reports mount_mode; bogus values are rejected.
    let key = c.call("export_session_key", json!({}));
    c.call("lock", json!({}));
    let mut bad = key.clone();
    bad["mount_mode"] = json!("bogus");
    assert_eq!(
        c.request("unlock_session_key", bad)["error"]["code"],
        "invalid_argument"
    );
    let mut p = key.clone();
    p["auto_mount"] = json!(true);
    p["mount_path"] = json!(mount);
    p["mount_mode"] = json!("drive");
    let r = c.call("unlock_session_key", p);
    assert_eq!(r["mounted"], true);
    assert_eq!(r["mount_mode"], "drive");
    assert!(!mount_line(r["mount_path"].as_str().unwrap()).contains("nobrowse"));
    c.eof();
    eprintln!("lifecycle mount: checking directory after daemon EOF");
    assert_eq!(mount.read_dir().unwrap().count(), 0);
}
