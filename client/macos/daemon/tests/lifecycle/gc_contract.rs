//! Versioned, fail-closed GC action contract (`gc_capabilities` v1, `gc_declare_fresh`,
//! `gc_declare_discard_exact`) through the real helper binary, plus the mixed-helper gate
//! against a pre-contract helper binary.
use super::*;
use ssync_net::{CallKind, GcMode, Remote, StorageFeatures};
use std::io::Read;

const SNAPSHOT_FIELDS: [&str; 5] = ["scope", "generation", "manifest", "request_id", "head"];

fn gc_server(c: &mut Client, server: &TestServer, setup: &Value) {
    c.call("init_vault", setup.clone());
    server.store().set_storage_features(Some(StorageFeatures {
        checkpoint: true,
        max_checkpoint_bytes: Some(16 << 20),
        gc: Some(GcMode::Plan),
    }));
    c.call("create_folder", json!({"name":"kept"}));
}

/// Freeze a declaration behind a foreign open plan using `method`; returns (snapshot, foreign plan).
fn freeze(
    c: &mut Client,
    server: &TestServer,
    method: &str,
    foreign_request: &str,
) -> (Value, String) {
    let store = server.store();
    let foreign = store
        .gc_create_plan(
            foreign_request,
            store.log_head().unwrap(),
            &store.get_vault().unwrap().unwrap().etag,
            "current-only",
        )
        .unwrap();
    assert_eq!(c.request(method, json!({}))["error"]["code"], "protocol");
    let pending = c.call("gc_declare_pending", json!({}))["pending"].clone();
    assert_eq!(pending["request_id"].as_str().unwrap().len(), 32);
    (pending, foreign.plan)
}

fn unblock(server: &TestServer, plan: &str) {
    server
        .store()
        .gc_seal_plan(plan, 0, 0, &blake3::hash(&[]).to_hex())
        .unwrap();
}

fn gc_calls(server: &TestServer) -> [usize; 6] {
    use CallKind::*;
    let store = server.store();
    [Features, GcCreate, GcStatus, GcMarks, GcSeal, GcCandidates].map(|k| store.call_count(k))
}

#[test]
fn gc_capabilities_answers_exactly_version_one() {
    let tmp = tempdir().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    let caps = c.call("gc_capabilities", json!({}));
    assert_eq!(
        caps,
        json!({"version":1,"fresh_declare":true,"exact_discard":true,"cancellable_declare":true,"mismatch_recovery_version":1,"physical_sweep":true,"local_compaction":true})
    );
    // An unknown method name is refused with no effect: the behaviour an app relies on when it
    // sends a versioned name to a helper that predates it.
    assert_eq!(
        c.request("gc_declare_frobnicate", json!({}))["error"]["code"],
        "invalid_argument"
    );
}

#[test]
fn versioned_fresh_declare_refuses_pending_and_exact_discard_requires_a_snapshot() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    let setup = config(&server);
    gc_server(&mut c, &server, &setup);
    let code = |c: &mut Client, m: &str, p: Value| c.request(m, p)["error"]["code"].clone();

    // Nothing pending: the exact discard never degrades to the unnamed no-op.
    assert_eq!(
        code(&mut c, "gc_declare_discard_exact", json!({})),
        "invalid_argument"
    );
    let (a, foreign) = freeze(&mut c, &server, "gc_declare_fresh", &"f".repeat(32));
    let before = gc_calls(&server);
    assert_eq!(code(&mut c, "gc_declare_fresh", json!({})), "conflict");
    assert_eq!(code(&mut c, "gc_declare", json!({})), "conflict");
    assert_eq!(
        code(&mut c, "gc_declare_discard_exact", json!({})),
        "invalid_argument",
        "the versioned discard never clears an unnamed journal"
    );
    for field in SNAPSHOT_FIELDS {
        let mut missing = a.clone();
        missing.as_object_mut().unwrap().remove(field);
        assert_eq!(
            code(&mut c, "gc_declare_discard_exact", missing),
            "invalid_argument",
            "{field}"
        );
        let mut other = a.clone();
        other[field] = if field == "head" {
            json!(a["head"].as_u64().unwrap() + 1)
        } else {
            json!(format!("{}0", a[field].as_str().unwrap()))
        };
        assert_eq!(
            code(&mut c, "gc_declare_discard_exact", other),
            "conflict",
            "{field}"
        );
    }
    assert_eq!(gc_calls(&server), before, "refusals send nothing");
    assert_eq!(c.call("gc_declare_pending", json!({}))["pending"], a);

    // Settle A, then freeze replacement B: A's snapshot can never clear B.
    unblock(&server, &foreign);
    c.call("gc_declare_retry", a.clone());
    let (b, foreign) = freeze(&mut c, &server, "gc_declare_fresh", &"e".repeat(32));
    assert_ne!(a["request_id"], b["request_id"]);
    assert_eq!(
        code(&mut c, "gc_declare_discard_exact", a.clone()),
        "conflict"
    );
    assert_eq!(code(&mut c, "gc_declare_discard", a.clone()), "conflict");
    assert_eq!(c.call("gc_declare_pending", json!({}))["pending"], b);

    // Stale head: retry and forget are fenced, the exact discard is not.
    c.call("create_folder", json!({"name":"later"}));
    for m in ["gc_declare_retry", "gc_declare_forget"] {
        assert_eq!(code(&mut c, m, b.clone()), "conflict", "{m}");
    }
    let before = gc_calls(&server);
    assert_eq!(
        c.call("gc_declare_discard_exact", b.clone()),
        json!({"discarded":true})
    );
    assert_eq!(gc_calls(&server), before, "exact discard is local only");
    assert_eq!(
        c.call("gc_declare_pending", json!({}))["pending"],
        Value::Null
    );
    assert_eq!(
        code(&mut c, "gc_declare_discard_exact", b.clone()),
        "conflict"
    );
    c.call("lock", json!({}));
    for m in ["gc_declare_fresh", "gc_declare_discard_exact"] {
        let p = if m == "gc_declare_fresh" {
            json!({})
        } else {
            b.clone()
        };
        assert_eq!(code(&mut c, m, p), "locked", "{m}");
    }
    unblock(&server, &foreign);
}

