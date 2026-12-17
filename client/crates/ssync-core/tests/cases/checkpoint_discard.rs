//! `gc_declare_discard_if_current`: local-only compare-and-discard of the
//! exact displayed pending identity, with no current-head fence. Identities
//! come exclusively from the public snapshot API; every refusal is proven to
//! send nothing and leave every journal byte unchanged.
use super::*;

/// A discard refusal: typed `Conflict`, zero remote calls (capability
/// discovery included) and no journal creation, cleanup or mutation.
fn discard_rejects_unchanged(f: &Fixture, w: &Vault, snapshot: &GcPendingSnapshot) {
    let before = calls(f);
    let disk = journals(f);
    assert!(matches!(
        w.gc_declare_discard_if_current(snapshot.clone()),
        Err(SsyncError::Conflict(_))
    ));
    assert_eq!(calls(f), before, "discard never calls the remote");
    assert_eq!(journals(f), disk, "a refused discard changes no byte");
}

fn mismatches(pending: &GcPendingSnapshot) -> Vec<GcPendingSnapshot> {
    (0..5)
        .map(|field| {
            let mut wrong = pending.clone();
            match field {
                0 => wrong.scope.push('x'),
                1 => wrong.generation.push('x'),
                2 => wrong.manifest.push('x'),
                3 => wrong.request_id.push('x'),
                _ => wrong.head += 1,
            }
            wrong
        })
        .collect()
}

#[test]
fn discard_absent_fails_closed_without_creating_a_journal() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let w = open_store(&f, &lost, "writer");
    let legacy = f.tmp.path().join("writer/data/gc-declare.db");
    std::fs::write(&legacy, b"opaque unscoped legacy journal").unwrap();
    let absent = GcPendingSnapshot {
        scope: "missing".into(),
        generation: "missing".into(),
        manifest: "0".repeat(64),
        request_id: "0".repeat(32),
        head: 0,
    };
    discard_rejects_unchanged(&f, &w, &absent);
    // Even a correctly scoped snapshot whose record was never frozen.
    let pending = freeze(&w, &lost);
    w.gc_declare_discard_if_current(pending.clone()).unwrap();
    assert_eq!(w.gc_declare_pending().unwrap(), None);
    discard_rejects_unchanged(&f, &w, &pending);
    assert_eq!(
        std::fs::read(&legacy).unwrap(),
        b"opaque unscoped legacy journal",
        "the legacy journal is never touched"
    );
}

#[test]
fn discard_every_dimension_rejects_then_exact_succeeds_locally() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let w = open_store(&f, &lost, "writer");
    let pending = freeze(&w, &lost);
    for wrong in mismatches(&pending) {
        discard_rejects_unchanged(&f, &w, &wrong);
    }
    assert_eq!(w.gc_declare_pending().unwrap(), Some(pending.clone()));
    let before = calls(&f);
    w.gc_declare_discard_if_current(pending.clone()).unwrap();
    assert_eq!(calls(&f), before, "local only, no server abort");
    assert_eq!(w.gc_declare_pending().unwrap(), None);
    discard_rejects_unchanged(&f, &w, &pending);
}

/// The catalog moved past the frozen head: retry and conditional forget are
/// fenced, but the exact stale-head record is intentionally removable.
#[test]
fn discard_removes_a_moved_head_record_that_forget_and_retry_refuse() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let w = open_store(&f, &lost, "writer");
    let pending = freeze(&w, &lost);
    w.create_folder(ROOT_ID.into(), "Later".into()).unwrap();
    assert_eq!(w.gc_declare_pending().unwrap(), Some(pending.clone()));
    rejects_unchanged(&f, &w, &pending);
    // Every non-head dimension still binds a stale-head record; the head
    // field must equal the *frozen* head, not the moved catalog.
    for wrong in mismatches(&pending) {
        discard_rejects_unchanged(&f, &w, &wrong);
    }
    let mut current_head = pending.clone();
    current_head.head = w.gc_live_preview().unwrap().cursor;
    assert_ne!(current_head.head, pending.head);
    discard_rejects_unchanged(&f, &w, &current_head);
    // Survives a reopen, then the exact snapshot is discarded without a call.
    drop(w);
    let w = reopen_store(&f, lost.clone(), "writer");
    assert_eq!(w.gc_declare_pending().unwrap(), Some(pending.clone()));
    let before = calls(&f);
    w.gc_declare_discard_if_current(pending.clone()).unwrap();
    assert_eq!(calls(&f), before);
    assert_eq!(w.gc_declare_pending().unwrap(), None);
    discard_rejects_unchanged(&f, &w, &pending);
}

