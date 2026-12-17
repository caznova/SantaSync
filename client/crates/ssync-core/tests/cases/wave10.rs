use super::*;
use ssync_core::SsyncError;

#[test]
fn failed_download_does_not_monopolize_small_step_budget() {
    let (f, v) = Fixture::configured();
    let mut bad = f.info(b"bad", None);
    bad.file_key = FileKey::generate().unwrap().as_bytes().to_vec();
    f.append(vec![
        file(1, 0, "bad", bad),
        file(2, 0, "good", f.info(b"ok", None)),
    ]);
    v.sync_now().unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    assert_eq!(v.pin_download_step(1).unwrap().failed_files, 1);
    assert_eq!(v.pin_download_step(1).unwrap().downloaded_bytes, 43);
    assert_eq!(
        v.get_node(text(2)).unwrap().local,
        ssync_core::LocalState::Full
    );
}

#[test]
fn explicit_pin_summaries_follow_moves_even_if_coverage_never_changes() {
    let (f, v) = Fixture::configured();
    f.append(vec![
        dir(1, 0, "a"),
        dir(2, 0, "b"),
        dir(3, 1, "move"),
        file(4, 3, "photo", f.info(b"abcdef", None)),
    ]);
    v.sync_now().unwrap();
    for n in [0, 1, 2, 3] {
        v.set_pinned(text(n), true).unwrap();
    }
    let check = || {
        for p in v.list_pins(0, 100).unwrap() {
            let s = v.folder_stats(p.node.id).unwrap();
            assert_eq!(
                (p.file_count, p.total_bytes, p.local_bytes),
                (s.file_count, s.total_bytes, s.local_bytes)
            );
        }
    };
    check();
    v.read_file(text(4), 0, 1).unwrap();
    check();
    f.append(vec![dir(3, 2, "move")]);
    v.sync_now().unwrap();
    check();
    v.set_pinned(text(3), false).unwrap();
    check();
    f.append(vec![Op::remove(id(2), 1)]);
    v.sync_now().unwrap();
    check();
    f.append(vec![dir(2, 0, "restored")]);
    v.sync_now().unwrap();
    check();
}

#[test]
fn reserve_refuses_only_misses_and_resets_on_open() {
    use ssync_net::CallKind;
    let (f, v) = Fixture::configured();
    f.append(vec![file(1, 0, "photo", f.info(b"photo", Some(JPEG)))]);
    v.sync_now().unwrap();
    v.read_file(text(1), 0, 1).unwrap();
    let gets = f.remote.call_count(CallKind::GetBlob);
    v.set_space_reserve(u64::MAX).unwrap();
    assert_eq!(v.read_file(text(1), 0, 1).unwrap(), b"p");
    assert_eq!(v.thumbnail(text(1)), Err(SsyncError::NoSpace));
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    assert_eq!(v.pin_download_step(100), Err(SsyncError::NoSpace));
    assert_eq!(f.remote.call_count(CallKind::GetBlob), gets);
    let key = v.export_session_key().unwrap();
    drop(v);
    let v = f.open();
    v.unlock_with_session_key(key).unwrap();
    assert_eq!(v.thumbnail(text(1)).unwrap().unwrap(), JPEG);
}

#[test]
fn pins_are_paged_by_display_then_id() {
    let (f, v) = Fixture::configured();
    f.append(vec![
        dir(4, 0, "a"),
        dir(2, 0, "z"),
        dir(1, 0, "a (2)"),
        dir(3, 0, "a"),
    ]);
    v.sync_now().unwrap();
    for n in 0..=4 {
        v.set_pinned(text(n), true).unwrap();
    }
    assert_eq!(v.pin_count().unwrap(), 5);
    assert_eq!(
        v.list_pins(1, 3)
            .unwrap()
            .iter()
            .map(|p| p.node.id.clone())
            .collect::<Vec<_>>(),
        [text(3), text(1), text(4)]
    );
    assert!(v.list_pins(10, 1).unwrap().is_empty());
    assert!(v.list_pins(0, 0).unwrap().is_empty());
    assert!(matches!(
        v.list_pins(0, 1001),
        Err(SsyncError::InvalidArgument(_))
    ));
    f.append(vec![Op::remove(id(3), 1)]);
    v.sync_now().unwrap();
    assert_eq!(v.pin_count().unwrap(), 4);
}

