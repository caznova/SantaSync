use super::*;
use ssync_net::{CallKind, GcMode, Remote, StorageFeatures};
use std::io::Read;

#[test]
fn plans_and_bootstrap_consent() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut owner = Client::open(&tmp.path().join("owner"));
    owner.call("init_vault", config(&server));
    let rpc = |c: &mut Client, method| c.call(method, json!({}));
    assert_eq!(
        rpc(&mut owner, "storage_features"),
        json!({"supported":false})
    );
    assert_eq!(
        rpc(&mut owner, "gc_declare"),
        json!({"outcome":"unsupported"})
    );
    let store = server.store();
    for mode in [None, Some(GcMode::Sweep), Some(GcMode::Plan)] {
        store.set_storage_features(Some(StorageFeatures {
            checkpoint: true,
            max_checkpoint_bytes: Some(16 << 20),
            gc: mode,
        }));
        assert_eq!(
            rpc(&mut owner, "storage_features"),
            json!({"supported":true,"checkpoint":true,"max_checkpoint_bytes":16<<20,"gc":mode.map(|v|v.to_string()),"gc_sweep":mode==Some(GcMode::Sweep)})
        );
    }
    owner.call("create_folder", json!({"name":"published"}));
    assert_eq!(
        rpc(&mut owner, "publish_checkpoint"),
        json!({"outcome":"published","seq":1})
    );
    let id = ssync_format::blob_id(b"orphan");
    store.put_blob(&id, b"orphan").unwrap();
    let report = rpc(&mut owner, "gc_declare");
    assert!(report["epoch"].is_u64() && report["expires_at"].is_u64());
    assert_eq!(report["plan"].as_str().unwrap().len(), 32);
    assert_eq!(
        report,
        json!({"plan":report["plan"],"state":"report","head":1,"declared_ids":0,"pages":0,"digest":blake3::hash(&[]).to_hex().to_string(),"candidate_count":1,"candidate_bytes":6,"candidates_truncated":false,"candidates":[{"id":hex::encode(id),"bytes":6}],"sweepable":false,"reason":"legacy_v1","marked_ids":0,"epoch":report["epoch"],"expires_at":report["expires_at"],"not_before":null,"manifest_digest":report["digest"]})
    );
    assert_eq!(
        rpc(&mut owner, "gc_declare_discard"),
        json!({"discarded":true})
    );
    for trust in [false, true] {
        let mut joiner = Client::open(&tmp.path().join(format!("join{trust}")));
        let mut p = config(&server);
        p["trust_checkpoint"] = json!(trust);
        let before = store.call_count(CallKind::GetCheckpoint);
        assert_eq!(joiner.call("configure_and_join", p), json!({"head_seq":1}));
        assert_eq!(store.call_count(CallKind::GetCheckpoint) > before, trust);
        assert_eq!(
            rpc(&mut joiner, "checkpoint_trust"),
            json!({"trusted":trust})
        );
        rpc(&mut joiner, "lock");
        assert_eq!(
            rpc(&mut joiner, "checkpoint_trust"),
            json!({"trusted":false})
        );
        assert_eq!(
            joiner.request("gc_declare_discard", json!({}))["error"]["code"],
            "locked"
        );
    }
}

