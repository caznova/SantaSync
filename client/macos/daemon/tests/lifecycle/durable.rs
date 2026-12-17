//! Durable upload queue, focus and policy through the real daemon RPC (no shims).
use super::*;
use ssync_net::Remote;

#[test]
fn one_job_limit_still_drains_multiple_groups() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    c.call("init_vault", config(&server));
    for n in 0..3 {
        enqueue(&mut c, tmp.path(), &format!("group-{n}.bin"));
    }
    assert_eq!(
        c.call("transfer_run_queue", json!({"max_jobs":1}))["done"],
        3
    );
}

#[test]
fn network_change_during_active_drain_blocks_publication() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let gate = Gate::start(&server);
    let mut c = Client::open(&tmp.path().join("state"));
    c.call("init_vault", gated_config(&server, &gate));
    c.call(
        "set_transfer_policy",
        json!({"paused":false,"wifi_lan_only":true,"windows":[]}),
    );
    c.call("set_network_class", json!({"network":"wifi"}));
    enqueue(&mut c, tmp.path(), "network.bin");
    gate.hold();
    let run = c.send("transfer_run_queue", json!({"max_jobs":1}));
    gate.wait_hit(10);
    let network = c.send("set_network_class", json!({"network":"cellular"}));
    assert_eq!(reply_fast(&mut c, &[network])[0]["ok"], true);
    gate.release();
    let result = reply_fast(&mut c, &[run]).pop().unwrap();
    assert_eq!(result["error"]["code"], "policy_blocked", "{result}");
    assert_eq!(
        c.call("transfer_policy_block", json!({}))["block"],
        "network"
    );
    assert!(
        c.call("list_children", json!({}))["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn durable_queue_policy_focus_and_source_rebind() {
    let tmp = tempdir().unwrap();
    let state = tmp.path().join("state");
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&state);
    c.call("init_vault", config(&server));
    let dir = c.call("create_folder", json!({"name":"Q"}))["id"].clone();
    let a = tmp.path().join("a.bin");
    let b = tmp.path().join("b.bin");
    let plain: Vec<u8> = (0..3000).map(|i| (i % 251) as u8).collect();
    fs::write(&a, &plain).unwrap();
    fs::write(&b, b"second").unwrap();
    // Focus: folders only, session-scoped; invalid ids are refused.
    c.call("set_active_folder", json!({"folder_id":dir}));
    assert_eq!(c.call("active_folder", json!({}))["folder_id"], dir);
    c.call("set_active_folder", json!({"folder_id":null}));
    assert_eq!(c.call("active_folder", json!({}))["folder_id"], Value::Null);
    c.call("set_active_folder", json!({"folder_id":dir}));
    c.call("set_active_folder", json!({}));
    assert_eq!(c.call("active_folder", json!({}))["folder_id"], Value::Null);
    assert_eq!(
        c.request("set_active_folder", json!({"folder_id":"zz"}))["error"]["code"],
        "invalid_argument"
    );
    let ja = c.call(
        "transfer_enqueue",
        json!({"local_path":a,"parent_id":dir,"name":"a.bin"}),
    );
    let jb = c.call(
        "transfer_enqueue",
        json!({"local_path":b,"parent_id":dir,"name":"b.bin"}),
    );
    assert_eq!(ja["state"], "queued");
    // Source association lives only in a separate encrypted file, never plaintext.
    let db = fs::read(state.join("transfer-sources.db")).unwrap();
    assert!(!db.windows(5).any(|w| w == b"a.bin") && !db.windows(5).any(|w| w == b"b.bin"));
    assert_eq!(
        fs::metadata(state.join("transfer-sources.db"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    // Policy: paused blocks with typed policy_blocked and does not start a job.
    c.call(
        "set_transfer_policy",
        json!({"paused":true,"wifi_lan_only":false,"windows":[]}),
    );
    assert_eq!(
        c.call("transfer_policy_block", json!({}))["block"],
        "paused"
    );
    let blocked = c.request("transfer_run_queue", json!({}));
    assert_eq!(blocked["error"]["code"], "policy_blocked", "{blocked}");
    let listed = c.call("transfer_list", json!({}));
    assert!(
        listed["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|j| j["state"] == "queued")
    );
    // Wi-Fi/LAN only reapplies against the reported network class.
    c.call(
        "set_transfer_policy",
        json!({"paused":false,"wifi_lan_only":true,"windows":[]}),
    );
    c.call("set_network_class", json!({"network":"cellular"}));
    assert_eq!(
        c.call("transfer_policy_block", json!({}))["block"],
        "network"
    );
    assert_eq!(
        c.request("transfer_run_queue", json!({}))["error"]["code"],
        "policy_blocked"
    );
    c.call("set_network_class", json!({"network":"wifi"}));
    assert_eq!(
        c.call("transfer_policy_block", json!({}))["block"],
        Value::Null
    );
    // The source of job b is replaced behind the queue's back: that job alone fails.
    fs::remove_file(&b).unwrap();
    fs::write(&b, b"swapped-contents").unwrap();
    // Actual process death: queue and source identities survive in encrypted stores.
    c.child.0.kill().unwrap();
    assert!(!c.child.0.wait().unwrap().success());
    drop(c);
    let mut c = Client::open(&state);
    c.call("unlock_password", config(&server));
    c.call(
        "set_transfer_policy",
        json!({"paused":false,"wifi_lan_only":true,"windows":[]}),
    );
    c.call("set_network_class", json!({"network":"wifi"}));
    let run = c.call("transfer_run_queue", json!({}));
    let jobs = run["jobs"].as_array().unwrap();
    let state_of = |id: &Value| jobs.iter().find(|j| j["id"] == id["id"]).unwrap()["state"].clone();
    assert_eq!(state_of(&ja), "done", "{run}");
    assert_eq!(state_of(&jb), "failed", "{run}");
    let items = c.call("list_children", json!({"parent_id":dir}))["items"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["name"], "a.bin");
    let id = items[0]["id"].clone();
    c.call("clear_cache", json!({}));
    let read = c.call("read_file_preview", json!({"id":id}));
    assert_eq!(read["data_b64"], data_encoding::BASE64.encode(&plain));
    // Source reselection starts a new job rather than reusing the failed row's receipts.
    let replacement = c.call(
        "transfer_enqueue",
        json!({"local_path":b,"parent_id":dir,"name":"b.bin"}),
    );
    assert_ne!(replacement["id"], jb["id"]);
    c.call("transfer_remove", json!({"job_id":jb["id"]}));
    let run = c.call("transfer_run_queue", json!({}));
    assert_eq!(run["done"], 1, "{run}");
    let id = &run["jobs"][0]["node_id"];
    assert_eq!(
        c.call("read_file_preview", json!({"id":id}))["data_b64"],
        data_encoding::BASE64.encode(b"swapped-contents")
    );
    c.eof();
}

const ROOT: &str = "00000000000000000000000000000000";
const SOURCE_DB: &str = "transfer-sources.db";

fn assert_sources_gone(state: &Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        assert!(
            !state.join(format!("{SOURCE_DB}{suffix}")).exists(),
            "leftover {suffix}"
        );
    }
}

#[test]
fn durable_reset_erases_sources_locked_and_unlocked() {
    let tmp = tempdir().unwrap();
    let state = tmp.path().join("state");
    let server = TestServer::start().unwrap();
    let next_server = TestServer::start().unwrap();
    let mut c = Client::open(&state);
    c.call("init_vault", config(&server));
    assert_eq!(enqueue(&mut c, tmp.path(), "old.bin"), 1);
    c.call("lock", json!({}));
    for suffix in ["-wal", "-shm", "-journal"] {
        fs::write(state.join(format!("{SOURCE_DB}{suffix}")), b"sidecar").unwrap();
    }
    c.call("reset", json!({}));
    assert_sources_gone(&state);
    // Leftover sidecar alone simulates interruption after the main DB was removed.
    fs::write(state.join(format!("{SOURCE_DB}-journal")), b"leftover").unwrap();
    c.call("configure_and_join", config(&server));
    assert_sources_gone(&state);
    assert!(
        c.call("transfer_list", json!({}))["jobs"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(enqueue(&mut c, tmp.path(), "rejoined.bin"), 1);
    c.call("reset", json!({}));
    assert_sources_gone(&state);
    c.call("init_vault", config(&next_server));
    assert_eq!(enqueue(&mut c, tmp.path(), "new.bin"), 1);
    assert_eq!(c.call("transfer_run_queue", json!({}))["done"], 1);
    c.eof();
}

fn source_key(c: &mut Client) -> ssync_format::LocalKey {
    let key = c.call("export_session_key", json!({}));
    let key = data_encoding::BASE64
        .decode(key["session_key_b64"].as_str().unwrap().as_bytes())
        .unwrap();
    ssync_format::MasterKey::from_bytes(&key.try_into().unwrap()).local_key()
}

fn source_db_for_test(state: &Path, key: &ssync_format::LocalKey) -> rusqlite::Connection {
    ssync_core::open_encrypted(
        &state.canonicalize().unwrap().join(SOURCE_DB),
        key,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
    )
    .unwrap()
    .unwrap()
}

#[test]
fn durable_discards_uncommitted_intent_and_refuses_unusable_store_before_enqueue() {
    let tmp = tempdir().unwrap();
    let state = tmp.path().join("state");
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&state);
    c.call("init_vault", config(&server));
    let key = source_key(&mut c);
    let existing = enqueue(&mut c, tmp.path(), "existing.bin");
    c.eof();

    let db = source_db_for_test(&state, &key);
    // Host committed the intent, but Core never received the enqueue.
    db.execute_batch("INSERT INTO enqueue_intent SELECT job,path,dev,ino,size,mtime_s,mtime_ns,ctime_s,ctime_ns FROM sources;").unwrap();
    drop(db);
    let mut c = Client::open(&state);
    c.call("unlock_password", config(&server));
    let next = enqueue(&mut c, tmp.path(), "next.bin");
    assert_ne!(existing, next);
    c.eof();
    let db = source_db_for_test(&state, &key);
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM enqueue_intent", [], |r| r
            .get::<_, u32>(0))
            .unwrap(),
        0
    );
    drop(db);

    fs::write(state.join(SOURCE_DB), b"not the association database").unwrap();
    let mut c = Client::open(&state);
    c.call("unlock_password", config(&server));
    let path = tmp.path().join("refused.bin");
    fs::write(&path, b"never queued").unwrap();
    let reply = c.request(
        "transfer_enqueue",
        json!({"local_path":path,"parent_id":ROOT,"name":"refused.bin"}),
    );
    assert_eq!(reply["ok"], false, "{reply}");
    let list = c.call("transfer_list", json!({}));
    assert_eq!(list["jobs"].as_array().unwrap().len(), 2);
    c.eof();
}

#[test]
fn durable_recovers_committed_enqueue_and_prunes_committed_remove_after_reopen() {
    let tmp = tempdir().unwrap();
    let state = tmp.path().join("state");
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&state);
    c.call("init_vault", config(&server));
    let key = source_key(&mut c);
    let id = enqueue(&mut c, tmp.path(), "intent.bin");
    c.eof();
    // Reconstruct the exact durable boundary: Core committed, host association did not.
    let db = source_db_for_test(&state, &key);
    db.execute_batch("INSERT INTO enqueue_intent SELECT 0,path,dev,ino,size,mtime_s,mtime_ns,ctime_s,ctime_ns FROM sources; DELETE FROM sources;").unwrap();
    drop(db);
    let mut c = Client::open(&state);
    c.call("unlock_password", config(&server));
    assert_eq!(c.call("transfer_run_queue", json!({}))["done"], 1);
    assert_eq!(c.call("transfer_list", json!({}))["jobs"][0]["id"], id);
    // Keep a copy of a queued association to reconstruct Core-first removal.
    let removed = enqueue(&mut c, tmp.path(), "remove.bin");
    let db = source_db_for_test(&state, &key);
    db.execute(
        "CREATE TABLE prior AS SELECT * FROM sources WHERE job=?1",
        [removed.as_u64().unwrap()],
    )
    .unwrap();
    drop(db);
    c.call("transfer_remove", json!({"job_id":removed}));
    c.eof();
    let db = source_db_for_test(&state, &key);
    db.execute_batch("INSERT INTO sources SELECT * FROM prior; DROP TABLE prior;")
        .unwrap();
    drop(db);
    let mut c = Client::open(&state);
    c.call("unlock_password", config(&server));
    assert_eq!(c.call("transfer_run_queue", json!({}))["done"], 0);
    c.eof();
    let db = source_db_for_test(&state, &key);
    for table in ["sources", "enqueue_intent"] {
        assert_eq!(
            db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r
                .get::<_, u32>(0))
                .unwrap(),
            0
        );
    }
}
fn gated_config(server: &TestServer, gate: &Gate) -> Value {
    let mut config = config(server);
    config["url"] = json!(gate.url);
    config
}
fn enqueue(c: &mut Client, dir: &Path, name: &str) -> Value {
    let source = dir.join(name);
    fs::write(&source, vec![0x5a; 100_400]).unwrap();
    c.call(
        "transfer_enqueue",
        json!({"local_path":source,"parent_id":ROOT,"name":name}),
    )["id"]
        .clone()
}
fn reply_fast(c: &mut Client, ids: &[u64]) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut replies = Vec::new();
    while replies.len() < ids.len() {
        let reply = c.next_within(deadline.saturating_duration_since(Instant::now()));
        if reply.get("event").is_some() {
            c.events.push(reply);
        } else {
            assert!(ids.contains(&reply["id"].as_u64().unwrap()), "{reply}");
            replies.push(reply);
        }
    }
    replies.sort_by_key(|v| v["id"].as_u64().unwrap());
    replies
}

