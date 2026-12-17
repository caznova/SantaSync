use ssync_net::*;
use std::{
    sync::Barrier,
    thread,
    time::{Duration, Instant},
};

#[test]
fn immutable_blobs_and_hooks() {
    let m = MemoryRemote::new();
    let id = *blake3::hash(b"one").as_bytes();
    assert_eq!(m.put_blob(&id, b"two"), Err(RemoteError::HashMismatch));
    assert!(!m.has_blob(&id).unwrap());
    assert_eq!(m.get_blob(&id), Err(RemoteError::NotFound));
    assert_eq!(m.put_blob(&id, b"one"), Ok(PutOutcome::Created));
    assert_eq!(m.put_blob(&id, b"one"), Ok(PutOutcome::AlreadyPresent));
    assert_eq!(m.get_blob(&id).unwrap(), b"one");
    assert!(m.has_blob(&id).unwrap());
    assert_eq!(
        m.missing_blobs(&[[2; 32], id, [1; 32], [2; 32]]).unwrap(),
        [[2; 32], [1; 32], [2; 32]]
    );
    assert_eq!(m.blob_ids(), [id]);
    assert_eq!(
        (m.stats().unwrap().blob_count, m.stats().unwrap().blob_bytes),
        (1, 3)
    );
    m.store_blob_unchecked(id, b"bad".to_vec());
    assert_eq!(m.get_blob(&id), Err(RemoteError::HashMismatch));
    m.remove_blob(&id);
    assert!(m.blob_ids().is_empty());
    let ids = vec![id; 10_001];
    assert_eq!(m.missing_blobs(&ids), Ok(ids));
}

#[test]
fn opaque_payload_size_boundaries() {
    let m = MemoryRemote::new();
    for n in [0, 1, MAX_BLOB_BYTES, MAX_BLOB_BYTES + 1] {
        let b = vec![42; n];
        let r = m.put_blob(blake3::hash(&b).as_bytes(), &b);
        if (1..=MAX_BLOB_BYTES).contains(&n) {
            assert_eq!(r, Ok(PutOutcome::Created))
        } else {
            assert_eq!(r, Err(RemoteError::TooLarge))
        }
    }
    for n in [0, 1, MAX_VAULT_HEADER_BYTES, MAX_VAULT_HEADER_BYTES + 1] {
        let m = MemoryRemote::new();
        let r = m.create_vault(&vec![42; n]);
        assert_eq!(
            r,
            if (1..=MAX_VAULT_HEADER_BYTES).contains(&n) {
                Ok(())
            } else {
                Err(RemoteError::TooLarge)
            }
        );
    }
    for n in [0, 1, MAX_RECORD_BYTES, MAX_RECORD_BYTES + 1] {
        let m = MemoryRemote::new();
        m.create_vault(b"h").unwrap();
        let r = m.append_log(&[0; 16], &vec![42; n], None);
        assert_eq!(
            r,
            if (1..=MAX_RECORD_BYTES).contains(&n) {
                Ok(1)
            } else {
                Err(RemoteError::TooLarge)
            }
        );
    }
}

#[test]
fn conditional_vault_versions() {
    let m = MemoryRemote::new();
    let first = blake3::hash(b"one").to_hex().to_string();
    assert_eq!(m.get_vault(), Ok(None));
    assert!(!m.stats().unwrap().vault_initialized);
    assert_eq!(
        m.replace_vault(b"two", &first),
        Err(RemoteError::PreconditionFailed)
    );
    m.create_vault(b"one").unwrap();
    assert_eq!(
        m.create_vault(b"three"),
        Err(RemoteError::PreconditionFailed)
    );
    assert!(m.stats().unwrap().vault_initialized);
    assert_eq!(
        m.get_vault().unwrap().unwrap(),
        VaultHeader {
            bytes: b"one".to_vec(),
            etag: first.clone()
        }
    );
    m.replace_vault(b"two", &first).unwrap();
    assert_eq!(
        m.replace_vault(b"three", &first),
        Err(RemoteError::PreconditionFailed)
    );
    assert_eq!(m.get_vault().unwrap().unwrap().bytes, b"two");
}

