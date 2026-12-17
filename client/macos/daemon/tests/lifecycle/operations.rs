use super::*;
use ssync_net::Remote;
use std::{
    io::{self, Read},
    net::{TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

// The legacy fixture doesn't implement ops stats or bearer roles. Serve the
// same encrypted header at a read-only endpoint to exercise connection rotation.
struct Peer {
    url: String,
    stopped: Arc<AtomicBool>,
    live: Arc<AtomicBool>,
    denied: Arc<AtomicUsize>,
    hold_denial: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}
fn ops() -> Value {
    json!({"schema":1,"active_uploads":2,"upload_limit":null,"rate_rejections_total":4,"upload_rejections_total":5,"audit_dropped_total":6,"disk_state":"low","disk_available_bytes":7,"disk_warning_bytes":8,"disk_sample_age_s":null,"scrub_enabled":false})
}
impl Peer {
    fn start(server: &TestServer) -> Self {
        let header = server.store().get_vault().unwrap().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let stopped = Arc::new(AtomicBool::new(false));
        let live = Arc::new(AtomicBool::new(true));
        let denied = Arc::new(AtomicUsize::new(0));
        let hold_denial = Arc::new(AtomicBool::new(false));
        let hold = hold_denial.clone();
        let (stop, l, d) = (stopped.clone(), live.clone(), denied.clone());
        let worker = thread::spawn(move || {
            for conn in listener.incoming() {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let mut conn = conn.unwrap();
                conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut r = BufReader::new(&conn);
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                let mut auth = false;
                let mut length = 0u64;
                for h in (&mut r)
                    .lines()
                    .map(Result::unwrap)
                    .take_while(|s| !s.is_empty())
                {
                    if let Some((key, value)) = h.split_once(':') {
                        if key.eq_ignore_ascii_case("authorization") {
                            auth = value.trim() == format!("Bearer {TEST_TOKEN}");
                        }
                        if key.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap();
                        }
                    }
                }
                // The client may drop mid-body once `lock` interrupts its request.
                let _ = io::copy(&mut r.take(length), &mut io::sink());
                assert!(auth, "expected authenticated request");
                let mut code = 200;
                let mut headers = "Content-Type: application/json".to_owned();
                let body = if line.starts_with("GET /v1/stats ") {
                    json!({"protocol":1,"server_version":"ops","vault_initialized":true,"blob_count":0,"blob_bytes":0,"log_head":0,"log_bytes":0,"ops":ops(),"waiting_polls":3}).to_string().into_bytes()
                } else if line.starts_with("GET /v1/health ") {
                    let live = l.load(Ordering::Acquire);
                    if !live {
                        code = 503;
                    }
                    json!({"live":live}).to_string().into_bytes()
                } else if line.starts_with("GET /v1/vault ") {
                    headers = format!(
                        "Content-Type: application/octet-stream\r\nETag: \"{}\"",
                        header.etag
                    );
                    header.bytes.clone()
                } else if line.starts_with("GET /v1/log/head ")
                    || line.starts_with("GET /v1/log/wait?")
                {
                    br#"{"seq":0}"#.to_vec()
                } else if line.starts_with("GET /v1/log?") {
                    headers =
                        "Content-Type: application/vnd.ssync.log-frames\r\nX-SSync-Head-Seq: 0"
                            .into();
                    Vec::new()
                } else if line.starts_with("POST ") || line.starts_with("PUT ") {
                    d.fetch_add(1, Ordering::AcqRel);
                    let start = Instant::now();
                    while hold.load(Ordering::Acquire)
                        && !stop.load(Ordering::Acquire)
                        && start.elapsed() < Duration::from_secs(6)
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                    code = 403;
                    br#"{"error":{"code":"forbidden","message":"private server text"}}"#.to_vec()
                } else {
                    code = 404;
                    br#"{"error":{"code":"not_found","message":"not found"}}"#.to_vec()
                };
                // A denial written after Core interrupted the client (lock) is a broken pipe,
                // not a fixture failure.
                let _ = write!(
                    conn,
                    "HTTP/1.1 {code} Reply\r\nConnection: close\r\n{headers}\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                let _ = conn.write_all(&body);
            }
        });
        Self {
            url,
            stopped,
            live,
            denied,
            hold_denial,
            worker: Some(worker),
        }
    }
    fn rotate(&self, c: &mut Client) {
        c.call(
            "update_connection",
            json!({"url":self.url,"token":TEST_TOKEN,"device_name":"Mac"}),
        );
    }
}
impl Drop for Peer {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.url.trim_start_matches("http://"));
        let _ = self.worker.take().unwrap().join();
    }
}
#[test]
fn optional_ops_health_and_read_only_rpc() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    c.call("init_vault", config(&server));
    let peer = Peer::start(&server);
    peer.rotate(&mut c);
    for live in [true, false] {
        peer.live.store(live, Ordering::Release);
        let s = c.call("server_stats", json!({}));
        assert_eq!(s["health_live"], live);
        assert_eq!(s["ops"], ops());
        assert_eq!(s["waiting_polls"], 3);
    }
    let r = c.request("create_folder", json!({"name":"denied"}));
    assert_eq!(
        r["error"],
        json!({"code":"forbidden","message":"This token is read-only; write operations are not permitted."})
    );
    assert_eq!(c.call("status", json!({}))["read_only"], true);
    assert_eq!(c.call("sync_now", json!({}))["head_seq"], 0);
    c.call("update_connection", config(&server));
    assert_eq!(c.call("status", json!({}))["read_only"], false);
    assert!(!c.events.iter().any(|v| v.to_string().contains(&peer.url)));
    assert_eq!(peer.denied.load(Ordering::Acquire), 1);
}