fn lifecycle_during_stalled_blob(action: &str) {
    let tmp = tempdir().unwrap();
    let state = tmp.path().join("state");
    let server = TestServer::start().unwrap();
    let gate = Gate::start(&server);
    let config = gated_config(&server, &gate);
    let mut c = Client::open(&state);
    c.call("init_vault", config.clone());
    enqueue(&mut c, tmp.path(), "stalled.bin");
    gate.hold();
    let run = c.send("transfer_run_queue", json!({}));
    gate.wait_hit(10);
    let head = server
        .store()
        .read_log(0, 1, ssync_net::MAX_LOG_PAGE_BYTES)
        .unwrap()
        .head_seq;
    match action {
        "lock" => {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let lock = c.send("lock", json!({}));
            let mut unlock = None;
            let mut lock_ok = false;
            let mut unlock_ok = false;
            let mut run_reply = None;
            // Collect successful lock, unlock, and the cancelled run reply in any valid order
            // under one deadline before releasing the gate.
            while !lock_ok || !unlock_ok || run_reply.is_none() {
                let remaining = deadline
                    .checked_duration_since(std::time::Instant::now())
                    .expect(
                        "timed out waiting for lock, unlock, and cancelled run before gate release",
                    );
                let v = c.next_within(remaining);
                if v["id"] == lock {
                    assert!(!lock_ok, "duplicate lock reply");
                    assert_eq!(v["ok"], true, "{v}");
                    lock_ok = true;
                    unlock = Some(c.send("unlock_password", config.clone()));
                } else if unlock.as_ref().is_some_and(|id| v["id"] == *id) {
                    assert!(!unlock_ok, "duplicate unlock reply");
                    assert_eq!(v["ok"], true, "{v}");
                    unlock_ok = true;
                } else if v["id"] == run {
                    assert!(run_reply.replace(v).is_none(), "duplicate run reply");
                } else {
                    assert!(v.get("event").is_some(), "{v}");
                }
            }
            let old = run_reply.expect("cancelled run reply before gate release");
            assert_eq!(old["error"]["code"], "cancelled", "{old}");
            gate.release();
        }
        "shutdown" => {
            let shutdown = c.send("shutdown", json!({}));
            loop {
                let v = c.next_within(Duration::from_secs(5));
                if v["id"] == shutdown {
                    assert_eq!(v["ok"], true, "{v}");
                    break;
                }
                assert!(v.get("event").is_some() || v["id"] == run, "{v}");
            }
            c.wait_exit();
        }
        "eof" => c.eof(),
        "kill" => {
            c.child.0.kill().unwrap();
            assert!(!c.child.0.wait().unwrap().success());
        }
        _ => unreachable!(),
    }
    gate.release();
    let late_status = gate
        .blob_replies
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    assert!(
        (200..300).contains(&late_status),
        "late blob: {late_status}"
    );
    // Samples the append-only log head once after upstream 2xx and before recovery;
    // proves no log head advance at the pre-recovery check, not a general proof of no late writes.
    assert_eq!(
        server
            .store()
            .read_log(0, 1, ssync_net::MAX_LOG_PAGE_BYTES)
            .unwrap()
            .head_seq,
        head
    );
    if action != "lock" {
        c = Client::open(&state);
        c.call("unlock_password", config);
    }
    let list = c.call("transfer_list", json!({}));
    // Core adopts a persisted Running row on the next run, not on list/unlock.
    assert!(
        matches!(
            list["jobs"][0]["state"].as_str(),
            Some("queued" | "running")
        ),
        "{list}"
    );
    assert_eq!(c.call("transfer_run_queue", json!({}))["done"], 1);
    c.eof();
}

