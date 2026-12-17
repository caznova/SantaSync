//! Contract checks at completed response boundaries; no sleeps or simulated transport errors.
use super::*;
use ssync_core::SsyncError;
use ssync_net::CallKind;
use std::thread;

fn gated() -> (Fixture, Vault, tap::Gate) {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = f.open_remote(gate.remote(f.remote.clone()));
    v.configure(URL.into(), TOKEN.into(), "before".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    (f, v, gate)
}

#[test]
fn cancelled_range_keeps_only_first_complete_blob() {
    let (f, v, gate) = gated();
    let old = f.info(&vec![4; CS + 1], None);
    f.append(vec![file(1, 0, "movie", old)]);
    v.sync_now().unwrap();
    let events = gate.arm(&[CallKind::GetBlob]);
    let outcome = thread::scope(|s| {
        let read = s.spawn(|| v.read_file(text(1), 0, (CS + 1) as u32));
        events.recv().unwrap().1.send(()).unwrap();
        let second = events.recv().unwrap().1;
        gate.disarm();
        let mut replacement = file(1, 0, "movie", f.info(b"replacement", None));
        edit(&mut replacement).base_seq = 1;
        f.append(vec![replacement]);
        v.sync_now().unwrap();
        second.send(()).unwrap();
        read.join().unwrap()
    });
    assert_eq!(outcome, Err(SsyncError::Cancelled));
    assert_eq!(v.storage_stats().unwrap().cache_bytes, (CS + 41) as u64);
}

#[test]
fn cancelled_pin_step_keeps_only_first_complete_blob() {
    let (f, v, gate) = gated();
    f.append(vec![file(1, 0, "movie", f.info(&vec![1; CS + 1], None))]);
    v.sync_now().unwrap();
    v.set_pinned(text(1), true).unwrap();
    let events = gate.arm(&[CallKind::GetBlob]);
    let outcome = thread::scope(|s| {
        let step = s.spawn(|| v.pin_download_step(u64::MAX));
        events.recv().unwrap().1.send(()).unwrap();
        let second = events.recv().unwrap().1;
        gate.disarm();
        v.set_pinned(text(1), false).unwrap();
        second.send(()).unwrap();
        step.join().unwrap()
    });
    assert_eq!(outcome, Err(SsyncError::Cancelled));
    assert_eq!(v.storage_stats().unwrap().cache_bytes, (CS + 41) as u64);
}

#[test]
fn pin_step_does_not_count_ciphertext_installed_by_another_request() {
    let (f, v, gate) = gated();
    f.append(vec![file(1, 0, "pinned", f.info(b"one", None))]);
    v.sync_now().unwrap();
    v.set_pinned(text(1), true).unwrap();
    let events = gate.arm(&[CallKind::GetBlob]);
    let step = thread::scope(|s| {
        let pull = s.spawn(|| v.pin_download_step(100));
        let first = events.recv().unwrap().1;
        gate.disarm();
        let read = v.read_file(text(1), 0, 3);
        first.send(()).unwrap();
        assert_eq!(read.unwrap(), b"one");
        pull.join().unwrap().unwrap()
    });
    assert!(step.done);
    assert_eq!((step.downloaded_bytes, step.stored_bytes), (44, 0));
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 2);
    assert_eq!(v.storage_stats().unwrap().pinned_bytes, 44);
}

#[test]
fn pin_fetch_survives_unrelated_folder_creation() {
    let (f, v, gate) = gated();
    f.append(vec![file(1, 0, "pinned", f.info(b"one", None))]);
    v.sync_now().unwrap();
    v.set_pinned(text(1), true).unwrap();
    let events = gate.arm(&[CallKind::GetBlob]);
    let outcome = thread::scope(|s| {
        let pull = s.spawn(|| v.pin_download_step(100));
        let first = events.recv().unwrap().1;
        gate.disarm();
        f.append(vec![dir(2, 0, "unrelated")]);
        v.sync_now().unwrap();
        first.send(()).unwrap();
        pull.join().unwrap()
    });
    assert_eq!(outcome.map(|p| p.done), Ok(true));
}

#[test]
fn cancelled_sync_keeps_two_pages_and_resumes() {
    let (f, v, gate) = gated();
    for n in 1..=12291 {
        f.append(vec![dir(n, 0, &n.to_string())]);
    }
    let events = gate.arm(&[CallKind::ReadLog]);
    let outcome = thread::scope(|s| {
        let pull = s.spawn(|| v.sync_now());
        for _ in 0..3 {
            events.recv().unwrap().1.send(()).unwrap();
        }
        let fourth = events.recv().unwrap().1;
        // The fourth request can overlap page three, but pages one and two have committed.
        assert!((8192..=12288).contains(&v.child_count(ROOT_ID.into()).unwrap()));
        assert_eq!(v.search("8192".into(), 0, 1).unwrap()[0].id, text(8192));
        gate.disarm();
        v.configure(format!("{URL}/new-prefix"), TOKEN.into(), "after".into())
            .unwrap();
        fourth.send(()).unwrap();
        pull.join().unwrap()
    });
    assert_eq!(outcome, Err(SsyncError::Cancelled));
    assert!((8192..=12288).contains(&v.child_count(ROOT_ID.into()).unwrap()));
    assert_eq!(v.sync_now().unwrap().applied_records, 12291);
    assert_eq!(v.child_count(ROOT_ID.into()).unwrap(), 12291);
}

#[test]
fn fixed_reader_survives_settings_change_during_fetch() {
    let (f, v, gate) = gated();
    f.append(vec![file(1, 0, "one", f.info(b"one", None))]);
    v.sync_now().unwrap();
    let r = v.open_file(text(1)).unwrap();
    let events = gate.arm(&[CallKind::GetBlob]);
    let read = thread::scope(|s| {
        let read = s.spawn(|| r.read_next(3));
        let first = events.recv().unwrap().1;
        gate.disarm();
        v.configure(format!("{URL}/new-prefix"), TOKEN.into(), "after".into())
            .unwrap();
        first.send(()).unwrap();
        read.join().unwrap()
    });
    assert_eq!(read, Ok(b"one".to_vec()));
    assert_eq!(
        f.remote.call_count(CallKind::GetBlob),
        2,
        "old endpoint reply discarded"
    );
}

#[test]
fn export_finishes_original_version_after_remove() {
    let (f, v, gate) = gated();
    let seq = f.append(vec![file(1, 0, "one", f.info(b"one", None))]);
    v.sync_now().unwrap();
    let dest = f.tmp.path().join("exported");
    let events = gate.arm(&[CallKind::GetBlob]);
    let result = thread::scope(|s| {
        let export = s.spawn(|| v.export_file(text(1), dest.display().to_string()));
        let first = events.recv().unwrap().1;
        gate.disarm();
        f.append(vec![Op::remove(id(1), seq)]);
        v.sync_now().unwrap();
        first.send(()).unwrap();
        export.join().unwrap()
    });
    assert_eq!(result, Ok(()));
    assert_eq!(std::fs::read(dest).unwrap(), b"one");
}