#[test]
fn managed_preview_confirm_and_local_journal() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    c.call("init_vault", config(&server));
    let manifest = json!({"manifest":"aa".repeat(32)});
    assert_eq!(
        c.call("managed_sweep_preview", json!({})),
        json!({"supported":false})
    );
    for method in ["managed_sweep_confirm", "managed_sweep_cancel"] {
        assert_eq!(
            c.request(method, json!({"manifest":""}))["error"]["code"],
            "invalid_argument"
        );
    }
    assert_eq!(
        c.call("managed_sweep_confirm", manifest.clone()),
        json!({"outcome":"unsupported"})
    );
    c.call("lock", json!({}));
    for method in [
        "managed_sweep_preview",
        "managed_sweep_pending",
        "managed_sweep_confirm",
        "managed_sweep_cancel",
    ] {
        assert_eq!(
            c.request(method, manifest.clone())["error"]["code"],
            "locked"
        );
    }
    c.call("unlock_password", config(&server));
    let pending = c.call("managed_sweep_pending", json!({}));
    let row = &pending["items"][0];
    assert_eq!(row["manifest"], manifest["manifest"]);
    assert!(row["created_s"].is_i64());
    assert_eq!(row["request_id"].as_str().unwrap().len(), 64);
    assert_eq!(
        c.call("managed_sweep_cancel", manifest.clone()),
        json!({"cancelled":true,"manifest":row["manifest"],"request_id":row["request_id"]})
    );
    assert_eq!(
        c.call("managed_sweep_pending", json!({})),
        json!({"items":[]})
    );
    let store = server.store();
    store.set_managed_enabled(true);
    assert_eq!(
        c.call("managed_sweep_confirm", manifest),
        json!({"outcome":"absent"})
    );
    let target = "01".repeat(32);
    let r = store.managed_reserve(&target, 7).unwrap();
    let r = store.managed_abort(&r.id, r.generation).unwrap();
    store.set_managed_abandoned(true);
    let m = c.call("managed_sweep_preview", json!({}));
    assert_eq!(
        m,
        json!({"supported":true,"manifest":m["manifest"],"sealed_at":m["sealed_at"],"total_bytes":7,"entries":[{"id":r.id,"generation":r.generation,"state":"released","length":7}]})
    );
    let confirm = json!({"manifest":m["manifest"]});
    store.set_managed_abandoned(false);
    assert_eq!(
        c.call("managed_sweep_confirm", confirm.clone()),
        json!({"outcome":"grace_pending"})
    );
    let pending = c.call("managed_sweep_pending", json!({}));
    store.set_managed_abandoned(true);
    let done = c.call("managed_sweep_confirm", confirm.clone());
    assert!(done["receipt"]["reclaimed_at"].is_u64());
    assert_eq!(
        done,
        json!({"outcome":"done","receipt":{"manifest":m["manifest"],"request":pending["items"][0]["request_id"],"reclaimed_at":done["receipt"]["reclaimed_at"],"reclaimed_bytes":7,"entries":[{"id":r.id,"target":target,"generation":r.generation,"length":7}]}})
    );
    assert_eq!(
        c.call("managed_sweep_confirm", confirm),
        json!({"outcome":"executed"})
    );
    assert_eq!(
        c.call("managed_sweep_pending", json!({})),
        json!({"items":[]})
    );
}

fn freeze_gc_retry(c: &mut Client, server: &TestServer, setup: &Value) -> Value {
    c.call("init_vault", setup.clone());
    let store = server.store();
    store.set_storage_features(Some(StorageFeatures {
        checkpoint: true,
        max_checkpoint_bytes: Some(16 << 20),
        gc: Some(GcMode::Plan),
    }));
    c.call("create_folder", json!({"name":"kept"}));
    let foreign = store
        .gc_create_plan(
            &"f".repeat(32),
            store.log_head().unwrap(),
            &store.get_vault().unwrap().unwrap().etag,
            "current-only",
        )
        .unwrap();
    assert_eq!(
        c.request("gc_declare", json!({}))["error"]["code"],
        "protocol"
    );
    store
        .gc_seal_plan(&foreign.plan, 0, 0, &blake3::hash(&[]).to_hex())
        .unwrap();
    let a = c.call("gc_declare_pending", json!({}))["pending"].clone();
    assert_eq!(a["head"], 1);
    assert_eq!(a["request_id"].as_str().unwrap().len(), 32);
    a
}