/// A completed report settles its journal: neither its pending snapshot nor
/// an identity rebuilt from the report authorizes a discard.
#[test]
fn discard_after_completed_report_fails_closed() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let w = open_store(&f, &lost, "writer");
    f.append(vec![file(1, 0, "a.bin", f.info(b"kept", None))]);
    w.sync_now().unwrap();
    let pending = freeze(&w, &lost);
    let GcInspection::Done(report) = w.gc_declare_retry_if_current(pending.clone()).unwrap() else {
        panic!("expected completed exact retry")
    };
    assert_eq!(w.gc_declare_pending().unwrap(), None);
    discard_rejects_unchanged(&f, &w, &pending);
    let rebuilt = GcPendingSnapshot {
        manifest: report.manifest,
        request_id: report.request_id,
        head: report.head,
        ..pending
    };
    discard_rejects_unchanged(&f, &w, &rebuilt);
    // A fresh declaration after completion is never matched by the old one.
    lost.arm_create();
    assert!(w.gc_declare().is_err());
    let fresh = w.gc_declare_pending().unwrap().unwrap();
    assert_ne!(fresh.request_id, rebuilt.request_id);
    discard_rejects_unchanged(&f, &w, &rebuilt);
    assert_eq!(w.gc_declare_pending().unwrap(), Some(fresh));
}

/// A replacement declaration — after a discard, or under a new configuration
/// incarnation — is never removed by the old snapshot.
#[test]
fn discard_never_removes_a_replacement() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let w = open_store(&f, &lost, "writer");
    let a = freeze(&w, &lost);
    w.gc_declare_discard().unwrap(); // legacy discard is unchanged
    assert!(w.gc_declare().is_err()); // A's open plan answers busy
    let b = w.gc_declare_pending().unwrap().unwrap();
    assert_eq!(
        (b.scope.as_str(), b.generation.as_str()),
        (a.scope.as_str(), a.generation.as_str())
    );
    assert_ne!(b.request_id, a.request_id);
    discard_rejects_unchanged(&f, &w, &a);
    assert_eq!(w.gc_declare_pending().unwrap(), Some(b.clone()));

    // Same endpoint, new incarnation: the old generation never matches.
    w.configure(URL.into(), TOKEN.into(), "writer".into())
        .unwrap();
    assert_eq!(w.gc_declare_pending().unwrap(), None);
    discard_rejects_unchanged(&f, &w, &b);
    assert!(w.gc_declare().is_err());
    let c = w.gc_declare_pending().unwrap().unwrap();
    assert_ne!(c.generation, b.generation);
    discard_rejects_unchanged(&f, &w, &a);
    discard_rejects_unchanged(&f, &w, &b);
    assert_eq!(w.gc_declare_pending().unwrap(), Some(c.clone()));
    w.gc_declare_discard_if_current(c).unwrap();
    assert_eq!(w.gc_declare_pending().unwrap(), None);
}

#[test]
fn discard_requires_an_unlocked_session_and_changes_nothing_when_locked() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let w = open_store(&f, &lost, "writer");
    let pending = freeze(&w, &lost);
    w.lock().unwrap();
    let disk = journals(&f);
    let before = calls(&f);
    assert_eq!(
        w.gc_declare_discard_if_current(pending.clone()),
        Err(SsyncError::Locked)
    );
    assert_eq!(calls(&f), before);
    assert_eq!(journals(&f), disk);
    w.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    w.gc_declare_discard_if_current(pending).unwrap();
}