#[test]
fn log_append_and_page_boundaries() {
    let m = MemoryRemote::new();
    assert_eq!(m.log_head(), Ok(0));
    assert_eq!(
        m.append_log(&[0; 16], b"x", None),
        Err(RemoteError::NotFound)
    );
    assert_eq!(m.log_head(), Ok(0));
    m.create_vault(b"h").unwrap();
    for i in 0..4 {
        assert_eq!(
            m.append_log(&[i; 16], &[i; 3], Some(i.into())),
            Ok(u64::from(i) + 1)
        );
    }
    assert_eq!(m.append_log(&[0; 16], &[0; 3], Some(0)), Ok(1));
    assert_eq!(
        m.append_log(&[0; 16], &[1; 3], Some(0)),
        Err(RemoteError::RecordIdConflict)
    );
    assert_eq!(
        m.append_log(&[5; 16], &[1; 3], Some(0)),
        Err(RemoteError::HeadMismatch { head: 4 })
    );
    assert_eq!(m.stats().unwrap().log_bytes, 12);
    for (after, limit, bytes, seqs) in [
        (0, 1, 100, vec![1]),
        (0, 4, 0, vec![1]),
        (1, 4, 6, vec![2, 3]),
        (2, 4, 5, vec![3]),
        (u64::MAX, 4, 100, vec![]),
    ] {
        let p = m.read_log(after, limit, bytes).unwrap();
        assert_eq!(p.head_seq, 4);
        assert_eq!(p.entries.iter().map(|e| e.seq).collect::<Vec<_>>(), seqs);
        for e in p.entries {
            let i = (e.seq - 1) as u8;
            assert_eq!(e.record_id, [i; 16]);
            assert_eq!(e.payload, [i; 3]);
        }
    }
    for (limit, bytes) in [(0, 2), (4097, 2), (1, MAX_LOG_PAGE_BYTES + 1)] {
        assert!(matches!(
            m.read_log(0, limit, bytes),
            Err(RemoteError::BadRequest(_))
        ));
    }
    m.store_log_payload_unchecked(2, vec![42]).unwrap();
    assert_eq!(m.read_log(1, 1, 0).unwrap().entries[0].payload, [42]);
    assert_eq!(
        m.store_log_payload_unchecked(5, vec![]),
        Err(RemoteError::NotFound)
    );
}

#[test]
fn concurrent_writes_are_linearizable() {
    let m = MemoryRemote::new();
    m.create_vault(b"h").unwrap();
    let start = Barrier::new(8);
    let id = *blake3::hash(b"x").as_bytes();
    thread::scope(|scope| {
        let workers: Vec<_> = (0..8)
            .map(|i| {
                let m = &m;
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    let b = m.put_blob(&id, b"x").unwrap();
                    let s = m.append_log(&[i; 16], &[i], None).unwrap();
                    assert!(m.read_log(0, 8, 8).unwrap().entries.len() >= s as usize);
                    (b, s)
                })
            })
            .collect();
        let (outcomes, mut seqs): (Vec<_>, Vec<_>) =
            workers.into_iter().map(|w| w.join().unwrap()).unzip();
        seqs.sort();
        assert_eq!(seqs, (1..=8).collect::<Vec<_>>());
        assert_eq!(
            outcomes
                .iter()
                .filter(|&&o| o == PutOutcome::Created)
                .count(),
            1
        );
    });
}

#[test]
fn long_poll_wakes_and_times_out() {
    let m = MemoryRemote::new();
    m.create_vault(b"h").unwrap();
    let t = Instant::now();
    assert_eq!(m.wait_log(0, 1), Ok(0));
    assert!(t.elapsed() >= Duration::from_secs(1));
    thread::scope(|scope| {
        let w = scope.spawn(|| m.wait_log(0, 5));
        while m.call_count(CallKind::WaitLog) < 2 {
            thread::yield_now();
        }
        let t = Instant::now();
        m.append_log(&[1; 16], b"x", None).unwrap();
        assert_eq!(w.join().unwrap(), Ok(1));
        assert!(t.elapsed() < Duration::from_secs(4));
    });
    assert_eq!(m.wait_log(0, 60), Ok(1));
    assert!(matches!(m.wait_log(0, 61), Err(RemoteError::BadRequest(_))));
}

#[test]
fn fault_schedule_spans_methods_and_counts_failures() {
    let m = MemoryRemote::new();
    m.fail_after(1, 2, RemoteError::Unauthorized);
    assert_eq!(m.get_vault(), Ok(None));
    assert_eq!(m.create_vault(b"x"), Err(RemoteError::Unauthorized));
    assert_eq!(m.stats(), Err(RemoteError::Unauthorized));
    assert_eq!(m.get_vault(), Ok(None));
    assert_eq!(m.call_count(CallKind::CreateVault), 1);
    assert_eq!(m.call_count(CallKind::GetVault), 2);
    assert_eq!(m.call_count(CallKind::PutBlob), 0);
}