#[test]
fn lock_interrupts_reclaim_and_preserves_request_identity() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    c.call("init_vault", config(&server));
    let peer = Peer::start(&server);
    peer.rotate(&mut c);
    peer.hold_denial.store(true, Ordering::Release);
    let manifest = json!({"manifest":"aa".repeat(32)});
    let job = c.send("managed_sweep_confirm", manifest.clone());
    let start = Instant::now();
    while peer.denied.load(Ordering::Acquire) == 0 {
        assert!(start.elapsed() < Duration::from_secs(8));
        thread::sleep(Duration::from_millis(10));
    }
    // Core now interrupts the in-flight denied send on lock, so the cancelled sweep reply may
    // precede the lock reply; both must arrive, and the sweep must report `cancelled`.
    let lock = c.send("lock", json!({}));
    let (mut swept, mut locked) = (false, false);
    while !(swept && locked) {
        let r = c.next();
        if r.get("id").is_none() {
            continue;
        }
        if r["id"] == job {
            assert_eq!(r["error"]["code"], "cancelled");
            swept = true;
        } else {
            assert_eq!(r["id"], lock);
            assert_eq!(r["ok"], true);
            locked = true;
        }
    }
    peer.hold_denial.store(false, Ordering::Release);
    c.call("unlock_password", config(&server));
    let pending = c.call("managed_sweep_pending", json!({}));
    assert_eq!(pending["items"][0]["manifest"], manifest["manifest"]);
    let cancelled = c.call("managed_sweep_cancel", manifest);
    assert_eq!(cancelled["request_id"], pending["items"][0]["request_id"]);
    c.call("lock", json!({}));
}

#[cfg(target_os = "macos")]
#[test]
fn forbidden_pauses_pending_writes_until_rotation() {
    let Some(tmp) = supervise::mount_fixture(
        module_path!(),
        "forbidden_pauses_pending_writes_until_rotation",
    ) else {
        return;
    };
    let server = TestServer::start().unwrap();
    let mut c = Client::open_traced(&tmp.join("state"));
    c.call("init_vault", config(&server));
    let peer = Peer::start(&server);
    peer.rotate(&mut c);
    let mount = tmp.join("mount");
    c.call("mount", json!({"mount_path":mount}));
    eprintln!("lifecycle mount: creating pending directory");
    fs::create_dir(mount.join("pending")).unwrap();
    let start = Instant::now();
    while c.call("status", json!({}))["read_only"] != true {
        assert!(start.elapsed() < Duration::from_secs(8));
        thread::sleep(Duration::from_millis(100));
    }
    thread::sleep(Duration::from_millis(2600));
    assert_eq!(peer.denied.load(Ordering::Acquire), 1);
    assert_eq!(c.call("status", json!({}))["pending_uploads"], 1);
    assert_eq!(
        c.events
            .iter()
            .filter(|v| v["event"] == "error" && v["data"]["code"] == "forbidden")
            .count(),
        1
    );
    c.call("update_connection", config(&server));
    c.call("flush_uploads", json!({}));
    assert_eq!(c.call("status", json!({}))["pending_uploads"], 0);
    assert_eq!(server.store().log_head().unwrap(), 1);
    c.call("unmount", json!({}));
}

#[cfg(target_os = "macos")]
#[test]
fn read_only_finder_write_never_blocks_unmount_or_lock() {
    let Some(tmp) = supervise::mount_fixture(
        module_path!(),
        "read_only_finder_write_never_blocks_unmount_or_lock",
    ) else {
        return;
    };
    let server = TestServer::start().unwrap();
    let mut c = Client::open_traced(&tmp.join("state"));
    c.call("init_vault", config(&server));
    let peer = Peer::start(&server);
    peer.rotate(&mut c);
    let mount = tmp.join("mount");
    c.call("mount", json!({"mount_path":mount}));
    eprintln!("lifecycle mount: creating pending directory");
    fs::create_dir(mount.join("pending")).unwrap();
    let start = Instant::now();
    while c.call("status", json!({}))["read_only"] != true {
        assert!(start.elapsed() < Duration::from_secs(8));
        thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(c.call("status", json!({}))["pending_uploads"], 1);
    // Finder now sees a read-only volume: nothing further is staged in RAM.
    eprintln!("lifecycle mount: trying to create directory on read-only mount");
    let refused = fs::create_dir(mount.join("second")).unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::ReadOnlyFilesystem);
    eprintln!("lifecycle mount: trying to write file on read-only mount");
    assert!(fs::write(mount.join("pending").join("note"), b"x").is_err());
    thread::sleep(Duration::from_secs(1));
    assert_eq!(c.call("status", json!({}))["pending_uploads"], 1);
    assert_eq!(peer.denied.load(Ordering::Acquire), 1);
    // The read-only refusal must not turn a successful unmount into a failed reply.
    assert_eq!(c.call("unmount", json!({})), json!({"mounted":false}));
    assert_eq!(c.call("status", json!({}))["mounted"], false);
    assert_eq!(c.call("status", json!({}))["pending_uploads"], 1);
    // A read-only token can never send the staged write, so an explicit lock still locks
    // instead of refusing forever; the session ends without the flag or the staged bytes.
    assert_eq!(c.call("lock", json!({})), json!({"locked":true}));
    let status = c.call("status", json!({}));
    assert_eq!(status["vault_state"], "locked");
    assert_eq!(status["read_only"], false);
    assert_eq!(status["pending_uploads"], 0);
    assert_eq!(peer.denied.load(Ordering::Acquire), 1);
}