#[test]
fn durable_reset_retires_a_stalled_driver() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let gate = Gate::start(&server);
    let mut c = Client::open(&tmp.path().join("state"));
    c.call("init_vault", gated_config(&server, &gate));
    enqueue(&mut c, tmp.path(), "reset-stalled.bin");
    gate.hold();
    let run = c.send("transfer_run_queue", json!({}));
    gate.wait_hit(10);
    let reset = c.send("reset", json!({}));
    // Both responses must arrive while PUT remains held. Sorting also exposes
    // duplicate run replies rather than accepting them as the reset response.
    let replies = reply_fast(&mut c, &[run, reset]);
    assert_eq!(replies[0]["id"], run);
    assert_eq!(replies[0]["error"]["code"], "cancelled");
    assert_eq!(replies[1]["id"], reset);
    assert_eq!(replies[1]["ok"], true);
    gate.release();
    let status = gate
        .blob_replies
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    assert!((200..300).contains(&status));
    // Round trips reject any extra reply; deterministic unit schedules also
    // drain the retired lane to completion and check the exact reply count.
    assert_eq!(c.call("status", json!({}))["vault_state"], "not_configured");
    c.call("status", json!({}));
    c.eof();
}

#[test]
fn durable_lock_retires_a_stalled_driver() {
    lifecycle_during_stalled_blob("lock");
}
#[test]
fn durable_shutdown_retires_a_stalled_driver() {
    lifecycle_during_stalled_blob("shutdown");
}
#[test]
fn durable_eof_retires_a_stalled_driver() {
    lifecycle_during_stalled_blob("eof");
}
#[test]
fn durable_process_death_during_put_leaves_a_runnable_source() {
    lifecycle_during_stalled_blob("kill");
}