// --- Storage extension fixture semantics (wire contract §1–§3) ---

fn features(checkpoint: bool, gc: Option<GcMode>) -> Option<StorageFeatures> {
    Some(StorageFeatures {
        checkpoint,
        max_checkpoint_bytes: checkpoint.then_some(16 * 1024 * 1024),
        gc,
    })
}

fn seeded_vault(checkpoint: bool, gc: Option<GcMode>) -> MemoryRemote {
    let m = MemoryRemote::new();
    m.create_vault(b"vault header").unwrap();
    m.set_storage_features(features(checkpoint, gc));
    m
}

const OTHER_ETAG: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn header_etag(m: &MemoryRemote) -> String {
    m.get_vault().unwrap().unwrap().etag
}

#[test]
fn a_plain_v1_fixture_answers_404_on_every_extension() {
    let m = MemoryRemote::new();
    assert_eq!(m.storage_features(), Err(RemoteError::NotFound));
    assert_eq!(m.get_checkpoint(), Err(RemoteError::NotFound));
    // A v1 server answers every /v2/gc route with not_found.
    assert_eq!(
        m.gc_plan_status(&"a".repeat(32)),
        Err(RemoteError::NotFound)
    );
}

#[test]
fn checkpoint_fixture_enforces_the_publication_contract() {
    let m = seeded_vault(true, None);
    let etag_header = header_etag(&m);
    // No slot yet.
    assert_eq!(m.get_checkpoint(), Ok(None));
    // Create requires the current header etag.
    assert_eq!(
        m.put_checkpoint(b"body", 1, OTHER_ETAG, &"a".repeat(64), None),
        Err(RemoteError::PreconditionFailed)
    );
    let etag = m
        .put_checkpoint(b"body", 1, &etag_header, &"a".repeat(64), None)
        .unwrap();
    assert_eq!(etag, blake3::hash(b"body").to_hex().as_str());
    assert_eq!(m.checkpoint_slot(), Some((etag.clone(), 1)));
    // Create when a slot exists: precondition.
    assert_eq!(
        m.put_checkpoint(b"other", 2, &etag_header, &"a".repeat(64), None),
        Err(RemoteError::PreconditionFailed)
    );
    // Replace under the wrong validator: precondition.
    assert_eq!(
        m.put_checkpoint(b"other", 2, &etag_header, &"a".repeat(64), Some(OTHER_ETAG)),
        Err(RemoteError::PreconditionFailed)
    );
    // Regressing sequence: refused before dispatch by the client.
    assert!(matches!(
        m.put_checkpoint(b"other", 0, &etag_header, &"a".repeat(64), Some(&etag)),
        Err(RemoteError::BadRequest(_))
    ));
    // Same ciphertext, different bindings: immutable metadata is refused.
    assert_eq!(
        m.put_checkpoint(b"body", 1, &etag_header, &"b".repeat(64), Some(&etag)),
        Err(RemoteError::PreconditionFailed)
    );
    // An equal-or-later sequence replaces atomically.
    let replaced = m
        .put_checkpoint(b"body2", 2, &etag_header, &"a".repeat(64), Some(&etag))
        .unwrap();
    assert_eq!(m.checkpoint_slot(), Some((replaced.clone(), 2)));
    let tuple = m.get_checkpoint().unwrap().unwrap();
    assert_eq!((tuple.etag, tuple.seq), (replaced, 2));
    // Checkpoint disabled: 404 class refusal.
    let off = seeded_vault(false, None);
    let off_etag = header_etag(&off);
    assert_eq!(
        off.put_checkpoint(b"body", 1, &off_etag, &"a".repeat(64), None),
        Err(RemoteError::NotFound)
    );
}

#[test]
fn damaged_checkpoint_is_a_server_failure_not_unchecked_bytes() {
    let m = seeded_vault(true, None);
    let etag_header = header_etag(&m);
    m.put_checkpoint(b"intact", 1, &etag_header, &"a".repeat(64), None)
        .unwrap();
    m.damage_checkpoint(b"flipped".to_vec());
    assert!(matches!(m.get_checkpoint(), Err(RemoteError::Network(_))));
    // Serving the intact bytes again is fine once the damage is gone.
    m.damage_checkpoint(b"intact".to_vec());
    assert_eq!(m.get_checkpoint().unwrap().unwrap().bytes, b"intact");
}

