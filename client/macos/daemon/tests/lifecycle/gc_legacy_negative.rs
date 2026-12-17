//! Negative fixture: a *pre-fix* header-mismatched GC declaration journal (the state the
//! freeze/scope race fixed in d8b33524 could leave behind) is stranded behind the exact
//! APIs, and every helper path fails closed on it.
//!
//! The fixture reproduces exactly what that race persisted: a journal at the *current*
//! scope's path (it authenticates with the current scope key and is shown by
//! `gc_declare_pending`) whose frozen `vault_etag` is the *previous* vault header's. It is
//! built through the real daemon (real `change_password` header rotation, real frozen
//! declaration behind a busy server), then the one frozen column the race got wrong is set
//! in the disposable test vault only. The test re-derives the scoped journal key from the
//! test's own session key; it adds no hook, flag or bypass to the helper or Core.
//!
//! What must hold (and does, as of 5d55f895): nothing silently discards or replaces a
//! journal of the wrong identity; retry, forget and the exact discard reject it with a
//! typed `conflict`; no unnamed discard clears it; nothing is sent; lock/unlock and a helper
//! restart neither clean it up nor "repair" it; the journal bytes never change. Recovery is
//! left to a separately guarded Core path. No step here resets or downgrades anything.
use super::*;
use ssync_net::{CallKind, GcMode, Remote, StorageFeatures};
use std::collections::BTreeMap;
use std::path::PathBuf;

const INSPECT: &str = "gc_declare_inspect_mismatch_v1";
const RECOVER: &str = "gc_declare_recover_mismatch_v1";
const ROTATED: &str = "rotated-password";

const JOURNAL_DOMAIN: &str = "ssync/gc-declare/scoped/v2";

fn gc_calls(server: &TestServer) -> [usize; 6] {
    use CallKind::*;
    let store = server.store();
    [Features, GcCreate, GcStatus, GcMarks, GcSeal, GcCandidates].map(|k| store.call_count(k))
}

/// Every GC journal file (and sidecar) in the vault data directory, byte for byte.
fn journals(state: &Path) -> BTreeMap<String, Vec<u8>> {
    fs::read_dir(state)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("gc-declare")
        })
        .map(|p| {
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                fs::read(&p).unwrap(),
            )
        })
        .collect()
}

struct Journal {
    scope: String,
    generation: String,
    path: PathBuf,
    key: ssync_format::LocalKey,
}

