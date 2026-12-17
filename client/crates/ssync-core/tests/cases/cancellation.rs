use super::*;
use ssync_core::{SsyncError, VaultState};
use ssync_net::CallKind;
use std::{fs, thread};

fn setup() -> (Fixture, Vault, tap::Gate) {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = f.open_remote(gate.remote(f.remote.clone()));
    v.configure(URL.into(), TOKEN.into(), "old".into()).unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    (f, v, gate)
}
fn configure(v: &Vault, device: &str) {
    v.configure(URL.into(), TOKEN.into(), device.into())
        .unwrap()
}

#[cfg(unix)]
#[test]
fn export_checks_output_identity_and_parent_on_return() {
    for case in ["replace", "replace and fail", "move parent", "settings"] {
        let (f, v, gate) = setup();
        f.append(vec![file(1, 0, "file", f.info(&vec![7; CS + 1], None))]);
        v.sync_now().unwrap();
        v.read_file(text(1), 0, 1).unwrap(); // write a partial file before the blocked GET
        let dir = f.tmp.path().join("restore");
        fs::create_dir(&dir).unwrap();
        let dest = dir.join("out");
        let moved = f.tmp.path().join("cache/restore");
        let rx = gate.arm(&[CallKind::GetBlob]);
        thread::scope(|s| {
            let task = s.spawn(|| v.export_file(text(1), dest.display().to_string()));
            let go = rx.recv().unwrap().1;
            gate.disarm();
            assert_eq!(dest.metadata().unwrap().len(), CS as u64);
            match case {
                "move parent" => fs::rename(&dir, &moved).unwrap(),
                "settings" => configure(&v, "new"),
                _ => {
                    fs::rename(&dest, dir.join("away")).unwrap();
                    fs::write(&dest, b"replacement").unwrap();
                    if case == "replace and fail" {
                        v.lock().unwrap();
                    }
                }
            }
            go.send(()).unwrap();
            let result = task.join().unwrap();
            if case == "settings" {
                result.unwrap();
                assert_eq!(fs::read(&dest).unwrap(), vec![7; CS + 1]);
            } else {
                assert!(result.is_err());
                if case == "move parent" {
                    assert!(!moved.join("out").exists());
                } else {
                    assert_eq!(fs::read(&dest).unwrap(), b"replacement");
                    assert!(!dir.join("away").exists());
                }
            }
        });
    }
}