#[test]
fn durable_live_pause_network_and_focus_do_not_wait_for_put() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let gate = Gate::start(&server);
    let mut c = Client::open(&tmp.path().join("state"));
    c.call("init_vault", gated_config(&server, &gate));
    let focus = c.call("create_folder", json!({"name":"Focus"}))["id"].clone();
    enqueue(&mut c, tmp.path(), "policy.bin");
    gate.hold();
    let run = c.send("transfer_run_queue", json!({}));
    gate.wait_hit(10);
    let ids = [
        c.send("set_active_folder", json!({"folder_id":focus})),
        c.send("set_network_class", json!({"network":"cellular"})),
        c.send(
            "set_transfer_policy",
            json!({"paused":true,"wifi_lan_only":true,"windows":[]}),
        ),
    ];
    assert!(reply_fast(&mut c, &ids).iter().all(|v| v["ok"] == true));
    gate.release();
    let stopped = reply_fast(&mut c, &[run]).pop().unwrap();
    assert_eq!(stopped["error"]["code"], "policy_blocked", "{stopped}");
    assert_eq!(c.call("active_folder", json!({}))["folder_id"], focus);
    assert_eq!(
        c.call("transfer_list", json!({}))["jobs"][0]["state"],
        "queued"
    );
    c.call(
        "set_transfer_policy",
        json!({"paused":false,"wifi_lan_only":true,"windows":[]}),
    );
    assert_eq!(
        c.call("transfer_policy_block", json!({}))["block"],
        "network"
    );
    c.call("set_network_class", json!({"network":"lan"}));
    assert_eq!(c.call("transfer_run_queue", json!({}))["done"], 1);
    c.eof();
}

