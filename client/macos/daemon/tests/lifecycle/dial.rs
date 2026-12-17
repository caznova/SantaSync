use super::*;
use ssync_net::CallKind;

fn marker(dir: &Path, name: &str) -> String {
    let start = Instant::now();
    loop {
        if let Ok(s) = fs::read_to_string(dir.join(name)) {
            return s;
        }
        assert!(start.elapsed() < Duration::from_secs(3), "missing {name}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn retire(stage: &str) {
    let tmp = tempdir().unwrap();
    let dir = tmp.path();
    fs::write(dir.join("stage"), stage).unwrap();
    let server = TestServer::start().unwrap();
    let store = server.store();
    store.set_managed_enabled(true);
    let mut c = Client::open_with(
        &dir.join("vault"),
        Command::new(env!("CARGO_BIN_EXE_ssync-mac-daemon")).env("SSYNC_MAC_TEST_DIAL_DIR", dir),
    );
    let mut cfg = config(&server);
    if stage == "resolve" {
        cfg["url"] = json!(server.url().replace("127.0.0.1", "localhost"));
    }
    c.call("init_vault", cfg);
    let key = c.call("export_session_key", json!({}));
    let manifest = "aa".repeat(32);
    let op = c.send("managed_sweep_confirm", json!({"manifest":manifest}));
    let source = marker(dir, "entered");
    let start = Instant::now();
    let lock = c.send("lock", json!({}));
    let limit = Duration::from_secs(3);
    let (mut lock_time, mut cancel_time) = (None, None);
    while lock_time.is_none() || cancel_time.is_none() {
        let v = c.next_within(limit.saturating_sub(start.elapsed()));
        if v["id"] == lock {
            assert_eq!(v["ok"], true, "{v}");
            lock_time = Some(start.elapsed());
        } else if v["id"] == op {
            assert_eq!(v["error"]["code"], "cancelled", "{v}");
            cancel_time = Some(start.elapsed());
        } else {
            assert!(v.get("event").is_some());
        }
    }
    if stage == "connect" {
        std::net::TcpListener::bind(source).expect("retired socket still bound");
    } else {
        assert_eq!(source, "resolve");
    }
    c.call("unlock_session_key", key);
    let pending = c.call("managed_sweep_pending", json!({}));
    assert_eq!(pending["items"][0]["manifest"], manifest);
    c.call("managed_sweep_cancel", json!({"manifest":manifest}));
    let successor = start.elapsed();
    assert!(successor < limit, "successor: {successor:?}");
    fs::write(dir.join("release"), []).unwrap();
    marker(dir, "drained");
    // Samples only the reclaim handler count after hook drain (no reclaim counted at the
    // post-drain check); the connect fixture stalls before socket.connect and the resolve
    // fixture stalls before the local resolver call.
    assert_eq!(store.call_count(CallKind::ManagedSweepReclaim), 0);
    assert_eq!(
        c.call("managed_sweep_pending", json!({})),
        json!({"items":[]})
    );
    eprintln!(
        "{stage}: lock={:?} cancelled={:?} successor={successor:?} reclaim_calls=0 pending_after_release=0",
        lock_time.unwrap(),
        cancel_time.unwrap()
    );
    c.eof();
}
#[test]
fn stalled_resolve() {
    retire("resolve");
}
#[test]
fn stalled_connect() {
    retire("connect");
}