#[test]
fn late_invalidation_preserves_finished_work_and_export_keeps_its_version() {
    for call in ["range", "export", "pin", "thumbnail"] {
        let (f, v, gate) = setup();
        let info = f.info(&vec![7; CS * 3], Some(JPEG));
        let first = info.chunk_id(0).unwrap();
        let seq = f.append(vec![file(1, 0, "old", info)]);
        v.sync_now().unwrap();
        // The first chunk is a hit. Its LRU changes only if this call reads it.
        v.read_file(text(1), 0, 1).unwrap();
        let used = || {
            f.db()
                .query_row("SELECT used FROM local WHERE blob=?", [first], |r| {
                    r.get::<_, u64>(0)
                })
                .unwrap()
        };
        let before = used();
        v.set_pinned(text(1), true).unwrap();
        let dest = f.tmp.path().join("out");
        let rx = gate.arm(&[CallKind::GetBlob]);
        thread::scope(|s| {
            let worker = s.spawn(|| match call {
                "range" => v.read_file(text(1), 0, (3 * CS) as u32).map(drop),
                "pin" => v.pin_download_step(u64::MAX).map(drop),
                "thumbnail" => v.thumbnail(text(1)).map(drop),
                _ => v.export_file(text(1), dest.display().to_string()),
            });
            if call != "thumbnail" {
                rx.recv().unwrap().1.send(()).unwrap();
            }
            let go = rx.recv().unwrap().1;
            gate.disarm();
            let chunks = if call == "thumbnail" { 1 } else { 2 };
            assert_eq!(
                v.storage_stats().unwrap().pinned_bytes,
                (chunks * (CS + 41)) as u64
            );
            match call {
                "range" => configure(&v, "new"),
                "pin" => v.set_pinned(text(1), false).unwrap(),
                _ => {
                    let mut next = file(1, 0, "new", f.info(b"new", Some(JPEG)));
                    edit(&mut next).base_seq = seq;
                    f.append(vec![next]);
                    v.sync_now().unwrap();
                }
            }
            go.send(()).unwrap();
            if call == "export" {
                assert_eq!(worker.join().unwrap(), Ok(()));
            } else {
                assert_eq!(worker.join().unwrap(), Err(SsyncError::Cancelled));
            }
        });
        let stats = v.storage_stats().unwrap();
        let chunks = match call {
            "export" => 3,
            "thumbnail" => 1,
            _ => 2,
        };
        assert_eq!(
            stats.pinned_bytes + stats.cache_bytes,
            (chunks * (CS + 41)) as u64
        );
        assert_eq!(stats.thumb_bytes, 0);
        if matches!(call, "range" | "export") {
            assert!(used() > before);
        } else {
            assert_eq!(used(), before);
        }
        if call == "export" {
            assert_eq!(fs::read(dest).unwrap(), vec![7; 3 * CS]);
        } else {
            assert!(!dest.exists());
        }
        assert_eq!(
            f.db()
                .query_row("SELECT count(*) FROM verified", [], |r| r
                    .get::<_, usize>(0))
                .unwrap(),
            usize::from(call == "export")
        );
        assert!(
            fs::read_dir(f.tmp.path().join("cache/blobs"))
                .unwrap()
                .all(|e| e.unwrap().file_type().unwrap().is_dir())
        );
    }
}

#[test]
fn cancelled_sync_installs_verified_header_then_complete_pages() {
    let (f, v, gate) = setup();
    let original = SECRETS.0.to_json().unwrap();
    let replace = |bytes: &[u8]| {
        f.remote
            .replace_vault(bytes, &f.remote.get_vault().unwrap().unwrap().etag)
            .unwrap()
    };
    let replacement = SECRETS
        .0
        .reset_password(&SECRETS.2, "new")
        .unwrap()
        .to_json()
        .unwrap();
    replace(&replacement);
    for i in 1..=8193 {
        f.append(vec![dir(i, 0, &format!("node-{i}"))]);
    }
    let rx = gate.arm(&[CallKind::ReadLog]);
    thread::scope(|s| {
        let sync = s.spawn(|| v.sync_now());
        let first = rx.recv().unwrap().1;
        assert_eq!(
            fs::read(f.tmp.path().join("data/header")).unwrap(),
            replacement
        );
        first.send(()).unwrap();
        rx.recv().unwrap().1.send(()).unwrap();
        let go = rx.recv().unwrap().1;
        assert_eq!(
            fs::read(f.tmp.path().join("data/header")).unwrap(),
            replacement
        );
        assert!((4096..=8192).contains(&v.child_count(ROOT_ID.into()).unwrap()));
        replace(&original);
        configure(&v, "new");
        go.send(()).unwrap();
        assert_eq!(sync.join().unwrap(), Err(SsyncError::Cancelled));
    });
    gate.disarm();
    assert!(
        (4096..=8192).contains(
            &f.db()
                .query_row("SELECT cursor FROM config", [], |r| r.get::<_, u64>(0))
                .unwrap()
        )
    );
    assert_eq!(v.sync_now().unwrap().applied_records, 8193);
}

#[test]
fn overtaken_initial_configure_leaves_only_the_winning_pending_settings() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = f.open_remote(gate.remote(f.remote.clone()));
    let rx = gate.arm(&[CallKind::GetVault]);
    thread::scope(|s| {
        let loser = s.spawn(|| v.configure(URL.into(), TOKEN.into(), "loser".into()));
        let go = rx.recv().unwrap().1;
        gate.disarm();
        configure(&v, "winner");
        go.send(()).unwrap();
        assert_eq!(loser.join().unwrap(), Err(SsyncError::Cancelled));
    });
    assert_eq!(v.state(), VaultState::Locked);
    assert!(!f.tmp.path().join("data/store.db").exists());
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    assert_eq!(
        f.db()
            .query_row("SELECT device FROM config", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "winner"
    );
}