/// Re-derive the current configuration's journal location and key from the session key the
/// test owns (the same derivation Core documents in `checkpoint.rs`), for the disposable vault.
fn current_journal(c: &mut Client, state: &Path) -> Journal {
    let master = c.call("export_session_key", json!({}));
    let master = data_encoding::BASE64
        .decode(master["session_key_b64"].as_str().unwrap().as_bytes())
        .unwrap();
    let local = ssync_format::MasterKey::from_bytes(&master.try_into().unwrap()).local_key();
    let state = state.canonicalize().unwrap();
    let store = ssync_core::open_store_read_only(&state, &local).unwrap();
    let (url, token): (String, String) = store
        .query_row("SELECT url,token FROM config", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    let generation: String = store
        .query_row(
            "SELECT generation FROM gc_configuration WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .unwrap_or_else(|_| "initial".into());
    let header = fs::read(state.join("header")).unwrap();
    let domain = blake3::derive_key(JOURNAL_DOMAIN, local.as_bytes());
    let mut hash = blake3::Hasher::new_keyed(&domain);
    for part in [url.as_bytes(), token.as_bytes(), header.as_slice()] {
        hash.update(&(part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    let scope = hash.finalize().to_hex().to_string();
    hash.update(generation.as_bytes());
    let scoped = *hash.finalize().as_bytes();
    let key = blake3::derive_key(JOURNAL_DOMAIN, &scoped);
    Journal {
        path: state.join(format!("gc-declare-scoped-{scope}-{generation}.db")),
        scope,
        generation,
        key: ssync_format::LocalKey::from_bytes(&key),
    }
}

fn set_frozen_etag(j: &Journal, etag: &str) {
    let db =
        ssync_core::open_encrypted(&j.path, &j.key, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
            .unwrap()
            .expect("fixture key opens the current journal");
    assert_eq!(
        db.execute("UPDATE gc_decl SET vault_etag=?1 WHERE singleton=1", [etag])
            .unwrap(),
        1
    );
}

fn frozen_etag(j: &Journal) -> String {
    let db =
        ssync_core::open_encrypted(&j.path, &j.key, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap()
            .unwrap();
    db.query_row(
        "SELECT vault_etag FROM gc_decl WHERE singleton=1",
        [],
        |r| r.get(0),
    )
    .unwrap()
}

fn fixture(
    c: &mut Client,
    state: &Path,
    server: &TestServer,
) -> (Journal, Value, String, String, String) {
    let setup = config(server);
    c.call("init_vault", setup.clone());
    server.store().set_storage_features(Some(StorageFeatures {
        checkpoint: true,
        max_checkpoint_bytes: Some(16 << 20),
        gc: Some(GcMode::Plan),
    }));
    c.call("create_folder", json!({"name":"kept"}));

    // Header H1, then a real header publication (password rotation) to H2: a new scope.
    let h1_etag = blake3::hash(&fs::read(state.join("header")).unwrap())
        .to_hex()
        .to_string();
    c.call(
        "change_password",
        json!({"current_password":setup["password"],"new_password":ROTATED}),
    );
    let h2_etag = blake3::hash(&fs::read(state.join("header")).unwrap())
        .to_hex()
        .to_string();
    assert_ne!(h1_etag, h2_etag);

    // A real frozen declaration under H2, kept pending by a foreign open plan.
    let store = server.store();
    let foreign = store
        .gc_create_plan(
            &"f".repeat(32),
            store.log_head().unwrap(),
            &store.get_vault().unwrap().unwrap().etag,
            "current-only",
        )
        .unwrap();
    assert_eq!(
        c.request("gc_declare_fresh", json!({}))["error"]["code"],
        "protocol"
    );
    let p = c.call("gc_declare_pending", json!({}))["pending"].clone();
    let j = current_journal(c, state);
    assert_eq!(
        p["scope"], j.scope,
        "fixture derives the helper's own scope"
    );
    assert_eq!(p["generation"], j.generation);
    assert_eq!(
        frozen_etag(&j),
        h2_etag,
        "a healthy freeze binds the current header"
    );

    (j, p, h1_etag, h2_etag, foreign.plan)
}

#[test]
fn prefix_header_mismatched_journal_is_stranded_and_every_path_fails_closed() {
    let tmp = tempdir().unwrap();
    let state = tmp.path().join("state");
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&state);
    let (j, p, h1_etag, h2_etag, foreign) = fixture(&mut c, &state, &server);
    assert_eq!(c.call(INSPECT, json!({})), json!({"record":null}));

    // Reproduce the pre-fix race's persisted state: current scope, previous header.
    set_frozen_etag(&j, &h1_etag);
    let stranded = journals(&state);
    assert_eq!(stranded.len(), 1, "{:?}", stranded.keys());
    let before = gc_calls(&server);

    // 1. Visible, and the displayed identity cannot reveal the mismatch (no etag in it).
    assert_eq!(c.call("gc_declare_pending", json!({}))["pending"], p);

    let code = |c: &mut Client, m: &str, q: Value| c.request(m, q)["error"].clone();
    let refused = |c: &mut Client, m: &str, q: Value| {
        let e = code(c, m, q);
        assert_eq!(e["code"], "conflict", "{m}: {e}");
        // The envelope stays the safe, typed one: no journal detail or identity leaks.
        assert_eq!(e, json!({"code":"conflict","message":"conflict"}), "{m}");
    };

    // 2. Exact retry, exact forget and the exact discard all reject the wrong identity.
    refused(&mut c, "gc_declare_retry", p.clone());
    refused(&mut c, "gc_declare_forget", p.clone());
    refused(&mut c, "gc_declare_discard_exact", p.clone());
    // ...and so does the legacy discard name, named or unnamed: no unconditional discard.
    refused(&mut c, "gc_declare_discard", p.clone());
    refused(&mut c, "gc_declare_discard", json!({}));
    assert_eq!(
        code(&mut c, "gc_declare_discard_exact", json!({}))["code"],
        "invalid_argument",
        "the versioned discard never degrades to an unnamed one"
    );
    // 3. No fresh declaration can replace it (both names), even after retries were refused.
    refused(&mut c, "gc_declare_fresh", json!({}));
    refused(&mut c, "gc_declare", json!({}));
    // 4. A snapshot altered in any field reaches nothing either.
    for (field, value) in [
        ("request_id", json!("0".repeat(32))),
        ("manifest", json!("0".repeat(64))),
        ("head", json!(p["head"].as_u64().unwrap() + 1)),
        ("scope", json!("0".repeat(64))),
        ("generation", json!("0".repeat(32))),
    ] {
        let mut other = p.clone();
        other[field] = value;
        for m in [
            "gc_declare_retry",
            "gc_declare_forget",
            "gc_declare_discard_exact",
        ] {
            refused(&mut c, m, other.clone());
        }
    }
    assert_eq!(gc_calls(&server), before, "no refusal sent anything");
    assert_eq!(journals(&state), stranded, "no refusal changed a byte");

    // 5. Lock/unlock and a helper restart neither clean up nor "repair" it.
    c.call("lock", json!({}));
    refused_locked(&mut c, &p);
    c.call("unlock_password", json!({"password":"rotated-password"}));
    assert_eq!(c.call("gc_declare_pending", json!({}))["pending"], p);
    c.eof();
    let mut c = Client::open(&state);
    c.call("unlock_password", json!({"password":"rotated-password"}));
    assert_eq!(c.call("gc_declare_pending", json!({}))["pending"], p);
    for m in [
        "gc_declare_retry",
        "gc_declare_forget",
        "gc_declare_discard_exact",
    ] {
        refused(&mut c, m, p.clone());
    }
    refused(&mut c, "gc_declare_fresh", json!({}));
    // Even with the server's blocking plan gone, retry stays refused before any send.
    server
        .store()
        .gc_seal_plan(&foreign, 0, 0, &blake3::hash(&[]).to_hex())
        .unwrap();
    let mut sealed = before;
    sealed[4] += 1; // the test's own direct seal above, not the helper's
    assert_eq!(gc_calls(&server), sealed);
    refused(&mut c, "gc_declare_retry", p.clone());
    assert_eq!(gc_calls(&server), sealed, "the helper never sent anything");
    let before = sealed;
    assert_eq!(
        journals(&state),
        stranded,
        "the journal survived every path intact"
    );
    assert_eq!(frozen_etag(&j), h1_etag);

    // A legitimate matching-header replacement is not eligible even with valid consent for the old body.
    let record = c.call(INSPECT, json!({}))["record"].clone();
    set_frozen_etag(&j, &h2_etag);
    let legitimate = journals(&state);
    refused(&mut c, RECOVER, record);
    assert_eq!(c.call(INSPECT, json!({})), json!({"record":null}));
    assert_eq!(journals(&state), legitimate);

    // Control: with the frozen header restored (test-only), ordinary exact discard works.

    assert_eq!(
        c.call("gc_declare_discard_exact", p.clone()),
        json!({"discarded":true})
    );
    assert_eq!(
        c.call("gc_declare_pending", json!({}))["pending"],
        Value::Null
    );
    assert_eq!(gc_calls(&server), before, "the exact discard is local only");
}

fn mutations(server: &TestServer) -> Vec<usize> {
    use CallKind::*;
    let store = server.store();
    [
        BatchPut,
        PutBlob,
        CreateVault,
        ReplaceVault,
        AppendLog,
        PutCheckpoint,
        GcCreate,
        GcMarks,
        GcSeal,
        ManagedReserve,
        ManagedStage,
        ManagedRenew,
        ManagedAdmit,
        ManagedAbort,
        ManagedAppend,
        ManagedSweepSeal,
        ManagedSweepReclaim,
    ]
    .map(|k| store.call_count(k))
    .to_vec()
}

#[test]
fn confirmed_local_recovery_refuses_stale_corrupt_and_foreign_then_declares_fresh() {
    let tmp = tempdir().unwrap();
    let state = tmp.path().join("state");
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&state);
    let (j, p, h1, h2, foreign) = fixture(&mut c, &state, &server);
    set_frozen_etag(&j, &h1);
    let before = mutations(&server);
    let before_gc = gc_calls(&server);
    let inspect = |c: &mut Client| c.call(INSPECT, json!({}))["record"].clone();
    let error = |c: &mut Client, m: &str, p: Value| c.request(m, p)["error"]["code"].clone();
    let stranded = journals(&state);
    assert_eq!(error(&mut c, RECOVER, p.clone()), "invalid_argument");

    let first = inspect(&mut c);
    for (k, v) in p.as_object().unwrap() {
        assert_eq!(&first[k], v, "same pending identity: {k}");
    }
    assert_eq!(first["recorded_vault_etag"], h1);
    assert_eq!(first["current_vault_etag"], h2);
    let second = inspect(&mut c);
    assert_eq!(first["fingerprint"], second["fingerprint"]);
    assert_ne!(first["confirmation"], second["confirmation"]);
    assert_eq!(error(&mut c, RECOVER, first), "conflict");
    // Even a refused well-formed recovery attempt consumes the session's current token.
    assert_eq!(error(&mut c, RECOVER, second), "conflict");

    let pre_lock = inspect(&mut c);
    c.call("lock", json!({}));
    assert_eq!(error(&mut c, INSPECT, json!({})), "locked");
    assert_eq!(error(&mut c, RECOVER, pre_lock.clone()), "locked");
    c.call("unlock_password", json!({"password":ROTATED}));
    assert_eq!(error(&mut c, RECOVER, pre_lock), "conflict");
    let pre_exit = inspect(&mut c);
    c.eof();
    let mut c = Client::open(&state);
    c.call("unlock_password", json!({"password":ROTATED}));
    assert_eq!(error(&mut c, RECOVER, pre_exit), "conflict");
    assert_eq!(journals(&state), stranded);

    // Same public pending identity and hashes, but a different frozen record fingerprint.
    let old = inspect(&mut c);
    let update = |sql| {
        let db = ssync_core::open_encrypted(
            &j.path,
            &j.key,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )
        .unwrap()
        .unwrap();
        assert_eq!(db.execute(sql, []).unwrap(), 1);
    };
    update("UPDATE gc_decl SET created_s=created_s+1 WHERE singleton=1");
    let replacement = journals(&state);
    assert_eq!(c.call("gc_declare_pending", json!({}))["pending"], p);
    assert_eq!(error(&mut c, RECOVER, old.clone()), "conflict");
    let fresh = inspect(&mut c);
    assert_ne!(old["fingerprint"], fresh["fingerprint"]);
    assert_eq!(journals(&state), replacement);

    update("UPDATE gc_decl SET plan='11111111111111111111111111111111' WHERE singleton=1");
    let acknowledged_plan = journals(&state);
    assert_eq!(error(&mut c, RECOVER, fresh), "conflict");
    assert_eq!(error(&mut c, INSPECT, json!({})), "conflict");
    assert_eq!(journals(&state), acknowledged_plan);
    update("UPDATE gc_decl SET plan=NULL WHERE singleton=1");

    let fresh = inspect(&mut c);
    update("UPDATE gc_decl SET ids=ids+1 WHERE singleton=1");
    let corrupt = journals(&state);
    assert_eq!(error(&mut c, RECOVER, fresh), "corrupt");
    assert_eq!(error(&mut c, INSPECT, json!({})), "corrupt");
    assert_eq!(journals(&state), corrupt);
    update("UPDATE gc_decl SET ids=ids-1 WHERE singleton=1");

    let current = fs::read(&j.path).unwrap();
    let old = inspect(&mut c);
    let other_state = tmp.path().join("foreign-state");
    let other_server = TestServer::start().unwrap();
    let mut other = Client::open(&other_state);
    let (other_j, _, _, _, _) = fixture(&mut other, &other_state, &other_server);
    fs::copy(&other_j.path, &j.path).unwrap();
    let foreign_bytes = journals(&state);
    assert_eq!(error(&mut c, RECOVER, old), "conflict");
    assert_eq!(error(&mut c, INSPECT, json!({})), "conflict");
    assert_eq!(journals(&state), foreign_bytes);
    fs::write(&j.path, current).unwrap();

    let unscoped = state.join("gc-declare.db");
    fs::write(&unscoped, fs::read(&j.path).unwrap()).unwrap();
    let unscoped_bytes = fs::read(&unscoped).unwrap();
    let approved = inspect(&mut c);
    assert_eq!(c.call(RECOVER, approved.clone()), json!({"recovered":true}));
    assert_eq!(fs::read(&unscoped).unwrap(), unscoped_bytes);
    assert_eq!(error(&mut c, RECOVER, approved), "conflict");
    assert_eq!(c.call(INSPECT, json!({})), json!({"record":null}));
    assert!(c.call("gc_declare_pending", json!({}))["pending"].is_null());
    assert_eq!(
        mutations(&server),
        before,
        "zero remote mutation calls during recovery"
    );
    assert_eq!(
        gc_calls(&server),
        before_gc,
        "not even a GC probe or status read"
    );
    eprintln!("Local recovery: all 17 remote mutation counters and all six GC counters unchanged");

    // Recovery did not abort the busy plan. A separate operator declaration freezes a new ID.
    assert_eq!(error(&mut c, "gc_declare_fresh", json!({})), "protocol");
    let newly_frozen = c.call("gc_declare_pending", json!({}))["pending"].clone();
    assert_ne!(newly_frozen["request_id"], p["request_id"]);
    assert_eq!(frozen_etag(&j), h2);
    server
        .store()
        .gc_seal_plan(&foreign, 0, 0, &blake3::hash(&[]).to_hex())
        .unwrap();
    assert_eq!(c.call("gc_declare_retry", newly_frozen)["state"], "report");
    assert!(c.call("gc_declare_pending", json!({}))["pending"].is_null());
    assert_eq!(c.call("gc_declare_fresh", json!({}))["state"], "report");
    eprintln!(
        "Separate fresh declare: new request ID, current header, settled report after busy cleared"
    );
}

#[test]
#[ignore = "needs SSYNC_PRE_RECOVERY_HELPER=<pre-recovery ssync-mac-daemon>"]
fn pre_recovery_real_helper_refuses_both_new_methods() {
    let old = std::env::var("SSYNC_PRE_RECOVERY_HELPER").unwrap();
    let tmp = tempdir().unwrap();
    let state = tmp.path().join("state");
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&state);
    let (j, p, h1, _, _) = fixture(&mut c, &state, &server);
    set_frozen_etag(&j, &h1);
    let inspected = c.call(INSPECT, json!({}))["record"].clone();
    assert!(inspected["confirmation"].is_string());
    let before = journals(&state);
    let remote = mutations(&server);
    let gc = gc_calls(&server);
    c.eof();
    let mut c = Client::open_with(&state, &mut Command::new(old));
    c.call("unlock_password", json!({"password":ROTATED}));
    assert_eq!(c.call("gc_declare_pending", json!({}))["pending"], p);
    assert!(
        c.call("gc_capabilities", json!({}))
            .get("mismatch_recovery_version")
            .is_none()
    );
    assert_eq!(
        c.request(INSPECT, json!({}))["error"]["code"],
        "invalid_argument"
    );
    assert_eq!(
        c.request(RECOVER, inspected)["error"]["code"],
        "invalid_argument"
    );
    assert_eq!(journals(&state), before);
    assert_eq!(mutations(&server), remote);
    assert_eq!(gc_calls(&server), gc);
}

fn refused_locked(c: &mut Client, p: &Value) {
    for (m, q) in [
        ("gc_declare_pending", json!({})),
        ("gc_declare_retry", p.clone()),
        ("gc_declare_forget", p.clone()),
        ("gc_declare_discard_exact", p.clone()),
        ("gc_declare_discard", json!({})),
        ("gc_declare_fresh", json!({})),
    ] {
        assert_eq!(c.request(m, q)["error"]["code"], "locked", "{m}");
    }
}