#[test]
fn lock_overtakes_gc_retry_with_reply_held() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let gate = Gate::start_with_gc_gate(&server, true);
    let mut c = Client::open(&tmp.path().join("state"));
    let mut setup = config(&server);
    setup["url"] = json!(gate.url);
    let a = freeze_gc_retry(&mut c, &server, &setup);
    let store = server.store();
    let statuses = store.call_count(CallKind::GcStatus);
    gate.hold();
    let retry = c.send("gc_declare_retry", a.clone());
    gate.wait_gc_create();
    let lock = c.send("lock", json!({}));
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut retry_cancelled = false;
    loop {
        let r = c.next_within(deadline.saturating_duration_since(Instant::now()));
        if r.get("event").is_some() {
            continue;
        }
        if r["id"] == retry {
            assert!(!retry_cancelled);
            assert_eq!(r["error"]["code"], "cancelled");
            retry_cancelled = true;
            continue;
        }
        assert_eq!(r["id"], lock);
        assert_eq!(r["result"]["locked"], true);
        break;
    }
    gate.release();
    if !retry_cancelled {
        assert_eq!(c.reply_to(retry)["error"]["code"], "cancelled");
    }
    assert_eq!(store.call_count(CallKind::GcStatus), statuses);
    assert_eq!(c.call("status", json!({}))["vault_state"], "locked");
    c.call("unlock_password", setup);
    assert_eq!(c.call("gc_declare_pending", json!({}))["pending"], a);
}

#[test]
fn gc_retry_cancels_while_create_reply_is_held() {
    assert_stalled_gc_retry_cancels(false);
}

#[test]
fn queued_lock_drains_gc_retry_while_create_reply_is_held() {
    assert_stalled_gc_retry_cancels(true);
}

fn assert_stalled_gc_retry_cancels(queue_barrier: bool) {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let gate = Gate::start_with_gc_gate(&server, true);
    let mut c = Client::open(&tmp.path().join("state"));
    let mut setup = config(&server);
    setup["url"] = json!(gate.url);
    let frozen = freeze_gc_retry(&mut c, &server, &setup);
    let store = server.store();
    let calls = || {
        use CallKind::*;
        [Features, GcCreate, GcStatus, GcMarks, GcSeal, GcCandidates].map(|k| store.call_count(k))
    };
    let [features, creates, statuses, marks, seals, candidates] = calls();
    let dispatched = [
        features + 1,
        creates + 1,
        statuses,
        marks,
        seals,
        candidates,
    ];
    gate.hold();
    let retry = c.send("gc_declare_retry", frozen.clone());
    let mut held = gate.wait_gc_create();
    assert_eq!(held.status, 201, "the server must have accepted create");
    assert_eq!(held.request["request_id"], frozen["request_id"]);
    assert_eq!(held.request["head"], frozen["head"]);
    assert_eq!(calls(), dispatched);
    eprintln!("Server accepted the frozen create; its HTTP 201 is held (barrier={queue_barrier})");

    // Pending is a local read, but dispatch treats it as a FIFO barrier. Sending
    // it before lock makes the worker drain retry, not just let lock bypass it.
    let barrier = queue_barrier.then(|| c.send("gc_declare_pending", json!({})));
    let lock = c.send("lock", json!({}));
    let deadline = Instant::now() + Duration::from_secs(3);
    let (mut retry_done, mut barrier_done, mut lock_done) = (false, barrier.is_none(), false);
    while !(retry_done && barrier_done && lock_done) {
        let reply = c
            .try_next_within(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|e| {
                panic!(
                    "while HTTP 201 was still held: retry cancelled={retry_done}, \
                     FIFO barrier drained={barrier_done}, lock completed={lock_done}: {e}"
                )
            });
        if reply.get("event").is_some() {
            continue;
        }
        let id = reply["id"].as_u64().unwrap();
        if id == retry {
            assert!(!retry_done);
            assert_eq!(reply["ok"], false);
            assert_eq!(reply["error"]["code"], "cancelled");
            retry_done = true;
        } else if Some(id) == barrier {
            assert!(retry_done && !barrier_done);
            assert_eq!(reply["ok"], true);
            assert_eq!(reply["result"]["pending"], frozen);
            barrier_done = true;
        } else {
            assert_eq!(id, lock);
            assert!(barrier_done && !lock_done);
            assert_eq!(reply["ok"], true);
            assert_eq!(reply["result"]["locked"], true);
            lock_done = true;
        }
    }

    // A cancelled RPC alone is insufficient: the request's connection must
    // close while the peer is still withholding the response.
    held.client
        .set_read_timeout(Some(
            deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1)),
        ))
        .unwrap();
    match held.client.read(&mut [0]) {
        Ok(0) => {}
        Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {}
        other => panic!("cancelled retry left the held connection open: {other:?}"),
    }
    drop(held);
    assert_eq!(
        calls(),
        dispatched,
        "no GC calls after the ambiguous create"
    );
    assert_eq!(c.call("status", json!({}))["vault_state"], "locked");
    for (method, params) in [
        ("export_session_key", json!({})),
        ("gc_declare_pending", json!({})),
        ("gc_declare_retry", frozen.clone()),
    ] {
        let reply = c.request(method, params);
        assert_eq!(reply["error"]["code"], "locked", "{method}");
        assert!(
            reply.get("result").is_none(),
            "{method} returned locked data"
        );
    }
    c.call("unlock_password", setup);
    assert_eq!(c.call("gc_declare_pending", json!({}))["pending"], frozen);
    assert_eq!(calls(), dispatched, "unlock/display must not resume GC");

    gate.release();
    assert_eq!(c.call("gc_declare_pending", json!({}))["pending"], frozen);
    assert_eq!(
        calls(),
        dispatched,
        "releasing the old reply must not resume GC"
    );
    // Only an explicit retry can settle the original server plan.
    let expected_plan = hex::encode(
        &blake3::hash(frozen["request_id"].as_str().unwrap().as_bytes()).as_bytes()[..16],
    );
    let report = c.call("gc_declare_retry", frozen.clone());
    assert_eq!(report["plan"], expected_plan);
    assert_eq!(report["head"], frozen["head"]);
    assert_eq!(report["manifest_digest"], frozen["manifest"]);
    assert_eq!(
        c.call("gc_declare_pending", json!({})),
        json!({"pending":null})
    );
}