#[test]
fn durable_remove_done_job_does_not_undercount_active_run() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let gate = Gate::start(&server);
    let mut c = Client::open(&tmp.path().join("state"));
    c.call("init_vault", gated_config(&server, &gate));
    let completed = enqueue(&mut c, tmp.path(), "completed.bin");
    assert_eq!(c.call("transfer_run_queue", json!({}))["done"], 1);
    let active = enqueue(&mut c, tmp.path(), "active.bin");

    gate.hold();
    let run = c.send("transfer_run_queue", json!({"max_jobs":1}));
    gate.wait_hit(10);
    let remove = c.send("transfer_remove", json!({"job_id":completed}));
    let fence = c.send("active_folder", json!({}));
    assert_eq!(reply_fast(&mut c, &[fence])[0]["ok"], true);
    gate.release();

    assert_eq!(reply_fast(&mut c, &[remove])[0]["ok"], true);
    let result = reply_fast(&mut c, &[run]).pop().unwrap();
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["result"]["done"], 1, "{result}");
    assert_eq!(
        result["result"]["jobs"][0]["state"], "done",
        "active job {active}"
    );
    c.eof();
}

#[test]
fn durable_cancel_settles_target_before_redriving_sibling() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let gate = Gate::start(&server);
    let mut c = Client::open(&tmp.path().join("state"));
    c.call("init_vault", gated_config(&server, &gate));
    let target = enqueue(&mut c, tmp.path(), "target.bin");
    let sibling = enqueue(&mut c, tmp.path(), "sibling.bin");
    gate.hold();
    let run = c.send("transfer_run_queue", json!({"max_jobs":1}));
    gate.wait_hit(10);
    let cancel = c.send("transfer_cancel", json!({"job_id":target}));
    // Round trip a FIFO operation after dispatch saw cancel before letting Core settle the PUT.
    let fence = c.send("active_folder", json!({}));
    assert_eq!(reply_fast(&mut c, &[fence])[0]["ok"], true);
    gate.release();
    assert_eq!(reply_fast(&mut c, &[cancel])[0]["ok"], true);
    let result = reply_fast(&mut c, &[run]).pop().unwrap();
    assert_eq!(result["result"]["done"], 1, "{result}");
    let jobs = result["result"]["jobs"].as_array().unwrap();
    let state_of = |id: &Value| &jobs.iter().find(|j| &j["id"] == id).unwrap()["state"];
    assert_eq!(state_of(&target), "cancelled");
    assert_eq!(state_of(&sibling), "done");
    c.eof();
}

