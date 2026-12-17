//! C5/M4/S2 Core consumer regressions; neither fixture is device acceptance.
use super::*;
use ssync_core::{SsyncError, TransferPolicy};
use ssync_net::CallKind;
use std::{thread, time::Duration};

#[test]
fn thumbnail_fallback_truncation_missing_and_corrupt_items_use_verified_reads() {
    for mode in 0..4 {
        let f = Fixture::new();
        let map: fn(
            ssync_net::RemoteResult<ssync_net::BatchFetchResult>,
        ) -> ssync_net::RemoteResult<ssync_net::BatchFetchResult> = match mode {
            0 => {
                (|_| Err(ssync_net::RemoteError::NotFound))
                    as fn(
                        ssync_net::RemoteResult<ssync_net::BatchFetchResult>,
                    )
                        -> ssync_net::RemoteResult<ssync_net::BatchFetchResult>
            }
            1 => |r| {
                r.map(|mut r| {
                    r.items.truncate(1);
                    r.truncated = true;
                    r
                })
            },
            2 => |r| {
                r.map(|mut r| {
                    r.items[0].bytes = None;
                    r
                })
            },
            _ => |r| {
                r.map(|mut r| {
                    r.items[0].bytes.as_mut().unwrap()[0] ^= 1;
                    r
                })
            },
        };
        let v = f.open_remote(tap::Tap::new(f.remote.clone(), |_| {}).map_fetch(map));
        v.configure(URL.into(), TOKEN.into(), "fallback".into())
            .unwrap();
        v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
            .unwrap();
        populate(&f, &v);
        let owner = v.begin_focus().unwrap();
        v.replace_focus(owner.clone(), 1, Some(id(1)), vec![text(10), text(11)])
            .unwrap();
        let result = v.thumbnail_step(owner).unwrap();
        assert_eq!(result.len(), 2);
        assert!(result.iter().all(|r| r.bytes.as_deref() == Some(JPEG)));
        assert_eq!(
            f.remote.call_count(CallKind::GetBlob),
            if mode == 0 { 2 } else { 1 }
        );
    }
}

#[test]
fn missing_thumbnail_does_not_poison_other_results() {
    let (f, v) = Fixture::configured();
    let a = f.info(b"a", Some(JPEG));
    let b = f.info(b"b", Some(JPEG));
    let missing: fmt::Hash = a
        .thumb
        .as_ref()
        .unwrap()
        .blob_id
        .as_slice()
        .try_into()
        .unwrap();
    f.remote.remove_blob(&missing);
    f.append(vec![file(10, 0, "missing", a), file(11, 0, "valid", b)]);
    v.sync_now().unwrap();
    let owner = v.begin_focus().unwrap();
    v.replace_focus(
        owner.clone(),
        1,
        Some(fmt::ROOT_ID),
        vec![text(10), text(11)],
    )
    .unwrap();
    let results = v.thumbnail_step(owner.clone()).unwrap();
    assert!(results[0].failed);
    assert_eq!(results[1].bytes.as_deref(), Some(JPEG));
    assert!(!results[1].failed);
    assert!(v.thumbnail_step(owner).unwrap().is_empty());
}

#[test]
fn pin_batch_does_not_publish_digest_matching_ciphertext_in_wrong_file_context() {
    let (f, v) = Fixture::configured();
    let mut wrong = f.info(b"wrong context", None);
    wrong.file_key = FileKey::generate().unwrap().as_bytes().to_vec();
    let good = f.info(b"healthy pin", None);
    let (wrong_id, good_id) = (wrong.chunk_id(0).unwrap(), good.chunk_id(0).unwrap());
    f.append(vec![file(10, 0, "wrong", wrong), file(11, 0, "good", good)]);
    v.sync_now().unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    let progress = v.pin_download_step(u64::MAX).unwrap();
    assert_eq!((progress.failed_files, progress.remaining_files), (1, 1));
    assert_eq!(
        progress.downloaded_bytes,
        2 * (13 + 41) + (11 + 41) + 2 * 37
    );
    assert!(!f.blob_path(wrong_id).exists());
    assert!(f.blob_path(good_id).exists());
    assert_eq!(f.remote.call_count(CallKind::BatchFetch), 1);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 1);
}