#[test]
fn queued_lock_cancels_fresh_gc_declare_while_create_reply_is_held() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let gate = Gate::start_with_gc_gate(&server, true);
    let mut c = Client::open(&tmp.path().join("state"));
    let mut setup = config(&server);
    setup["url"] = json!(gate.url);
    c.call("init_vault", setup.clone());
    let store = server.store();
    store.set_storage_features(Some(StorageFeatures {
        checkpoint: true,
        max_checkpoint_bytes: Some(16 << 20),
        gc: Some(GcMode::Plan),
    }));
    let path = tmp.path().join("kept.txt");
    fs::write(&path, b"live blob to mark").unwrap();
    c.call("upload_file", json!({"local_path":path,"thumbnails":false}));
    let preview = c.call("gc_live_preview", json!({}));
    assert_eq!(preview["live_ids"], 1);
    assert_eq!(
        c.call("gc_declare_pending", json!({}))["pending"],
        Value::Null
    );

    let calls = || {
        use CallKind::*;
        [Features, GcCreate, GcStatus, GcMarks, GcSeal, GcCandidates].map(|k| store.call_count(k))
    };
    let [features, creates, statuses, marks, seals, candidates] = calls();
    let dispatched = [
        features + 1,
        creates + 1,
        statuses,
        marks,
        seals,
        candidates,
    ];
    gate.hold();
    let declare = c.send("gc_declare", json!({}));
    let mut held = gate.wait_gc_create();
    assert_eq!(
        held.status, 201,
        "the server must have accepted fresh create"
    );
    assert_eq!(held.request["head"], preview["cursor"]);
    assert_eq!(held.request["request_id"].as_str().unwrap().len(), 32);
    assert_eq!(calls(), dispatched);
    eprintln!(
        "Server accepted fresh GC create; withholding HTTP 201 before queuing barrier and lock"
    );

    // Pending is a FIFO barrier: lock cannot merely overtake the declaration.
    let barrier = c.send("gc_declare_pending", json!({}));
    let lock = c.send("lock", json!({}));
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut reply = |id, step| loop {
        let r = c
            .try_next_within(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|e| panic!("waiting for {step} with fresh HTTP 201 still held: {e}"));
        if r.get("event").is_none() {
            assert_eq!(r["id"], id, "FIFO reply for {step}: {r}");
            break r;
        }
    };
    let cancelled = reply(declare, "fresh declare cancellation");
    assert_eq!(cancelled["ok"], false);
    assert_eq!(cancelled["error"]["code"], "cancelled");
    let pending = reply(barrier, "pending barrier");
    assert_eq!(pending["ok"], true);
    let frozen = &pending["result"]["pending"];
    assert_eq!(frozen["request_id"], held.request["request_id"]);
    assert_eq!(frozen["head"], held.request["head"]);
    assert_eq!(
        hex::decode(frozen["manifest"].as_str().unwrap())
            .unwrap()
            .len(),
        32
    );
    for field in ["scope", "generation"] {
        assert!(!frozen[field].as_str().unwrap().is_empty(), "{field}");
    }
    let locked = reply(lock, "lock");
    assert_eq!(locked["ok"], true);
    assert_eq!(locked["result"]["locked"], true);

    // EOF/reset must come from the daemon while the gate still owns the socket.
    held.client
        .set_read_timeout(Some(
            deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1)),
        ))
        .unwrap();
    match held.client.read(&mut [0]) {
        Ok(0) => {}
        Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {}
        other => panic!("cancelled fresh declare left the held connection open: {other:?}"),
    }
    drop(held);
    assert_eq!(calls(), dispatched, "no follow-on GC calls");
    assert_eq!(c.call("status", json!({}))["vault_state"], "locked");
    c.call("unlock_password", setup);
    assert_eq!(&c.call("gc_declare_pending", json!({}))["pending"], frozen);
    assert_eq!(calls(), dispatched, "unlock/display must not resume GC");
    gate.release();
    assert_eq!(&c.call("gc_declare_pending", json!({}))["pending"], frozen);
    assert_eq!(calls(), dispatched, "old reply must not resume GC");

    let report = c.call("gc_declare_retry", frozen.clone());
    let expected_plan = hex::encode(
        &blake3::hash(frozen["request_id"].as_str().unwrap().as_bytes()).as_bytes()[..16],
    );
    assert_eq!(report["plan"], expected_plan);
    assert_eq!(report["head"], frozen["head"]);
    assert_eq!(report["manifest_digest"], frozen["manifest"]);
    assert_eq!(report["declared_ids"], 1);
    assert_eq!(
        c.call("gc_declare_pending", json!({}))["pending"],
        Value::Null
    );
}