#[test]
fn wrong_context_is_rejected_without_evicting_a_valid_local_chunk() {
    let (f, v) = Fixture::configured();
    let good = f.info(b"picture", None);
    let blob = f.blob_path(good.chunk_id(0).unwrap());
    let mut bad = good.clone();
    bad.file_key = FileKey::generate().unwrap().as_bytes().to_vec();
    let mut thumb = f.info(b"", Some(JPEG));
    thumb.thumb.as_mut().unwrap().blob_id = good.chunk_ids.clone();
    f.append(vec![
        file(1, 0, "one", good),
        file(2, 0, "two", bad),
        file(3, 0, "three", thumb),
    ]);
    v.sync_now().unwrap();
    for call in ["range", "reader", "sequential", "export", "pin", "thumb"] {
        assert_eq!(v.read_file(text(1), 0, 7).unwrap(), b"picture");
        if call == "pin" {
            v.set_pinned(text(2), true).unwrap();
            assert_eq!(v.pin_download_step(100).unwrap().failed_files, 1);
            v.set_pinned(text(2), false).unwrap();
        } else {
            let result = match call {
                "range" => v.read_file(text(2), 0, 1).map(drop),
                "reader" => v.open_file(text(2)).unwrap().read(0, 1).map(drop),
                "sequential" => v.open_file(text(2)).unwrap().read_next(1).map(drop),
                "export" => v.export_file(text(2), f.tmp.path().join("out").display().to_string()),
                _ => v.thumbnail(text(3)).map(drop),
            };
            assert!(matches!(result, Err(SsyncError::Corrupt(_))));
        }
        assert!(blob.exists(), "{call} evicted shared ciphertext");
        assert_eq!(
            v.get_node(text(1)).unwrap().local,
            ssync_core::LocalState::Full
        );
    }
}

#[cfg(unix)]
#[test]
fn deleted_lease_name_does_not_allow_a_second_cache_writer() {
    let (f, _v) = Fixture::configured();
    std::fs::remove_file(f.tmp.path().join("cache/.ssync-vault.lock")).unwrap();
    let next = Vault::open(
        f.tmp.path().join("other").display().to_string(),
        f.tmp.path().join("cache").display().to_string(),
    );
    assert!(matches!(next, Err(SsyncError::Io(_))));
}

#[cfg(unix)]
#[test]
fn destructive_calls_refuse_either_replaced_root() {
    use std::fs;
    for root in ["data", "cache"] {
        for action in ["reset", "evict", "clear"] {
            let (f, v) = Fixture::configured();
            let info = f.info(b"cached", None);
            let blob = f.blob_path(info.chunk_id(0).unwrap());
            f.append(vec![file(1, 0, "f", info)]);
            v.sync_now().unwrap();
            v.read_file(text(1), 0, 1).unwrap();
            let path = f.tmp.path().join(root);
            let moved = f.tmp.path().join("original");
            fs::rename(&path, &moved).unwrap();
            fs::create_dir(&path).unwrap();
            let sentinel = path.join("header");
            fs::write(&sentinel, b"foreign").unwrap();
            let result = match action {
                "reset" => v.reset(),
                "clear" => v.clear_cache().map(drop),
                _ => v.evict_cache(1).map(drop),
            };
            assert!(
                matches!(result, Err(SsyncError::Io(_))),
                "{root} {action}: {result:?}"
            );
            assert_eq!(fs::read(&sentinel).unwrap(), b"foreign");
            fs::rename(&path, f.tmp.path().join("foreign")).unwrap();
            fs::rename(&moved, &path).unwrap();
            assert!(blob.exists());
            assert!(f.tmp.path().join("data/header").exists());
        }
    }
}

#[test]
fn watched_page_retry_then_restore_move_and_edit_a_thousand_files() {
    let (f, v) = Fixture::configured();
    f.append(vec![dir(2000, 0, "pinned"), dir(2001, 2000, "move")]);
    let info = f.info(b"", None);
    let batch = |parent, name: &str| {
        (1..=1000)
            .map(|n| file(n, parent, &format!("{name}{n}"), info.clone()))
            .collect()
    };
    let first = f.append(batch(2001, "before"));
    v.sync_now().unwrap();
    v.set_pinned(text(2000), true).unwrap();
    v.pin_download_step(0).unwrap(); // install the watcher
    let mut ops: Vec<_> = batch(2001, "after");
    for n in 1..=500 {
        ops[n - 1] = Op::remove(id(n as u64), first);
    }
    f.append(ops);
    let db = f.db();
    db.execute_batch("CREATE TRIGGER fail_commit BEFORE UPDATE OF cursor ON config BEGIN SELECT RAISE(ABORT,'retry'); END;").unwrap();
    assert!(v.sync_now().is_err());
    assert_eq!(v.child_count(text(2001)).unwrap(), 1000);
    db.execute_batch("DROP TRIGGER fail_commit").unwrap();
    assert!(v.sync_now().unwrap().changed);
    assert_eq!(v.child_count(text(2001)).unwrap(), 500);
    f.append(batch(2001, "restored"));
    v.sync_now().unwrap();
    assert_eq!(v.child_count(text(2001)).unwrap(), 1000);
    for parent in [0, 2000] {
        f.append(vec![dir(2001, parent, "move")]);
        v.sync_now().unwrap();
        assert_eq!(
            v.pin_download_step(0).unwrap().remaining_files,
            if parent == 0 { 0 } else { 1000 }
        );
    }
}