#[test]
fn queued_parent_projection_tracks_moves_and_reopen() {
    let (f, v) = Fixture::configured();
    populate(&f, &v);
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    v.pin_download_step(0).unwrap();
    let info = f.info(b"moved", None);
    f.append(vec![file(10, 2, "moved", info)]);
    v.sync_now().unwrap();
    assert_eq!(
        f.db()
            .query_row("SELECT parent FROM pin_ready WHERE id=?", [id(10)], |r| {
                r.get::<_, fmt::Id>(0)
            })
            .unwrap(),
        id(2)
    );
    let key = v.export_session_key().unwrap();
    v.lock().unwrap();
    v.unlock_with_session_key(key).unwrap();
    v.set_active_folder(Some(id(2))).unwrap();
    assert!(v.pin_download_step(u64::MAX).unwrap().done);
    assert_eq!(
        f.db()
            .query_row("SELECT count(*) FROM pin_ready", [], |r| r.get::<_, u64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn window_bound_is_atomic_and_duplicate_demand_is_coalesced() {
    let (f, v) = Fixture::configured();
    populate(&f, &v);
    let owner = v.begin_focus().unwrap();
    v.replace_focus(owner.clone(), 1, Some(id(1)), vec![text(10), text(10)])
        .unwrap();
    assert!(matches!(
        v.replace_focus(owner.clone(), 2, Some(id(2)), vec![text(26); 257]),
        Err(SsyncError::InvalidArgument(_))
    ));
    assert_eq!(v.active_folder().unwrap(), Some(id(1)));
    assert_eq!(v.thumbnail_step(owner.clone()).unwrap().len(), 1);
    assert!(v.thumbnail_step(owner).unwrap().is_empty());
}

fn setup(f: &Fixture, gate: &tap::Gate) -> Vault {
    let v = f.open_remote(gate.remote(f.remote.clone()));
    v.configure(URL.into(), TOKEN.into(), "focus".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    v
}
fn catalogue(f: &Fixture) -> Vec<Op> {
    let mut ops = vec![dir(1, 0, "A"), dir(2, 0, "B"), dir(3, 2, "nested")];
    for n in 10..30 {
        ops.push(file(
            n,
            if n < 26 { 1 } else { 3 },
            "image",
            f.info(b"content", Some(JPEG)),
        ));
    }
    ops
}

fn populate(f: &Fixture, v: &Vault) {
    f.append(catalogue(f));
    v.sync_now().unwrap();
}

#[test]
fn owner_replacement_stale_sequences_root_back_lock_and_forget() {
    let (f, v) = Fixture::configured();
    populate(&f, &v);
    let a = v.begin_focus().unwrap();
    assert!(
        v.replace_focus(a.clone(), 1, Some(id(1)), vec![text(10)])
            .unwrap()
    );
    assert!(
        v.replace_focus(a.clone(), 3, Some(id(1)), vec![text(11)])
            .unwrap()
    );
    assert!(!v.replace_focus(a.clone(), 2, Some(id(2)), vec![]).unwrap());
    assert_eq!(v.active_folder().unwrap(), Some(id(1)));
    let b = v.begin_focus().unwrap();
    assert!(!v.release_focus(a.clone()).unwrap());
    assert!(!v.replace_focus(a.clone(), 4, Some(id(2)), vec![]).unwrap());
    assert!(
        v.replace_focus(b.clone(), 1, Some(fmt::ROOT_ID), vec![])
            .unwrap()
    );
    assert!(v.replace_focus(b.clone(), 2, None, vec![]).unwrap());
    assert!(v.release_focus(b.clone()).unwrap());
    assert_eq!(v.thumbnail_step(b), Err(SsyncError::Cancelled));
    let key = v.export_session_key().unwrap();
    let c = v.begin_focus().unwrap();
    v.lock().unwrap();
    assert_eq!(v.release_focus(c.clone()), Err(SsyncError::Locked));
    v.unlock_with_session_key(key).unwrap();
    assert!(!v.replace_focus(c, 1, Some(id(1)), vec![]).unwrap());
    let d = v.begin_focus().unwrap();
    v.reset().unwrap();
    assert_eq!(v.release_focus(d), Err(SsyncError::NotConfigured));
}

#[test]
fn thumbnails_batch_demote_old_demand_and_serve_background_by_fourth_window() {
    let (f, v) = Fixture::configured();
    populate(&f, &v);
    let owner = v.begin_focus().unwrap();
    v.replace_focus(owner.clone(), 1, Some(id(2)), (26..30).map(text).collect())
        .unwrap();
    v.replace_focus(owner.clone(), 2, Some(id(1)), (10..26).map(text).collect())
        .unwrap();
    for _ in 0..3 {
        let result = v.thumbnail_step(owner.clone()).unwrap();
        assert_eq!(result.len(), 4);
        assert!(
            result
                .iter()
                .all(|r| r.id < text(26) && r.bytes.as_deref() == Some(JPEG) && r.revision == 2)
        );
    }
    let background = v.thumbnail_step(owner.clone()).unwrap();
    assert_eq!(background.len(), 4);
    assert!(background.iter().all(|r| r.id >= text(26)));
    assert_eq!(f.remote.call_count(CallKind::BatchFetch), 4);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 0);
    v.set_transfer_policy(TransferPolicy {
        paused: true,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        v.thumbnail_step(owner.clone()),
        Err(SsyncError::PolicyBlocked)
    );
    v.set_transfer_policy(TransferPolicy::default()).unwrap();
    assert_eq!(v.thumbnail_step(owner.clone()).unwrap().len(), 4);
    assert!(v.thumbnail_step(owner).unwrap().is_empty());
}

#[test]
fn thumbnail_a_b_a_mid_batch_preserves_cache_and_tags_old_results() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = setup(&f, &gate);
    populate(&f, &v);
    let owner = v.begin_focus().unwrap();
    v.replace_focus(owner.clone(), 1, Some(id(1)), vec![text(10), text(11)])
        .unwrap();
    let events = gate.arm(&[CallKind::BatchFetch]);
    thread::scope(|s| {
        let w = s.spawn(|| v.thumbnail_step(owner.clone()));
        let (_, release) = events.recv_timeout(Duration::from_secs(10)).unwrap();
        v.replace_focus(owner.clone(), 2, Some(id(2)), vec![text(26), text(27)])
            .unwrap();
        v.replace_focus(owner.clone(), 3, Some(id(1)), vec![text(10), text(11)])
            .unwrap();
        assert!(
            !v.replace_focus(owner.clone(), 2, Some(id(2)), vec![])
                .unwrap()
        );
        gate.disarm();
        release.send(()).unwrap();
        assert!(w.join().unwrap().unwrap().iter().all(|r| r.revision == 1));
    });
    let before = f.remote.call_count(CallKind::BatchFetch);
    let result = v.thumbnail_step(owner.clone()).unwrap();
    assert!(
        result
            .iter()
            .all(|r| r.revision == 3 && r.bytes.as_deref() == Some(JPEG))
    );
    assert_eq!(f.remote.call_count(CallKind::BatchFetch), before);
    assert_eq!(v.thumbnail_step(owner).unwrap().len(), 2);
}

#[test]
fn pins_batch_one_part_per_file_reselect_and_bound_background_delay() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = setup(&f, &gate);
    populate(&f, &v);
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    v.set_active_folder(Some(id(1))).unwrap();
    assert!(v.pin_foreground(ROOT_ID.into()).unwrap());
    assert!(!v.pin_foreground(text(2)).unwrap());
    let events = gate.arm(&[CallKind::BatchFetch]);
    thread::scope(|s| {
        let w = s.spawn(|| v.pin_download_step(u64::MAX));
        let (_, release) = events.recv_timeout(Duration::from_secs(10)).unwrap();
        v.set_active_folder(Some(id(2))).unwrap();
        release.send(()).unwrap();
        let (_, release) = events.recv_timeout(Duration::from_secs(10)).unwrap();
        // A's four in-flight chunks are durable, B is now dispatched next.
        assert_eq!(
            f.db()
                .query_row("SELECT count(*) FROM local", [], |r| r.get::<_, u64>(0))
                .unwrap(),
            4
        );
        gate.disarm();
        release.send(()).unwrap();
        assert!(w.join().unwrap().unwrap().done);
    });
    assert!(f.remote.call_count(CallKind::BatchFetch) >= 5);
    let before = f.remote.call_count(CallKind::GetBlob);
    assert!(v.pin_download_step(u64::MAX).unwrap().done);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), before);
}