/// A pending declaration may only be resumed by the cancellable `gc_declare_retry`. A fresh
/// `gc_declare` used to reopen the frozen journal through Core's uncancellable path: with the
/// create reply held by a real HTTP peer it sat behind the FIFO barrier and stalled lock.
#[test]
fn fresh_declare_never_resumes_pending_behind_lock() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let gate = Gate::start_with_gc_gate(&server, true);
    let mut c = Client::open(&tmp.path().join("state"));
    let mut setup = config(&server);
    setup["url"] = json!(gate.url);
    let frozen = freeze_gc_retry(&mut c, &server, &setup);
    let store = server.store();
    let calls = || {
        use CallKind::*;
        [Features, GcCreate, GcStatus, GcMarks, GcSeal, GcCandidates].map(|k| store.call_count(k))
    };
    let before = calls();
    gate.hold();
    let declare = c.send("gc_declare", json!({}));
    let lock = c.send("lock", json!({}));
    let deadline = Instant::now() + Duration::from_secs(3);
    let (mut declared, mut locked) = (false, false);
    while !(declared && locked) {
        let reply = c
            .try_next_within(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|e| {
                panic!(
                    "with the peer holding GC create replies: declare refused={declared}, \
                     lock completed={locked}, GC calls {:?} -> {:?}: {e}",
                    before,
                    calls()
                )
            });
        if reply.get("event").is_some() {
            continue;
        }
        let id = reply["id"].as_u64().unwrap();
        if id == declare {
            assert!(!declared && !locked, "declare is refused before lock");
            assert_eq!(reply["ok"], false);
            assert_eq!(reply["error"]["code"], "conflict");
            declared = true;
        } else {
            assert_eq!(id, lock);
            assert_eq!(reply["result"]["locked"], true);
            locked = true;
        }
    }
    assert!(
        gate.hits.try_recv().is_err(),
        "no GC create reached the peer"
    );
    assert_eq!(calls(), before, "no capability probe and no GC call");
    gate.release();
    c.call("unlock_password", setup);
    assert_eq!(c.call("gc_declare_pending", json!({}))["pending"], frozen);
    // The frozen identity is untouched: the exact retry settles the original request's plan.
    let report = c.call("gc_declare_retry", frozen.clone());
    assert_eq!(
        report["plan"],
        hex::encode(
            &blake3::hash(frozen["request_id"].as_str().unwrap().as_bytes()).as_bytes()[..16]
        )
    );
    assert_eq!(
        c.call("gc_declare_pending", json!({})),
        json!({"pending":null})
    );
    // With nothing pending a fresh declaration is accepted again and mints a new identity.
    let next = c.call("gc_declare", json!({}));
    assert_ne!(next["plan"], report["plan"]);
}

