//! Deterministic tests for GC legacy discard vs `reset` serialization and
//! explicit local-only mismatched-header journal recovery.
use super::*;
use ssync_net::{CallKind, GcMode, MemoryRemote, StorageFeatures};
use std::time::Duration;

const BOUND: Duration = Duration::from_secs(10);
const PASSWORD: &str = "pass phrase";

fn memory_vault() -> (tempfile::TempDir, MemoryRemote, Vault) {
    let tmp = tempfile::tempdir().unwrap();
    let peer = MemoryRemote::new();
    peer.set_storage_features(Some(StorageFeatures {
        checkpoint: false,
        max_checkpoint_bytes: None,
        gc: Some(GcMode::Plan),
    }));
    let v = Vault::open_with_remote(
        tmp.path().join("data").display().to_string(),
        tmp.path().join("cache").display().to_string(),
        Box::new(peer.clone()),
    )
    .unwrap();
    v.create_vault("memory".into(), "token".into(), "d".into(), PASSWORD.into())
        .unwrap();
    v.sync_now().unwrap();
    (tmp, peer, v)
}

fn gc_calls(peer: &MemoryRemote) -> [usize; 6] {
    [
        CallKind::Features,
        CallKind::GcCreate,
        CallKind::GcMarks,
        CallKind::GcSeal,
        CallKind::GcStatus,
        CallKind::GcCandidates,
    ]
    .map(|k| peer.call_count(k))
}

/// Red-reference reproduction of the legacy `gc_declare_discard` vs `reset()`
/// race: when `gc_declare_discard` sits between its read-only check and its
/// write, `reset()` must not interleave and `gc_declare_discard` must never
/// recreate a deleted journal after `reset()`.
#[test]
fn legacy_discard_does_not_recreate_journal_after_reset() {
    let (_tmp, peer, v) = memory_vault();
    let old = peer.get_vault().unwrap().unwrap();
    let previous = blake3::hash(&old.bytes).to_hex().to_string();
    peer.fail_after(2, 1, RemoteError::Network("create blocked".into()));
    assert!(matches!(v.gc_declare(), Err(SsyncError::Network(_))));
    let (path, key) = v.gc_journal_for_test().unwrap();
    let db = crate::open_encrypted(&path, &key, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap()
        .unwrap();
    assert_eq!(
        db.execute("UPDATE gc_decl SET vault_etag=?", params![previous])
            .unwrap(),
        1
    );
    db.close().unwrap();

    let dir = path.parent().unwrap();
    let (reached, release) = gc_scope_bind::latch(dir, "legacy-discard-validated");
    let caller = v.clone();
    let discard = std::thread::spawn(move || caller.gc_declare_discard());
    reached.recv_timeout(BOUND).unwrap();

    // If `gc_declare_discard` holds the writer lane, `try_lock` fails and a
    // concurrent `reset()` must wait until the discard completes.
    let lane_free = v.lane.try_lock().is_ok();
    if lane_free {
        v.reset().unwrap();
        assert!(!path.exists(), "fixture reset removed the journal");
    }
    release.send(()).unwrap();
    assert_eq!(discard.join().unwrap(), Ok(()));
    if !lane_free {
        v.reset().unwrap();
    }
    assert!(
        !path.exists(),
        "legacy discard recreated old journal after fixture reset"
    );
    assert!(!lane_free, "reset must wait for the writer lane");
}

#[test]
fn mismatch_recovery_requires_exact_fresh_confirmation_and_never_sends() {
    let (_tmp, peer, v) = memory_vault();
    let old = peer.get_vault().unwrap().unwrap();
    let previous = blake3::hash(&old.bytes).to_hex().to_string();
    let changed = VaultHeader::from_json(&old.bytes)
        .unwrap()
        .change_password(PASSWORD, "changed")
        .unwrap()
        .to_json()
        .unwrap();
    peer.replace_vault(&changed, &old.etag).unwrap();
    v.sync_now().unwrap();
    peer.fail_after(2, 1, RemoteError::Network("create blocked".into()));
    assert!(matches!(v.gc_declare(), Err(SsyncError::Network(_))));
    let (path, key) = v.gc_journal_for_test().unwrap();
    let update = |sql: &str, value: &str| {
        let db = crate::open_encrypted(&path, &key, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .unwrap()
            .unwrap();
        assert_eq!(db.execute(sql, params![value]).unwrap(), 1);
    };
    let calls = gc_calls(&peer);
    assert!(v.gc_declare_mismatched().unwrap().is_none());
    update("UPDATE gc_decl SET vault_etag=?", &previous);
    let inspect = || v.gc_declare_mismatched().unwrap().unwrap();
    let recover =
        |r: &GcMismatchedRecord| v.gc_declare_recover_mismatched(r.clone(), &r.confirmation);
    let old = inspect();
    assert!(matches!(
        v.gc_declare_discard(),
        Err(SsyncError::Conflict(_))
    ));
    assert!(matches!(v.gc_declare(), Err(SsyncError::Conflict(_))));
    let newer = inspect();
    assert_ne!(old.confirmation, newer.confirmation);
    assert!(matches!(recover(&old), Err(SsyncError::Conflict(_))));
    let inspected = inspect();
    update("UPDATE gc_decl SET request=?", &"1".repeat(32));
    let bytes = fs::read(&path).unwrap();
    assert!(matches!(recover(&inspected), Err(SsyncError::Conflict(_))));
    assert_eq!(fs::read(&path).unwrap(), bytes);
    let replacement = inspect();
    assert_ne!(inspected.fingerprint, replacement.fingerprint);
    update("UPDATE gc_decl SET digest=?", &"0".repeat(64));
    assert!(matches!(
        v.gc_declare_mismatched(),
        Err(SsyncError::Corrupt(_))
    ));
    update("UPDATE gc_decl SET digest=?", &replacement.manifest);
    assert!(matches!(
        recover(&replacement),
        Err(SsyncError::Conflict(_))
    ));
    let exact = inspect();
    let installed = path.with_file_name(HEADER);
    let good_header = fs::read(&installed).unwrap();
    fs::write(&installed, b"corrupt header").unwrap();
    let journal = fs::read(&path).unwrap();
    assert!(recover(&exact).is_err());
    assert!(v.gc_declare_mismatched().is_err());
    assert_eq!(fs::read(&path).unwrap(), journal);
    fs::write(&installed, good_header).unwrap();
    assert!(recover(&exact).is_err());
    let exact = inspect();
    recover(&exact).unwrap();
    assert!(matches!(recover(&exact), Err(SsyncError::Conflict(_))));
    assert_eq!(v.gc_declare_pending().unwrap(), None);
    assert_eq!(gc_calls(&peer), calls);
    let GcInspection::Done(report) = v.gc_declare().unwrap() else {
        panic!("expected fresh declaration")
    };
    assert_ne!(report.request_id, exact.request_id);
}