#[test]
fn pinned_background_progress_survives_repeated_tiny_foreground_steps() {
    let (f, v) = Fixture::configured();
    let a = f.info(&vec![1; CS * 8], None);
    let b = f.info(b"background", None);
    let path = f.blob_path(b.chunk_id(0).unwrap());
    f.append(vec![
        dir(1, 0, "A"),
        dir(2, 0, "B"),
        file(10, 1, "large", a),
        file(20, 2, "small", b),
    ]);
    v.sync_now().unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    for _ in 0..4 {
        // Even repeated navigation cannot reset fairness debt.
        v.set_active_folder(None).unwrap();
        v.set_active_folder(Some(id(1))).unwrap();
        v.pin_download_step(1).unwrap();
    }
    assert!(path.exists());
    assert!(v.pin_download_step(0).unwrap().remaining_bytes > 0);
    assert!(v.pin_download_step(u64::MAX).unwrap().done);
}

#[test]
fn scrolled_out_thumbnails_keep_fifo_and_deleted_demand_does_not_poison_window() {
    let (f, v) = Fixture::configured();
    populate(&f, &v);
    let owner = v.begin_focus().unwrap();
    for (revision, demand) in [
        (1, vec![text(10), text(11)]),
        (2, vec![text(12)]),
        (3, vec![text(13)]),
    ] {
        assert!(
            v.replace_focus(owner.clone(), revision, Some(id(1)), demand)
                .unwrap()
        );
    }
    let base = f.remote.log_head().unwrap();
    f.append(vec![Op::remove(id(11), base)]);
    v.sync_now().unwrap();
    let ids = |results: Vec<ssync_core::focus::ThumbnailResult>| {
        results.into_iter().map(|r| r.id).collect::<Vec<_>>()
    };
    assert_eq!(ids(v.thumbnail_step(owner.clone()).unwrap()), [text(13)]);
    assert_eq!(
        ids(v.thumbnail_step(owner.clone()).unwrap()),
        [text(10), text(12)]
    );
    assert!(v.thumbnail_step(owner).unwrap().is_empty());
}