/// Neither stale report actions nor the exact old snapshot may clear a replacement.
/// This observes overlapping IPC requests, not an interleaving inside Core's compare/clear.
#[test]
fn completed_report_actions_cannot_touch_a_later_pending_declaration() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let gate = Gate::start_with_gc_gate(&server, true);
    let store = server.store();
    let mut c = Client::open(&tmp.path().join("state"));
    let mut setup = config(&server);
    setup["url"] = json!(gate.url);
    let a = freeze_gc_retry(&mut c, &server, &setup);
    let calls = || {
        use CallKind::*;
        // The daemon's background sync can read the log independently of GC.
        [Features, GcCreate, GcMarks, GcSeal, GcStatus, GcCandidates].map(|k| store.call_count(k))
    };
    let code = |c: &mut Client, m: &str, p: Value| c.request(m, p)["error"]["code"].clone();
    let pending = |c: &mut Client| c.call("gc_declare_pending", json!({}))["pending"].clone();

    // A completes. Its journal is settled, so the legacy discard has nothing to clear.
    let report = c.call("gc_declare_retry", a.clone());
    assert_eq!(report["state"], "report");
    assert_eq!(report["manifest_digest"], a["manifest"]);
    assert_eq!(pending(&mut c), Value::Null);
    assert_eq!(
        c.call("gc_declare_discard", json!({})),
        json!({"discarded":true})
    );

    // Freeze B at the same head and manifest. Keep its busy reply in flight while
    // submitting both stale actions. The FIFO worker will dispatch them after B.
    let foreign = store
        .gc_create_plan(
            &"e".repeat(32),
            store.log_head().unwrap(),
            &store.get_vault().unwrap().unwrap().etag,
            "current-only",
        )
        .unwrap();
    gate.hold();
    let declare = c.send("gc_declare", json!({}));
    let held = gate.wait_gc_create();
    assert_eq!(held.status, 409, "the foreign plan must block B");
    let before = calls();
    let unnamed = c.send("gc_declare_discard", json!({}));
    let stale = c.send("gc_declare_discard", a.clone());
    gate.release();
    assert_eq!(c.reply_to(declare)["error"]["code"], "protocol");
    assert_eq!(c.reply_to(unnamed)["error"]["code"], "conflict");
    assert_eq!(c.reply_to(stale)["error"]["code"], "conflict");
    let b = pending(&mut c);
    assert_eq!(b["request_id"], held.request["request_id"]);
    assert_ne!(a["request_id"], b["request_id"]);
    let mut same_identity = b.clone();
    same_identity["request_id"] = a["request_id"].clone();
    assert_eq!(
        same_identity, a,
        "only the request id distinguishes A and B"
    );
    assert_eq!(code(&mut c, "gc_declare", json!({})), "conflict");
    // Discard compares the whole snapshot; a partial or retyped one is malformed.
    for (field, wrong) in [
        ("scope", json!(format!("{}x", b["scope"].as_str().unwrap()))),
        (
            "generation",
            json!(format!("{}x", b["generation"].as_str().unwrap())),
        ),
        ("manifest", json!("0".repeat(64))),
        ("request_id", json!("0".repeat(32))),
        ("head", json!(b["head"].as_u64().unwrap() + 1)),
    ] {
        let mut other = b.clone();
        other[field] = wrong;
        assert_eq!(
            code(&mut c, "gc_declare_discard", other),
            "conflict",
            "{field}"
        );
        let mut missing = b.clone();
        missing.as_object_mut().unwrap().remove(field);
        let mut retyped = b.clone();
        retyped[field] = if field == "head" {
            json!("1")
        } else {
            json!(1)
        };
        for bad in [missing, retyped] {
            assert_eq!(
                code(&mut c, "gc_declare_discard", bad),
                "invalid_argument",
                "{field}"
            );
        }
    }
    assert_eq!(calls(), before, "refusals send no GC requests");
    assert_eq!(pending(&mut c), b, "B is still frozen, byte for byte");

    // Prove the local cursor moved. Discard must not share retry/forget's head fence.
    c.call("create_folder", json!({"name":"later"}));
    assert_eq!(
        c.call("gc_live_preview", json!({}))["cursor"],
        b["head"].as_u64().unwrap() + 1
    );
    assert_eq!(pending(&mut c), b);
    let before = calls();
    assert_eq!(code(&mut c, "gc_declare_discard", a), "conflict");
    for m in ["gc_declare_retry", "gc_declare_forget"] {
        assert_eq!(code(&mut c, m, b.clone()), "conflict", "stale head {m}");
    }
    assert_eq!(code(&mut c, "gc_declare", json!({})), "conflict");
    assert_eq!(code(&mut c, "gc_declare_discard", json!({})), "conflict");
    assert_eq!(pending(&mut c), b, "stale actions must still preserve B");
    assert_eq!(
        c.call("gc_declare_discard", b.clone()),
        json!({"discarded":true})
    );
    assert_eq!(pending(&mut c), Value::Null);
    assert_eq!(code(&mut c, "gc_declare_discard", b.clone()), "conflict");
    assert_eq!(
        calls(),
        before,
        "exact discard sends no GC requests, even at a stale head"
    );
    c.call("lock", json!({}));
    for p in [json!({}), b] {
        assert_eq!(code(&mut c, "gc_declare_discard", p), "locked");
    }
    store
        .gc_seal_plan(&foreign.plan, 0, 0, &blake3::hash(&[]).to_hex())
        .unwrap();
}

