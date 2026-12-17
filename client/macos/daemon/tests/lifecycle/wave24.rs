use super::*;
use data_encoding::BASE64;
use std::time::{Duration, UNIX_EPOCH};

const TEXT: &[u8] = b"content-only-needle";
const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";

#[test]
fn browse_pin_and_rotate() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("vault"));
    let status = c.call("status", json!({}));
    assert!(status["free_bytes"].as_u64().is_some());
    assert_eq!(status["space_reserve_bytes"], 0);
    assert!(status["pin_count"].is_null());
    c.call("init_vault", config(&server));
    let src = tmp.path().join("src");
    fs::create_dir(&src).unwrap();
    for (name, bytes, mtime) in [
        ("z.txt", TEXT.to_vec(), 1),
        ("a.png", BASE64.decode(PNG.as_bytes()).unwrap(), 2),
    ] {
        let path = src.join(name);
        fs::write(&path, bytes).unwrap();
        fs::File::open(path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(mtime))
            .unwrap();
    }
    assert_eq!(
        c.call(
            "import_folder",
            json!({"local_path":src,"remote_dir":"/album"})
        )["imported_files"],
        2
    );
    let root = c.call("list_children", json!({"parent_id":""}));
    assert_eq!(root["total"], 1);
    let album = &root["items"][0];
    assert_eq!(album["kind"], "dir");
    let parent = &album["id"];
    let rows = c.call("list_children", json!({"parent_id":parent}));
    let picture = &rows["items"][0];
    let text = &rows["items"][1];
    assert_eq!(text["name"], "z.txt");
    for (sort, field) in [
        ("name", "name"),
        ("size", "size"),
        ("mtime", "mtime_ms"),
        ("taken_at", "taken_at_ms"),
    ] {
        for descending in [false, true] {
            let mut expected = [picture, text];
            expected.sort_by(|a, b| {
                let cmp = if sort == "name" {
                    a[field].as_str().cmp(&b[field].as_str())
                } else {
                    a[field].as_i64().cmp(&b[field].as_i64())
                };
                (if descending { cmp.reverse() } else { cmp })
                    .then_with(|| a["display_name"].as_str().cmp(&b["display_name"].as_str()))
            });
            let page = c.call("list_children",json!({"parent_id":parent,"sort":sort,"descending":descending,"offset":1,"limit":0}));
            assert_eq!(page, json!({"items":[expected[1]],"total":2}));
        }
    }
    let file = json!({"id":text["id"]});
    assert_eq!(c.call("get_node", file.clone()), *text);
    assert_eq!(c.call("ancestors", file.clone()), json!({"items":[album]}));
    assert_eq!(
        c.call("search", json!({"query":"Z.TXT"})),
        json!({"items":[text]})
    );
    assert_eq!(
        c.call("search", json!({"query":"content-only-needle"})),
        json!({"items":[]})
    );
    assert_eq!(c.call("thumbnail", file.clone()), json!({"data_b64":null}));
    let thumb = c.call("thumbnail", json!({"id":picture["id"]}));
    assert!(
        BASE64
            .decode(thumb["data_b64"].as_str().unwrap().as_bytes())
            .unwrap()
            .starts_with(&[0xff, 0xd8])
    );
    assert_eq!(
        c.request("read_file_preview", json!({"id":parent}))["error"]["code"],
        "invalid_argument"
    );
    assert_eq!(
        c.call("set_pinned", json!({"id":parent,"pinned":true}))["pin"],
        "pinned"
    );
    assert!(c.events.iter().any(|e| e["event"] == "state_changed"
        && e["data"]["pin_count"] == 1
        && e["data"]["storage"].is_object()));
    assert_eq!(c.call("get_node", file.clone())["pin"], "inherited");
    assert_eq!(
        c.call("set_space_reserve", json!({"bytes":u64::MAX})),
        json!({"reserve_bytes":u64::MAX})
    );
    c.call("lock", json!({}));
    let locked = c.call("status", json!({}));
    assert_eq!(locked["space_reserve_bytes"], u64::MAX);
    assert!(locked["pin_count"].is_null());
    c.call("unlock_password", config(&server));
    assert_eq!(
        c.request("pin_download_step", json!({}))["error"]["code"],
        "no_space"
    );
    c.call("set_space_reserve", json!({"bytes":0}));
    let pulled = c.call("pin_download_step", json!({}));
    assert!(pulled["downloaded_bytes"].as_u64().unwrap() > 0);
    let stored = pulled["stored_bytes"].as_u64().unwrap();
    assert!(stored > 0 && stored <= pulled["downloaded_bytes"].as_u64().unwrap());
    assert_eq!(
        pulled,
        json!({"downloaded_bytes":pulled["downloaded_bytes"],"stored_bytes":stored,"remaining_files":0,"remaining_bytes":0,"failed_files":0,"done":true})
    );
    let pins = c.call("list_pins", json!({}));
    assert_eq!(pins["total"], 1);
    let pinned = &pins["items"][0];
    assert_eq!(pinned["node"]["id"], *parent);
    assert_eq!(pinned["file_count"], 2);
    assert_eq!(pinned["local_file_count"], 2);
    assert_eq!(pinned["local_bytes"], pinned["total_bytes"]);
    assert_eq!(
        c.request("list_pins", json!({"limit":1001}))["error"]["code"],
        "invalid_argument"
    );
    assert_eq!(
        c.call("evict_cache", json!({"bytes_to_free":u64::MAX})),
        json!({"freed_bytes":0})
    );

    let rotated = "rotated-test-bearer-for-the-same-store-2";
    let moved = TestServer::with_store(rotated, server.store().clone()).unwrap();
    let empty = TestServer::start().unwrap();
    assert_eq!(
        c.request("update_connection", config(&empty))["error"]["code"],
        "invalid_argument"
    );
    assert_eq!(
        c.request("update_connection", config(&moved))["error"]["code"],
        "unauthorized"
    );
    let conn = c.call(
        "update_connection",
        json!({"url":moved.url(),"device_name":"Moved Mac","token":rotated}),
    );
    assert_eq!(
        conn,
        json!({"server_url":format!("{}/v1",moved.url()),"device_name":"Moved Mac"})
    );
    assert!(c.events.iter().any(|e| e["event"] == "state_changed"
        && e["data"]["server_url"].is_null()
        && e["data"]["device_name"] == conn["device_name"]));
    assert!(
        !c.events
            .iter()
            .any(|e| e.to_string().contains(rotated) || e.to_string().contains(moved.url()))
    );
    drop(server);
    c.call("sync_now", json!({}));
    assert_eq!(c.call("list_pins", json!({})), pins);
    assert_eq!(c.call("get_node", file.clone())["local"], "full");
    for (p, bytes, truncated) in [
        (file.clone(), TEXT, false),
        (json!({"id":text["id"],"max_bytes":3}), &TEXT[..3], true),
    ] {
        assert_eq!(
            c.call("read_file_preview", p),
            json!({"data_b64":BASE64.encode(bytes),"mime":text["mime"],"size":TEXT.len(),"truncated":truncated})
        );
    }
    let dest = tmp.path().join("export");
    assert_eq!(
        c.call("export_file", json!({"id":text["id"],"dest_path":dest})),
        json!({"ok":true})
    );
    assert_eq!(fs::read(dest).unwrap(), TEXT);
    c.call("set_pinned", json!({"id":parent,"pinned":false}));
    assert!(
        c.call("evict_cache", json!({"bytes_to_free":u64::MAX}))["freed_bytes"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(c.call("status", json!({}))["pin_count"], 0);
}

#[test]
fn unconfirmed_create_preserves_the_key_without_configuring() {
    use std::io::Read;
    let tmp = tempdir().unwrap();
    let state = tmp.path().join("state");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    // Receive and keep the actual header, then disappear before the PUT ack and
    // readback. The client cannot tell whether creation succeeded.
    let peer = std::thread::spawn(move || {
        let mut captured = Vec::new();
        for method in ["GET /v1/stats", "PUT /v1/vault"] {
            let (mut socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&socket);
            let mut lines = (&mut reader).lines();
            assert!(lines.next().unwrap().unwrap().starts_with(method));
            let mut len = 0;
            for line in lines.map(Result::unwrap).take_while(|l| !l.is_empty()) {
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = n.trim().parse().unwrap();
                }
            }
            if method.starts_with("GET") {
                let stats = json!({"protocol":1,"server_version":"test","vault_initialized":false,"blob_count":0,"blob_bytes":0,"log_head":0,"log_bytes":0}).to_string();
                write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",stats.len(),stats).unwrap();
            } else {
                captured.resize(len, 0);
                reader.read_exact(&mut captured).unwrap();
            }
        }
        ssync_format::VaultHeader::from_json(&captured).unwrap()
    });
    let mut c = Client::open(&state);
    let reply = c.call(
        "init_vault",
        json!({"url":url,"token":TEST_TOKEN,"device_name":"Mac","password":"test password"}),
    );
    let header = peer.join().unwrap();
    assert_eq!(reply["unconfirmed"], true);
    assert_eq!(reply["served_vault_id"], Value::Null);
    assert!(!reply["warning"].as_str().unwrap().is_empty());
    assert_eq!(reply["vault_id"], hex::encode(header.vault_id()));
    let key = reply["recovery_key"].as_str().unwrap();
    header
        .open_with_recovery_key(&ssync_format::RecoveryKey::parse(key).unwrap())
        .unwrap();
    assert!(!c.events.iter().any(|e| e.to_string().contains(key)));
    assert_eq!(c.call("status", json!({}))["vault_state"], "not_configured");
    assert!(!state.join("header").exists());
    assert!(!state.join("store.db").exists());
}