#[test]
fn replacement_window_cannot_receive_retired_owners_bytes() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = setup(&f, &gate);
    populate(&f, &v);
    let a = v.begin_focus().unwrap();
    v.replace_focus(a.clone(), 1, Some(id(1)), vec![text(10), text(11)])
        .unwrap();
    let events = gate.arm(&[CallKind::BatchFetch]);
    let b = thread::scope(|s| {
        let w = s.spawn(|| v.thumbnail_step(a.clone()));
        let (_, release) = events.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(v.thumbnail_step(a.clone()), Err(SsyncError::Cancelled));
        let b = v.begin_focus().unwrap();
        v.replace_focus(b.clone(), 1, Some(id(2)), vec![text(26), text(27)])
            .unwrap();
        assert!(!v.release_focus(a.clone()).unwrap());
        gate.disarm();
        release.send(()).unwrap();
        assert_eq!(w.join().unwrap(), Err(SsyncError::Cancelled));
        b
    });
    assert_eq!(
        f.db()
            .query_row("SELECT count(*) FROM local", [], |r| r.get::<_, u64>(0))
            .unwrap(),
        2
    );
    let results = v.thumbnail_step(b).unwrap();
    assert_eq!(
        results.iter().map(|r| &r.id).collect::<Vec<_>>(),
        [&text(26), &text(27)]
    );
}

#[test]
fn sync_during_thumbnail_batch_retries_the_current_version_without_caching_old_reply() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = setup(&f, &gate);
    let stale = f.info(b"old", Some(JPEG));
    let stale_id: fmt::Hash = stale
        .thumb
        .as_ref()
        .unwrap()
        .blob_id
        .as_slice()
        .try_into()
        .unwrap();
    f.append(vec![
        file(10, 0, "old", stale),
        file(11, 0, "other", f.info(b"other", Some(JPEG))),
    ]);
    v.sync_now().unwrap();
    let owner = v.begin_focus().unwrap();
    v.replace_focus(
        owner.clone(),
        1,
        Some(fmt::ROOT_ID),
        vec![text(10), text(11)],
    )
    .unwrap();
    let events = gate.arm(&[CallKind::BatchFetch]);
    thread::scope(|s| {
        let work = s.spawn(|| v.thumbnail_step(owner.clone()));
        let (_, release) = events.recv_timeout(Duration::from_secs(10)).unwrap();
        f.append(vec![file(10, 0, "new", f.info(b"new", None))]);
        v.sync_now().unwrap();
        gate.disarm();
        release.send(()).unwrap();
        assert_eq!(work.join().unwrap(), Err(SsyncError::Cancelled));
    });
    assert!(!f.blob_path(stale_id).exists());
    let results = v.thumbnail_step(owner).unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].id, text(10));
    assert_eq!(results[0].bytes, None);
    assert!(!results[0].failed);
    assert_eq!(results[1].bytes.as_deref(), Some(JPEG));
}