/// Lock sent directly (no intervening barrier) while the versioned fresh declare's create reply
/// is withheld by a real HTTP peer: the declare is cancelled, lock is acknowledged within the
/// deadline and the held connection is closed by the helper.
#[test]
fn direct_lock_cancels_versioned_fresh_declare_with_reply_held() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let gate = Gate::start_with_gc_gate(&server, true);
    let mut c = Client::open(&tmp.path().join("state"));
    let mut setup = config(&server);
    setup["url"] = json!(gate.url);
    gc_server(&mut c, &server, &setup);
    gate.hold();
    let declare = c.send("gc_declare_fresh", json!({}));
    let mut held = gate.wait_gc_create();
    assert_eq!(held.status, 201);
    let after_create = gc_calls(&server);
    let lock = c.send("lock", json!({}));
    let deadline = Instant::now() + Duration::from_secs(3);
    let (mut cancelled, mut locked) = (false, false);
    while !(cancelled && locked) {
        let r = c
            .try_next_within(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|e| panic!("cancelled={cancelled} locked={locked}: {e}"));
        if r.get("event").is_some() {
            continue;
        }
        if r["id"] == declare {
            assert_eq!(r["error"]["code"], "cancelled");
            cancelled = true;
        } else {
            assert_eq!(r["id"], lock);
            assert_eq!(r["result"]["locked"], true);
            locked = true;
        }
    }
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
        other => panic!("held connection still open: {other:?}"),
    }
    let request_id = held.request["request_id"].clone();
    drop(held);
    gate.release();
    c.call("unlock_password", setup);
    let frozen = c.call("gc_declare_pending", json!({}))["pending"].clone();
    assert_eq!(frozen["request_id"], request_id);
    assert_eq!(
        gc_calls(&server),
        after_create,
        "nothing resumed after cancel"
    );
    let report = c.call("gc_declare_retry", frozen);
    assert_eq!(report["state"], "report");
}

/// Mixed-helper gate: a pre-contract helper binary (`SSYNC_OLD_HELPER`, e.g. built from
/// 9f0dfb3) must refuse every name this app sends for GC actions with `invalid_argument`
/// and do nothing: no declaration resumed, no journal cleared, no GC request sent.
#[test]
#[ignore = "needs SSYNC_OLD_HELPER=<pre-contract ssync-mac-daemon>"]
fn pre_contract_helper_refuses_versioned_gc_actions() {
    let old = std::env::var("SSYNC_OLD_HELPER").expect("SSYNC_OLD_HELPER");
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open_with(&tmp.path().join("state"), &mut Command::new(&old));
    let setup = config(&server);
    gc_server(&mut c, &server, &setup);
    // The old helper freezes A on its legacy name.
    let (a, foreign) = freeze(&mut c, &server, "gc_declare", &"f".repeat(32));
    let before = gc_calls(&server);
    let code = |c: &mut Client, m: &str, p: Value| c.request(m, p)["error"]["code"].clone();
    assert_eq!(
        code(&mut c, "gc_capabilities", json!({})),
        "invalid_argument",
        "no contract: the app disables Declare and the exact discard"
    );
    assert_eq!(
        code(&mut c, "gc_declare_fresh", json!({})),
        "invalid_argument"
    );
    let mut other = a.clone();
    other["request_id"] = json!("0".repeat(32));
    for p in [a.clone(), other, json!({})] {
        assert_eq!(
            code(&mut c, "gc_declare_discard_exact", p),
            "invalid_argument"
        );
    }
    assert_eq!(gc_calls(&server), before, "nothing sent");
    assert_eq!(
        c.call("gc_declare_pending", json!({}))["pending"],
        a,
        "the frozen journal is untouched"
    );
    unblock(&server, &foreign);
}