fn lock_bypasses_stalled_update(method: &str, params: Value) {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    c.call("init_vault", config(&server));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let update = c.send(
        "update_connection",
        json!({
            "url":format!("http://{}",listener.local_addr().unwrap()),
            "token":TEST_TOKEN,"device_name":"stalled"
        }),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut held = loop {
        match listener.accept() {
            Ok((socket, _)) => break socket,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "probe did not connect");
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("probe accept: {e}"),
        }
    };
    // Darwin `accept()` on a non-blocking listener inherits `O_NONBLOCK` on the
    // accepted socket; clear it so `set_read_timeout` blocks instead of returning `WouldBlock`.
    held.set_nonblocking(false).unwrap();
    held.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut reader = BufReader::new(&held);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(line.starts_with("GET /v1/stats "), "{line}");
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
    }
    // The real FIFO worker has sent the probe. Withhold its HTTP reply until
    // lock acknowledges: no sleep-based race and no daemon/test transport shim.
    let pending = c.send(method, params);
    let start = Instant::now();
    let lock = c.send("lock", json!({}));
    loop {
        let reply = c.next_within(Duration::from_secs(5).saturating_sub(start.elapsed()));
        if reply["id"] == lock {
            assert_eq!(reply["ok"], true, "{reply}");
            break;
        }
        assert!(
            reply.get("event").is_some(),
            "reply before gate release: {reply}"
        );
    }
    assert!(start.elapsed() < Duration::from_secs(5));
    eprintln!(
        "{method}: lock acknowledged with probe reply held in {:?}",
        start.elapsed()
    );

    // A successor unlock still belongs to the FIFO, behind both old requests.
    let unlock = c.send("unlock_password", config(&server));
    while let Ok(line) = c.lines.recv_timeout(Duration::from_millis(100)) {
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert!(reply.get("event").is_some(), "FIFO overtaken: {reply}");
    }
    write!(
        held,
        "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    drop(held);
    let deadline = Instant::now() + Duration::from_secs(10);
    for expected in [update, pending, unlock] {
        loop {
            let reply = c.next_within(deadline.saturating_duration_since(Instant::now()));
            if reply.get("event").is_some() {
                continue;
            }
            assert_eq!(
                reply["id"], expected,
                "duplicate or reordered reply: {reply}"
            );
            if expected == unlock {
                assert_eq!(reply["ok"], true, "{reply}");
            } else {
                assert_eq!(reply["ok"], false, "{reply}");
                if expected == pending {
                    assert_eq!(reply["error"]["code"], "locked", "{reply}");
                }
            }
            break;
        }
    }
    // Round-trip catches duplicate replies and verifies successor state was not
    // changed by a retired background observation/focus update.
    assert_eq!(c.call("active_folder", json!({}))["folder_id"], Value::Null);
    assert_eq!(
        c.call("transfer_policy_block", json!({}))["block"],
        Value::Null
    );
}

#[test]
fn lock_bypasses_stalled_update_and_pending_policy_probe() {
    lock_bypasses_stalled_update("transfer_policy_block", json!({}));
}

#[test]
fn lock_bypasses_stalled_update_and_pending_network_class() {
    lock_bypasses_stalled_update("set_network_class", json!({"network":"offline"}));
}

#[test]
fn lock_bypasses_stalled_update_and_pending_transfer_list() {
    lock_bypasses_stalled_update("transfer_list", json!({}));
}

#[test]
fn lock_bypasses_stalled_update_and_pending_active_folder() {
    lock_bypasses_stalled_update("active_folder", json!({}));
}

#[test]
fn lock_bypasses_stalled_update_and_pending_set_active_folder() {
    lock_bypasses_stalled_update("set_active_folder", json!({"folder_id":"11".repeat(16)}));
}