// This wraps a real HTTP peer only to pause Core after the server's response and
// verify the exact requested blob IDs. Run against a pinned server release build.
#[test]
#[ignore = "requires SSYNC_SERVER_BIN with the Phase 3 fetch-batch route"]
fn real_peer_focus_batch_switch_in_both_modes() {
    use std::{
        io::{BufRead, BufReader},
        process::{Child, Command, Stdio},
    };

    struct Peer(Child);
    impl Drop for Peer {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    for extensions in [false, true] {
        let data = tempfile::tempdir_in("/tmp").unwrap();
        let mut command = Command::new(std::env::var_os("SSYNC_SERVER_BIN").unwrap());
        command
            .arg("--data-dir")
            .arg(data.path())
            .args(["--listen", "127.0.0.1:0"])
            .env("SSYNC_TOKENS", TOKEN)
            .stdout(Stdio::piped());
        if extensions {
            command.args([
                "--enable-checkpoint",
                "--enable-gc",
                "--enable-scrub",
                "--enable-limits",
            ]);
        }
        let mut peer = Peer(command.spawn().unwrap());
        let mut line = String::new();
        BufReader::new(peer.0.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let url = format!(
            "http://{}",
            line.trim().strip_prefix("listening on ").unwrap()
        );
        let http = ssync_net::HttpRemote::new(&url, TOKEN).unwrap();
        let health = http.health().unwrap();
        assert!(health.has_capability("fetch_batch"));
        assert_eq!(health.has_capability("checkpoint"), extensions);
        http.create_vault(&SECRETS.0.to_json().unwrap()).unwrap();

        let f = Fixture::new();
        let ops = catalogue(&f);
        let mut chunks = Vec::new();
        let mut thumbs = Vec::new();
        for op in ops.iter().skip(3) {
            let Some(fmt::record::op::Kind::Put(node)) = &op.kind else {
                unreachable!()
            };
            let file = node.file.as_ref().unwrap();
            chunks.push(file.chunk_id(0).unwrap());
            thumbs.push(
                file.thumb
                    .as_ref()
                    .unwrap()
                    .blob_id
                    .as_slice()
                    .try_into()
                    .unwrap(),
            );
        }
        for blob in chunks.iter().chain(&thumbs) {
            http.put_blob(blob, &f.remote.get_blob(blob).unwrap())
                .unwrap();
        }
        let record = LogRecord {
            device_id: id(99).to_vec(),
            device_counter: 1,
            ops,
            ..Default::default()
        };
        let rid = fmt::random_id().unwrap();
        let bytes =
            fmt::seal_record(&SECRETS.1.log_key(), SECRETS.0.vault_id(), &rid, &record).unwrap();
        assert_eq!(http.append_log(&rid, &bytes, Some(0)).unwrap(), 1);
        let trace = tap::BatchTrace::default();
        let gate = tap::Gate::default();
        let v = f.open_remote(gate.remote_with_batch_trace(http, Some(trace.clone())));
        v.configure(url, TOKEN.into(), "real-focus".into()).unwrap();
        v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
            .unwrap();
        v.sync_now().unwrap();

        let owner = v.begin_focus().unwrap();
        v.replace_focus(owner.clone(), 1, Some(id(1)), (10..18).map(text).collect())
            .unwrap();
        let events = gate.arm(&[CallKind::BatchFetch]);
        thread::scope(|s| {
            let old = s.spawn(|| v.thumbnail_step(owner.clone()));
            let (_, release) = events.recv_timeout(Duration::from_secs(10)).unwrap();
            v.replace_focus(owner.clone(), 2, Some(id(2)), (26..30).map(text).collect())
                .unwrap();
            gate.disarm();
            release.send(()).unwrap();
            assert!(
                old.join()
                    .unwrap()
                    .unwrap()
                    .iter()
                    .all(|r| r.revision == 1 && r.bytes.as_deref() == Some(JPEG))
            );
        });
        assert_eq!(
            v.thumbnail_step(owner.clone())
                .unwrap()
                .iter()
                .map(|r| r.id.clone())
                .collect::<Vec<_>>(),
            (26..30).map(text).collect::<Vec<_>>()
        );
        assert!(
            v.thumbnail_step(owner.clone())
                .unwrap()
                .iter()
                .all(|r| r.revision == 2 && r.bytes.as_deref() == Some(JPEG))
        );
        assert_eq!(v.thumbnail_step(owner.clone()).unwrap().len(), 4);
        assert!(v.thumbnail_step(owner.clone()).unwrap().is_empty());
        assert_eq!(
            *trace.lock().unwrap(),
            [
                thumbs[0..4].to_vec(),
                thumbs[16..20].to_vec(),
                thumbs[4..8].to_vec()
            ]
        );
        trace.lock().unwrap().clear();
        v.clear_cache().unwrap();

        v.set_pinned(ROOT_ID.into(), true).unwrap();
        v.replace_focus(owner.clone(), 3, Some(id(1)), vec![])
            .unwrap();
        let events = gate.arm(&[CallKind::BatchFetch]);
        thread::scope(|s| {
            let step = s.spawn(|| v.pin_download_step(u64::MAX));
            let (_, release) = events.recv_timeout(Duration::from_secs(10)).unwrap();
            v.replace_focus(owner.clone(), 4, Some(id(2)), vec![])
                .unwrap();
            release.send(()).unwrap();
            let (_, release) = events.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_eq!(
                *trace.lock().unwrap(),
                [chunks[0..4].to_vec(), chunks[16..20].to_vec()]
            );
            assert!(chunks[0..4].iter().all(|&id| f.blob_path(id).exists()));
            gate.disarm();
            release.send(()).unwrap();
            assert!(step.join().unwrap().unwrap().done);
        });
        assert!(
            chunks
                .iter()
                .chain(&thumbs)
                .all(|&id| f.blob_path(id).exists())
        );
        let trace = trace.lock().unwrap();
        let unique = trace
            .iter()
            .flatten()
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(unique.len(), 40);
        assert_eq!(trace.iter().flatten().count(), unique.len());
        assert!(trace.iter().all(|window| window.len() == 4));
        eprintln!(
            "extensions={extensions}: 3 thumbnail and {} pin batch requests; all dispatch IDs and retained progress verified",
            trace.len()
        );
    }
}

#[test]
fn lock_during_thumbnail_batch_rejects_reply_and_old_owner() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = setup(&f, &gate);
    populate(&f, &v);
    let owner = v.begin_focus().unwrap();
    v.replace_focus(owner.clone(), 1, Some(id(1)), vec![text(10), text(11)])
        .unwrap();
    let key = v.export_session_key().unwrap();
    let events = gate.arm(&[CallKind::BatchFetch]);
    thread::scope(|s| {
        let w = s.spawn(|| v.thumbnail_step(owner.clone()));
        let (_, release) = events.recv_timeout(Duration::from_secs(10)).unwrap();
        v.lock().unwrap();
        gate.disarm();
        release.send(()).unwrap();
        assert_eq!(w.join().unwrap(), Err(SsyncError::Locked));
    });
    v.unlock_with_session_key(key).unwrap();
    assert_eq!(v.thumbnail_step(owner), Err(SsyncError::Cancelled));
    assert_eq!(
        f.db()
            .query_row("SELECT count(*) FROM local", [], |r| r.get::<_, u64>(0))
            .unwrap(),
        0
    );
}

const PREVIEWS: u64 = 96;

fn previews(f: &Fixture) -> (Vault, tap::BatchTrace) {
    let trace = tap::BatchTrace::default();
    let v = f.open_remote(
        tap::Gate::default().remote_with_batch_trace(f.remote.clone(), Some(trace.clone())),
    );
    v.configure(URL.into(), TOKEN.into(), "previews".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    let mut ops = vec![dir(1, 0, "grid"), dir(2, 0, "other")];
    for n in 0..PREVIEWS {
        ops.push(file(100 + n, 1, "p", f.info(b"x", Some(JPEG))));
    }
    f.append(ops);
    v.sync_now().unwrap();
    (v, trace)
}

#[test]
fn small_preview_grid_request_count_under_four_file_window() {
    let f = Fixture::new();
    let (v, trace) = previews(&f);
    let owner = v.begin_focus().unwrap();
    v.replace_focus(
        owner.clone(),
        1,
        Some(id(1)),
        (100..100 + PREVIEWS).map(text).collect(),
    )
    .unwrap();
    let mut served = 0;
    loop {
        let step = v.thumbnail_step(owner.clone()).unwrap();
        if step.is_empty() {
            break;
        }
        assert!(step.iter().all(|r| r.bytes.as_deref() == Some(JPEG)));
        served += step.len();
    }
    assert_eq!(served as u64, PREVIEWS);
    let trace = trace.lock().unwrap();
    assert_eq!(trace.len() as u64, PREVIEWS / 4);
    assert!(trace.iter().all(|w| w.len() == 4));
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 0);
}

fn grid(v: &Vault) -> String {
    let owner = v.begin_focus().unwrap();
    v.replace_focus(
        owner.clone(),
        1,
        Some(id(1)),
        (100..100 + PREVIEWS).map(text).collect(),
    )
    .unwrap();
    owner
}

fn drain(v: &Vault, owner: &str, budget: u64) -> usize {
    let mut served = 0;
    loop {
        let step = v.thumbnail_step_budgeted(owner.into(), budget).unwrap();
        if step.is_empty() {
            return served;
        }
        assert!(
            step.iter()
                .all(|r| r.bytes.as_deref() == Some(JPEG) && !r.failed)
        );
        served += step.len();
    }
}

fn thumb_len(f: &Fixture) -> u64 {
    let info = f.info(b"x", Some(JPEG));
    let blob = info.thumb.as_ref().unwrap().blob_id.clone();
    f.remote
        .stored_blob_len(blob.as_slice().try_into().unwrap())
        .unwrap() as u64
}

#[test]
fn maximum_thumbnail_is_published_from_batch_without_refetch() {
    let (f, v) = Fixture::configured();
    let large = vec![42; fmt::blob::MAX_THUMB_BYTES];
    f.append(vec![
        file(10, 0, "large", f.info(b"a", Some(&large))),
        file(11, 0, "small", f.info(b"b", Some(JPEG))),
    ]);
    v.sync_now().unwrap();
    let owner = v.begin_focus().unwrap();
    v.replace_focus(
        owner.clone(),
        1,
        Some(fmt::ROOT_ID),
        vec![text(10), text(11)],
    )
    .unwrap();
    let step = v.thumbnail_step_budgeted(owner, 16 << 20).unwrap();
    assert_eq!(step[0].bytes.as_deref(), Some(large.as_slice()));
    assert_eq!(step[1].bytes.as_deref(), Some(JPEG));
    assert_eq!(f.remote.call_count(CallKind::BatchFetch), 1);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 0);
}