#[test]
fn durable_upload_obeys_rate_limit_reapplied_after_unlock() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let gate = Gate::start(&server);
    let config = gated_config(&server, &gate);
    let mut c = Client::open(&tmp.path().join("state"));
    c.call("init_vault", config.clone());
    enqueue(&mut c, tmp.path(), "rate.bin");
    c.call(
        "set_transfer_limits",
        json!({"max_upload_bps":1,"max_download_bps":0}),
    );
    c.call("lock", json!({}));
    c.call("unlock_password", config);
    let run = c.send("transfer_run_queue", json!({}));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let list = c.call("transfer_list", json!({}));
        match list["jobs"][0]["state"].as_str().unwrap() {
            "running" => break,
            "queued" => assert!(Instant::now() < deadline, "driver did not start"),
            _ => panic!("rate limited job reached terminal state: {list}"),
        }
    }
    assert!(matches!(
        gate.hits.recv_timeout(Duration::from_millis(300)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    let limits = c.send(
        "set_transfer_limits",
        json!({"max_upload_bps":0,"max_download_bps":0}),
    );
    let replies = reply_fast(&mut c, &[run, limits]);
    assert_eq!(replies[0]["result"]["done"], 1, "{replies:?}");
    assert_eq!(replies[1]["ok"], true);
    gate.wait_hit(5);
    c.eof();
}