#[test]
fn discard_race_on_one_snapshot_has_exactly_one_winner() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let w = open_store(&f, &lost, "writer");
    let pending = freeze(&w, &lost);
    w.create_folder(ROOT_ID.into(), "Later".into()).unwrap(); // stale head
    let before = calls(&f);
    let barrier = Arc::new(std::sync::Barrier::new(3));
    let racers: Vec<_> = (0..3)
        .map(|_| {
            let (v, p, b) = (w.clone(), pending.clone(), barrier.clone());
            std::thread::spawn(move || {
                b.wait();
                v.gc_declare_discard_if_current(p)
            })
        })
        .collect();
    let results: Vec<_> = racers.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(
        results.iter().filter(|r| r.is_ok()).count(),
        1,
        "{results:?}"
    );
    assert!(
        results
            .iter()
            .all(|r| r.is_ok() || matches!(r, Err(SsyncError::Conflict(_)))),
        "{results:?}"
    );
    assert_eq!(calls(&f), before);
    assert_eq!(w.gc_declare_pending().unwrap(), None);
}

/// Racing the old snapshot's discard against a remediation that discards
/// and mints a replacement: in every interleaving the replacement survives.
#[test]
fn discard_race_against_replacement_never_removes_the_replacement() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let w = open_store(&f, &lost, "writer");
    let mut old = freeze(&w, &lost);
    for _ in 0..8 {
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (v, p, b) = (w.clone(), old.clone(), barrier.clone());
        let discarding = std::thread::spawn(move || {
            b.wait();
            v.gc_declare_discard_if_current(p)
        });
        let v = w.clone();
        let replacing = std::thread::spawn(move || {
            barrier.wait();
            v.gc_declare_discard().unwrap();
            // The server's open plan answers busy; the replacement is frozen.
            assert!(v.gc_declare().is_err());
        });
        let discarded = discarding.join().unwrap();
        replacing.join().unwrap();
        assert!(
            discarded.is_ok() || matches!(discarded, Err(SsyncError::Conflict(_))),
            "{discarded:?}"
        );
        let replacement = w
            .gc_declare_pending()
            .unwrap()
            .expect("the replacement is never discarded");
        assert_ne!(replacement.request_id, old.request_id);
        discard_rejects_unchanged(&f, &w, &old);
        old = replacement;
    }
}

/// A discard queued behind an in-flight exact retry (which holds the GC
/// lock) runs only after the retry settles, and then fails closed: the
/// completed declaration is gone, so nothing is removed.
#[test]
fn discard_queued_behind_completing_retry_fails_closed() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let (race, reached, release) = HeaderRace::new(lost.clone());
    let w = open_store(&f, &race, "writer");
    f.append(vec![file(1, 0, "a.bin", f.info(b"kept", None))]);
    w.sync_now().unwrap();
    let pending = freeze(&w, &lost);
    race.arm();
    let (v, p) = (w.clone(), pending.clone());
    let retry = std::thread::spawn(move || v.gc_declare_retry_if_current(p));
    reached
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    // The retry holds the GC lock at its first remote call.
    let (tx, rx) = std::sync::mpsc::channel();
    let (v, p) = (w.clone(), pending.clone());
    let discard = std::thread::spawn(move || {
        let _ = tx.send(v.gc_declare_discard_if_current(p));
    });
    assert!(
        rx.recv_timeout(std::time::Duration::from_millis(200))
            .is_err(),
        "the discard waits for the GC lock"
    );
    release.send(()).unwrap();
    assert!(matches!(
        retry.join().unwrap().unwrap(),
        GcInspection::Done(_)
    ));
    let discarded = rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
    discard.join().unwrap();
    assert!(
        matches!(discarded, Err(SsyncError::Conflict(_))),
        "{discarded:?}"
    );
    assert_eq!(w.gc_declare_pending().unwrap(), None);
}

/// A changed vault header changes the scope: the old snapshot is refused.
#[test]
fn discard_refuses_a_snapshot_from_before_a_header_change() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let w = open_store(&f, &lost, "writer");
    f.append(vec![file(1, 0, "a.bin", f.info(b"kept", None))]);
    w.sync_now().unwrap();
    let pending = freeze(&w, &lost);
    let current = f.remote.get_vault().unwrap().unwrap();
    let changed = fmt::VaultHeader::from_json(&current.bytes)
        .unwrap()
        .change_password("pass phrase", "changed phrase")
        .unwrap()
        .to_json()
        .unwrap();
    f.remote.replace_vault(&changed, &current.etag).unwrap();
    w.sync_now().unwrap();
    discard_rejects_unchanged(&f, &w, &pending);
}