#[test]
fn oversized_batch_item_does_not_reset_the_thumbnail_projection() {
    let f = Fixture::new();
    let trace = tap::BatchTrace::default();
    let mut tap = tap::Tap::new(f.remote.clone(), |_| {}).map_fetch(|r| {
        r.map(|mut r| {
            r.items[0].bytes.as_mut().unwrap().resize(2 << 20, 0);
            r
        })
    });
    tap.trace(trace.clone());
    let v = f.open_remote(tap);
    v.configure(URL.into(), TOKEN.into(), "oversized".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    let mut ops = vec![dir(1, 0, "grid")];
    for n in 100..112 {
        ops.push(file(n, 1, "p", f.info(b"x", Some(JPEG))));
    }
    f.append(ops);
    v.sync_now().unwrap();
    let owner = v.begin_focus().unwrap();
    v.replace_focus(
        owner.clone(),
        1,
        Some(id(1)),
        (100..112).map(text).collect(),
    )
    .unwrap();
    assert_eq!(drain(&v, &owner, 4 << 20), 12);
    let widths: Vec<_> = trace.lock().unwrap().iter().map(Vec::len).collect();
    assert_eq!(widths, [3, 9]);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 2);
}

#[test]
fn budgeted_small_preview_grid_fills_one_batch_after_first_window() {
    let f = Fixture::new();
    let (v, trace) = previews(&f);
    let owner = grid(&v);
    assert_eq!(drain(&v, &owner, 16 << 20) as u64, PREVIEWS);
    let lens: Vec<_> = trace.lock().unwrap().iter().map(Vec::len).collect();
    // The route is unconfirmed and no size observed: four files, then the rest.
    assert_eq!(lens, [4, PREVIEWS as usize - 4]);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 0);
    eprintln!(
        "budgeted 16 MiB: {PREVIEWS} previews in {} batch requests (four-file window: {})",
        lens.len(),
        PREVIEWS / 4
    );
}