/// Core's scoped GC pending snapshot through the real helper binary. The server answers the
/// first create with `busy` (a foreign plan is open), so the encrypted journal keeps a frozen
/// declaration. The app may only display that snapshot and hand it back whole: every stale
/// or retyped field is refused before any GC call, retry settles exactly the frozen identity
/// (never a new one), and forget is local-only.
#[test]
fn gc_pending_snapshot_retry_and_forget_are_exact() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let store = server.store().clone();
    let state = tmp.path().join("state");
    let mut c = Client::open(&state);
    c.call("init_vault", config(&server));
    store.set_storage_features(Some(StorageFeatures {
        checkpoint: true,
        max_checkpoint_bytes: Some(16 << 20),
        gc: Some(GcMode::Plan),
    }));
    c.call("create_folder", json!({"name":"kept"}));
    let gc_calls = || {
        use CallKind::*;
        [Features, GcCreate, GcMarks, GcSeal, GcStatus, GcCandidates].map(|k| store.call_count(k))
    };
    let empty = blake3::hash(&[]).to_hex().to_string();
    let block = |request: &str| {
        let head = store.log_head().unwrap();
        let etag = store.get_vault().unwrap().unwrap().etag;
        store
            .gc_create_plan(request, head, &etag, "current-only")
            .unwrap()
            .plan
    };
    let unblock = |plan: &str| {
        store.gc_seal_plan(plan, 0, 0, &empty).unwrap();
    };
    let code = |c: &mut Client, m: &str, p: Value| c.request(m, p)["error"]["code"].clone();
    assert_eq!(
        c.call("gc_declare_pending", json!({})),
        json!({"pending":null})
    );

    // Freeze A behind a foreign open plan.
    let foreign = block(&"f".repeat(32));
    assert_eq!(code(&mut c, "gc_declare", json!({})), "protocol");
    let a = c.call("gc_declare_pending", json!({}))["pending"].clone();
    assert_eq!(a["head"], 1);
    // No blob is live yet, so the frozen manifest is the empty-set digest.
    assert_eq!(a["manifest"], empty);
    assert_eq!(a["request_id"].as_str().unwrap().len(), 32);
    assert!(!a["scope"].as_str().unwrap().is_empty());
    assert!(!a["generation"].as_str().unwrap().is_empty());
    // Displaying it again sends nothing and changes nothing.
    let before = gc_calls();
    assert_eq!(c.call("gc_declare_pending", json!({}))["pending"], a);
    assert_eq!(gc_calls(), before);

    // Every stale dimension and every malformed snapshot is refused before any GC call.
    for (field, wrong) in [
        ("scope", json!(format!("{}x", a["scope"].as_str().unwrap()))),
        (
            "generation",
            json!(format!("{}x", a["generation"].as_str().unwrap())),
        ),
        ("manifest", json!("0".repeat(64))),
        ("request_id", json!("0".repeat(32))),
        ("head", json!(2)),
    ] {
        let mut stale = a.clone();
        stale[field] = wrong;
        for m in ["gc_declare_retry", "gc_declare_forget"] {
            assert_eq!(code(&mut c, m, stale.clone()), "conflict", "{m} {field}");
        }
        let mut missing = a.clone();
        missing.as_object_mut().unwrap().remove(field);
        let mut retyped = a.clone();
        retyped[field] = if field == "head" {
            json!("1")
        } else {
            json!(1)
        };
        for bad in [missing, retyped] {
            for m in ["gc_declare_retry", "gc_declare_forget"] {
                assert_eq!(
                    code(&mut c, m, bad.clone()),
                    "invalid_argument",
                    "{m} {field}"
                );
            }
        }
    }
    assert_eq!(
        gc_calls(),
        before,
        "no capability probe, create, mark or seal"
    );
    assert_eq!(c.call("gc_declare_pending", json!({}))["pending"], a);

    // The journal is durable and encrypted: it survives lock and a helper restart.
    c.call("lock", json!({}));
    for m in [
        "gc_declare_pending",
        "gc_declare_retry",
        "gc_declare_forget",
    ] {
        assert_eq!(code(&mut c, m, a.clone()), "locked", "{m}");
    }
    drop(c);
    let mut c = Client::open(&state);
    c.call("unlock_password", config(&server));
    assert_eq!(c.call("gc_declare_pending", json!({}))["pending"], a);

    // Still busy: the exact retry fails typed and keeps the identity.
    assert_eq!(code(&mut c, "gc_declare_retry", a.clone()), "protocol");
    assert_eq!(c.call("gc_declare_pending", json!({}))["pending"], a);

    // Once the foreign plan is sealed, retry settles A itself: the server derives the plan
    // id from the request id, so a minted replacement would name a different plan.
    unblock(&foreign);
    let report = c.call("gc_declare_retry", a.clone());
    let expected_plan =
        hex::encode(&blake3::hash(a["request_id"].as_str().unwrap().as_bytes()).as_bytes()[..16]);
    assert_eq!(report["plan"], expected_plan);
    assert_eq!(report["head"], a["head"]);
    assert_eq!(report["digest"], a["manifest"]);
    assert_eq!(report["manifest_digest"], a["manifest"]);
    assert_eq!(
        c.call("gc_declare_pending", json!({})),
        json!({"pending":null})
    );
    let before = gc_calls();
    for m in ["gc_declare_retry", "gc_declare_forget"] {
        assert_eq!(code(&mut c, m, a.clone()), "conflict", "settled {m}");
    }
    assert_eq!(gc_calls(), before);

    // Forget is compare-and-clear, local only: no server abort, no GC call.
    let foreign = block(&"e".repeat(32));
    assert_eq!(code(&mut c, "gc_declare", json!({})), "protocol");
    let b = c.call("gc_declare_pending", json!({}))["pending"].clone();
    assert_ne!(b["request_id"], a["request_id"]);
    assert_eq!(b["scope"], a["scope"]);
    let before = gc_calls();
    assert_eq!(
        c.call("gc_declare_forget", b.clone()),
        json!({"forgotten":true})
    );
    assert_eq!(gc_calls(), before);
    assert_eq!(
        c.call("gc_declare_pending", json!({})),
        json!({"pending":null})
    );
    assert_eq!(code(&mut c, "gc_declare_forget", b.clone()), "conflict");
    assert_eq!(code(&mut c, "gc_declare_retry", b), "conflict");
    unblock(&foreign);
}