#[test]
fn gc_fixture_tracks_plans_marks_and_candidates() {
    let m = seeded_vault(true, Some(GcMode::Plan));
    let etag_header = header_etag(&m);
    let body = b"payload".to_vec();
    let live = *blake3::hash(&body).as_bytes();
    m.store_blob_unchecked(live, body);
    let dropped = [9u8; 32];
    m.store_blob_unchecked(dropped, b"candidate".to_vec());
    let head = m.log_head().unwrap();
    assert_eq!(head, 0);
    // A plan names a head the server must still serve, under the current header.
    assert_eq!(
        m.gc_create_plan(&"a".repeat(32), 5, &etag_header, "current-only"),
        Err(RemoteError::HeadMismatch { head: 0 })
    );
    m.append_log(&[7; 16], b"record", None).unwrap();
    let head = m.log_head().unwrap();
    assert_eq!(
        m.gc_create_plan(&"a".repeat(32), head, OTHER_ETAG, "current-only"),
        Err(RemoteError::PreconditionFailed)
    );
    let started = m
        .gc_create_plan(&"a".repeat(32), head, &etag_header, "current-only")
        .unwrap();
    // Idempotent reuse under the same request id and parameters.
    let reused = m
        .gc_create_plan(&"a".repeat(32), head, &etag_header, "current-only")
        .unwrap();
    assert_eq!(started.plan, reused.plan);
    // Same id, different parameters: request_conflict.
    assert_eq!(
        m.gc_create_plan(
            &"a".repeat(32),
            head,
            &etag_header,
            "history-and-reservations"
        ),
        Err(RemoteError::Conflict("request_conflict".into()))
    );
    // One open plan at a time.
    assert_eq!(
        m.gc_create_plan(&"b".repeat(32), head, &etag_header, "current-only"),
        Err(RemoteError::Conflict("busy".into()))
    );
    // Pages are consecutive.
    assert_eq!(
        m.gc_put_marks(&started.plan, 1, &[live]),
        Err(RemoteError::Conflict("page_conflict".into()))
    );
    m.gc_put_marks(&started.plan, 0, &[live]).unwrap();
    // Identical retry is accepted; different bytes are a conflict.
    m.gc_put_marks(&started.plan, 0, &[live]).unwrap();
    assert_eq!(
        m.gc_put_marks(&started.plan, 0, &[dropped]),
        Err(RemoteError::Conflict("page_conflict".into()))
    );
    // Sealing must match the marks exactly.
    assert_eq!(
        m.gc_seal_plan(&started.plan, 1, 2, &"d".repeat(64)),
        Err(RemoteError::BadRequest("seal does not match marks".into()))
    );
    let mut digest = blake3::Hasher::new();
    digest.update(&live);
    let digest = digest.finalize().to_hex().to_string();
    let sealed = m.gc_seal_plan(&started.plan, 1, 1, &digest).unwrap();
    assert_eq!(sealed.state, "report");
    assert!(!sealed.sweepable);
    assert_eq!(sealed.reason.as_deref(), Some("legacy_v1"));
    assert_eq!(sealed.candidate_ids, Some(1));
    assert_eq!(sealed.candidate_bytes, Some(9));
    assert_eq!(sealed.manifest_digest.as_deref(), Some(digest.as_str()));
    // Identical seal is idempotent; a different seal is a conflict.
    assert_eq!(
        m.gc_seal_plan(&started.plan, 1, 1, &digest).unwrap().state,
        "report"
    );
    assert_eq!(
        m.gc_seal_plan(&started.plan, 1, 1, &"e".repeat(64)),
        Err(RemoteError::Conflict("page_conflict".into()))
    );
    // Marks are frozen after seal.
    assert_eq!(
        m.gc_put_marks(&started.plan, 0, &[live]),
        Err(RemoteError::Conflict("page_conflict".into()))
    );
    // Candidates: the dropped blob only, paginated.
    let page = m.gc_candidates(&started.plan, None, 256).unwrap();
    assert_eq!(page.items, [(hex::encode(dropped), 9)]);
    assert_eq!(page.next, Some(hex::encode(dropped)));
    let after = m
        .gc_candidates(&started.plan, Some(&hex::encode(dropped)), 256)
        .unwrap();
    assert!(after.items.is_empty());
    // Status of an unknown plan: 404.
    assert_eq!(
        m.gc_plan_status(&"f".repeat(32)),
        Err(RemoteError::NotFound)
    );
    let status = m.gc_plan_status(&started.plan).unwrap();
    assert_eq!(status, sealed);
}