#[test]
fn budgeted_window_respects_byte_cap_and_id_cap() {
    let f = Fixture::new();
    let (v, trace) = previews(&f);
    let unit = thumb_len(&f);
    let budget = 12 * (unit + 37) + 5;
    let owner = grid(&v);
    assert_eq!(drain(&v, &owner, budget) as u64, PREVIEWS);
    let trace = trace.lock().unwrap();
    // Unobserved, a thumbnail claims 1 MiB: one file, read alone. Observed but
    // unconfirmed by a batch reply: four. Then twelve framed replies fit.
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 1);
    assert_eq!(trace[0].len(), 4);
    assert!(trace[1..trace.len() - 1].iter().all(|w| w.len() == 12));
    assert!(trace.iter().all(|w| w.len() as u64 * (unit + 37) <= budget));
    assert_eq!(
        trace.iter().map(Vec::len).sum::<usize>() as u64,
        PREVIEWS - 1
    );

    // An unbounded budget is still capped at one request's 256 ids.
    let (f, v, trace) = {
        let f = Fixture::new();
        let trace = tap::BatchTrace::default();
        let v = f.open_remote(
            tap::Gate::default().remote_with_batch_trace(f.remote.clone(), Some(trace.clone())),
        );
        v.configure(URL.into(), TOKEN.into(), "ids".into()).unwrap();
        v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
            .unwrap();
        let mut ops = vec![dir(1, 0, "grid")];
        for n in 0..300 {
            ops.push(file(1000 + n, 1, "p", f.info(b"x", Some(JPEG))));
        }
        f.append(ops);
        v.sync_now().unwrap();
        (f, v, trace)
    };
    let owner = v.begin_focus().unwrap();
    v.replace_focus(
        owner.clone(),
        1,
        Some(id(1)),
        (1000..1004).map(text).collect(),
    )
    .unwrap();
    assert_eq!(drain(&v, &owner, u64::MAX), 4);
    v.replace_focus(
        owner.clone(),
        2,
        Some(id(1)),
        (1004..1260).map(text).collect(),
    )
    .unwrap();
    assert_eq!(drain(&v, &owner, u64::MAX), 256);
    let lens: Vec<_> = trace.lock().unwrap().iter().map(Vec::len).collect();
    assert_eq!(lens, [4, 256]);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 0);
}

#[test]
fn budgeted_window_keeps_three_to_one_tier_fairness() {
    let f = Fixture::new();
    let (v, trace) = previews(&f);
    let unit = thumb_len(&f);
    let owner = v.begin_focus().unwrap();
    v.replace_focus(
        owner.clone(),
        1,
        Some(id(1)),
        (100..112).map(text).collect(),
    )
    .unwrap();
    // Demote twelve, then show the remaining 84 as foreground.
    v.replace_focus(
        owner.clone(),
        2,
        Some(id(1)),
        (112..100 + PREVIEWS).map(text).collect(),
    )
    .unwrap();
    let budget = 8 * (unit + 37);
    let mut tiers = Vec::new();
    loop {
        let step = v.thumbnail_step_budgeted(owner.clone(), budget).unwrap();
        if step.is_empty() {
            break;
        }
        let fg = step.iter().all(|r| r.id >= text(112));
        assert!(fg || step.iter().all(|r| r.id < text(112)));
        tiers.push((fg, step.len()));
    }
    assert_eq!(
        tiers[..8],
        [
            (true, 1),
            (true, 4),
            (true, 8),
            (false, 8),
            (true, 8),
            (true, 8),
            (true, 8),
            (false, 4)
        ]
    );
    assert_eq!(tiers.iter().map(|t| t.1).sum::<usize>() as u64, PREVIEWS);
    assert_eq!(trace.lock().unwrap().len(), tiers.len() - 1);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 1);
}