#[test]
fn configure_cannot_revert_a_header_synced_during_its_get() {
    let (f, v, gate) = setup();
    let rx = gate.arm(&[CallKind::GetVault]);
    let next = SECRETS
        .0
        .reset_password(&SECRETS.2, "changed")
        .unwrap()
        .to_json()
        .unwrap();
    thread::scope(|s| {
        let loser = s.spawn(|| v.configure(URL.into(), TOKEN.into(), "loser".into()));
        let go = rx.recv().unwrap().1;
        gate.disarm();
        let tag = f.remote.get_vault().unwrap().unwrap().etag;
        f.remote.replace_vault(&next, &tag).unwrap();
        v.sync_now().unwrap();
        go.send(()).unwrap();
        assert_eq!(loser.join().unwrap(), Err(SsyncError::Cancelled));
    });
    assert_eq!(fs::read(f.tmp.path().join("data/header")).unwrap(), next);
    assert_eq!(
        f.db()
            .query_row("SELECT device FROM config", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "old"
    );
}

#[test]
fn poll_for_a_cursor_already_overtaken_by_sync_is_cancelled() {
    let (f, v, gate) = setup();
    f.append(vec![dir(1, 0, "new")]);
    let rx = gate.arm(&[CallKind::WaitLog]);
    thread::scope(|s| {
        let poll = s.spawn(|| v.wait_for_changes(0));
        let go = rx.recv().unwrap().1;
        v.sync_now().unwrap();
        go.send(()).unwrap();
        assert_eq!(poll.join().unwrap(), Err(SsyncError::Cancelled));
    });
    gate.disarm();
    assert!(!v.wait_for_changes(0).unwrap());
}

#[test]
fn overtaken_poll_and_configure_do_not_apply_stale_responses() {
    let (f, v, gate) = setup();
    let rx = gate.arm(&[CallKind::GetVault, CallKind::WaitLog]);
    thread::scope(|s| {
        let poll = s.spawn(|| v.wait_for_changes(0));
        let change = s.spawn(|| v.configure(URL.into(), TOKEN.into(), "loser".into()));
        let holds = [rx.recv().unwrap(), rx.recv().unwrap()];
        gate.disarm();
        configure(&v, "winner");
        for (_, go) in holds {
            go.send(()).unwrap()
        }
        assert_eq!(poll.join().unwrap(), Err(SsyncError::Cancelled));
        assert_eq!(change.join().unwrap(), Err(SsyncError::Cancelled));
    });
    assert_eq!(
        f.db()
            .query_row("SELECT device FROM config", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "winner"
    );
}

#[test]
fn lock_then_reunlock_retains_only_pre_lock_completed_blob() {
    let (f, v, gate) = setup();
    f.append(vec![file(1, 0, "x", f.info(&vec![1; CS + 1], None))]);
    v.sync_now().unwrap();
    let r = v.open_file(text(1)).unwrap();
    let rx = gate.arm(&[CallKind::GetBlob]);
    thread::scope(|s| {
        let task = s.spawn(|| r.read_next((CS + 1) as u32));
        rx.recv().unwrap().1.send(()).unwrap();
        let go = rx.recv().unwrap().1;
        let key = v.export_session_key().unwrap();
        v.lock().unwrap();
        v.unlock_with_session_key(key).unwrap();
        assert_eq!(v.storage_stats().unwrap().cache_bytes, (CS + 41) as u64);
        go.send(()).unwrap();
        assert_eq!(task.join().unwrap(), Err(SsyncError::Locked));
    });
    assert_eq!(v.storage_stats().unwrap().cache_bytes, (CS + 41) as u64);
}

#[test]
fn only_a_changed_pin_target_invalidates_inflight_downloads() {
    let (f, v, gate) = setup();
    f.append(vec![
        dir(2, 0, "folder"),
        file(1, 2, "x", f.info(b"x", None)),
    ]);
    v.sync_now().unwrap();
    v.set_pinned(text(2), true).unwrap();
    for hide in [false, true] {
        let rx = gate.arm(&[CallKind::GetBlob]);
        thread::scope(|s| {
            let task = s.spawn(|| v.pin_download_step(100));
            let go = rx.recv().unwrap().1;
            if hide {
                f.append(vec![Op::remove(id(2), 1)]);
            } else {
                f.append(vec![file(3, 0, "unrelated", f.info(b"y", None))]);
            }
            v.sync_now().unwrap();
            go.send(()).unwrap();
            let result = task.join().unwrap();
            if hide {
                assert_eq!(result, Err(SsyncError::Cancelled));
            } else {
                assert!(result.unwrap().done);
            }
        });
        gate.disarm();
        if !hide {
            v.set_pinned(text(2), false).unwrap();
            assert_eq!(v.clear_cache().unwrap(), 42);
            v.set_pinned(text(2), true).unwrap();
        }
    }
    assert_eq!(v.storage_stats().unwrap().cache_bytes, 0);
}

#[cfg(unix)]
#[test]
fn competing_gets_do_not_replace_an_already_published_inode() {
    use std::os::unix::fs::MetadataExt;
    let (f, v, gate) = setup();
    let info = f.info(b"x", None);
    let path = f.blob_path(info.chunk_id(0).unwrap());
    f.append(vec![file(1, 0, "x", info)]);
    v.sync_now().unwrap();
    v.set_pinned(text(1), true).unwrap();
    let rx = gate.arm(&[CallKind::GetBlob]);
    thread::scope(|s| {
        let reader = s.spawn(|| v.read_file(text(1), 0, 1));
        let first = rx.recv().unwrap().1;
        let pin = s.spawn(|| v.pin_download_step(1));
        let second = rx.recv().unwrap().1;
        first.send(()).unwrap();
        assert_eq!(reader.join().unwrap().unwrap(), b"x");
        let inode = path.metadata().unwrap().ino();
        second.send(()).unwrap();
        let p = pin.join().unwrap().unwrap();
        assert!(p.done);
        assert_eq!(p.downloaded_bytes, 42);
        assert_eq!(path.metadata().unwrap().ino(), inode);
    });
    assert_eq!(v.storage_stats().unwrap().pinned_bytes, 42);
}

#[test]
fn fixed_reader_ignores_settings_but_cannot_resume_in_a_new_session() {
    let (f, v, gate) = setup();
    f.append(vec![file(1, 0, "x", f.info(b"contents", None))]);
    v.sync_now().unwrap();
    for sequential in [false, true] {
        for lock in [false, true] {
            let reader = v.open_file(text(1)).unwrap();
            let rx = gate.arm(&[CallKind::GetBlob]);
            thread::scope(|s| {
                let r = s.spawn(|| {
                    if sequential {
                        reader.read_next(8)
                    } else {
                        reader.read(0, 8)
                    }
                });
                let go = rx.recv().unwrap().1;
                gate.disarm();
                if lock {
                    let k = v.export_session_key().unwrap();
                    v.lock().unwrap();
                    v.unlock_with_session_key(k).unwrap();
                } else {
                    configure(&v, "changed");
                }
                go.send(()).unwrap();
                let result = r.join().unwrap();
                if lock {
                    assert_eq!(result, Err(SsyncError::Locked));
                    assert_eq!(reader.size(), Err(SsyncError::Locked));
                } else {
                    assert_eq!(result.unwrap(), b"contents");
                }
            });
            let replacement = v.open_file(text(1)).unwrap();
            drop(reader);
            assert_eq!(replacement.size().unwrap(), 8);
            assert_eq!(v.state(), VaultState::Unlocked);
            v.clear_cache().unwrap();
        }
    }
}