#[test]
fn budgeted_window_stays_four_files_when_batch_route_is_refused() {
    let f = Fixture::new();
    let trace = tap::BatchTrace::default();
    let mut tap = tap::Tap::new(f.remote.clone(), |_| {})
        .map_fetch(|_| Err(ssync_net::RemoteError::NotFound));
    tap.trace(trace.clone());
    let v = f.open_remote(tap);
    v.configure(URL.into(), TOKEN.into(), "v1".into()).unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    let mut ops = vec![dir(1, 0, "grid")];
    for n in 0..PREVIEWS {
        ops.push(file(100 + n, 1, "p", f.info(b"x", Some(JPEG))));
    }
    f.append(ops);
    v.sync_now().unwrap();
    let owner = grid(&v);
    assert_eq!(drain(&v, &owner, 16 << 20) as u64, PREVIEWS);
    let trace = trace.lock().unwrap();
    assert_eq!(trace.len() as u64, PREVIEWS / 4);
    assert!(trace.iter().all(|w| w.len() == 4));
    assert_eq!(f.remote.call_count(CallKind::GetBlob) as u64, PREVIEWS);
}

#[test]
#[ignore = "requires SSYNC_SERVER_BIN with the Phase 3 fetch-batch route"]
fn real_peer_budgeted_preview_grid_batch_counts() {
    use std::{
        io::{BufRead, BufReader},
        process::{Command, Stdio},
        sync::atomic::{AtomicUsize, Ordering},
    };
    struct Peer(std::process::Child);
    impl Drop for Peer {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let data = tempfile::tempdir_in("/tmp").unwrap();
    let mut peer = Peer(
        Command::new(std::env::var_os("SSYNC_SERVER_BIN").unwrap())
            .arg("--data-dir")
            .arg(data.path())
            .args(["--listen", "127.0.0.1:0"])
            .env("SSYNC_TOKENS", TOKEN)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(peer.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let url = format!(
        "http://{}",
        line.trim().strip_prefix("listening on ").unwrap()
    );
    let http = ssync_net::HttpRemote::new(&url, TOKEN).unwrap();
    assert!(http.health().unwrap().has_capability("fetch_batch"));
    http.create_vault(&SECRETS.0.to_json().unwrap()).unwrap();

    let f = Fixture::new();
    let mut ops = vec![dir(1, 0, "grid")];
    for n in 0..PREVIEWS {
        let info = f.info(b"x", Some(JPEG));
        let thumb: fmt::Hash = info
            .thumb
            .as_ref()
            .unwrap()
            .blob_id
            .as_slice()
            .try_into()
            .unwrap();
        let chunk = info.chunk_id(0).unwrap();
        for blob in [thumb, chunk] {
            http.put_blob(&blob, &f.remote.get_blob(&blob).unwrap())
                .unwrap();
        }
        ops.push(file(100 + n, 1, "p", info));
    }
    let record = LogRecord {
        device_id: id(99).to_vec(),
        device_counter: 1,
        ops,
        ..Default::default()
    };
    let rid = fmt::random_id().unwrap();
    let bytes =
        fmt::seal_record(&SECRETS.1.log_key(), SECRETS.0.vault_id(), &rid, &record).unwrap();
    assert_eq!(http.append_log(&rid, &bytes, Some(0)).unwrap(), 1);

    static GETS: AtomicUsize = AtomicUsize::new(0);
    let trace = tap::BatchTrace::default();
    let mut tap = tap::Tap::new(http, |kind| {
        if kind == CallKind::GetBlob {
            GETS.fetch_add(1, Ordering::Relaxed);
        }
    });
    tap.trace(trace.clone());
    let v = f.open_remote(tap);
    v.configure(url, TOKEN.into(), "real-grid".into()).unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    v.sync_now().unwrap();
    let owner = grid(&v);
    assert_eq!(drain(&v, &owner, 16 << 20) as u64, PREVIEWS);
    let lens: Vec<_> = trace.lock().unwrap().iter().map(Vec::len).collect();
    assert_eq!(lens, [4, PREVIEWS as usize - 4]);
    assert_eq!(GETS.load(Ordering::Relaxed), 0);
    eprintln!(
        "real peer: {PREVIEWS} previews in {} POST fetch-batch {lens:?}, 0 GET (four-file window: {})",
        lens.len(),
        PREVIEWS / 4
    );
}
