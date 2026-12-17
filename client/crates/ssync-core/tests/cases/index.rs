use super::*;
use ssync_core::{
    FolderStats, LocalState, NodeKind, PinState, SortKey, SsyncError, SyncResult, VaultState,
};
use ssync_net::{CallKind, RemoteError};
use std::{
    fs,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

#[test]
fn session_lifecycle_and_offline_open() {
    let f = Fixture::new();
    let v = f.open();
    assert_eq!(v.state(), VaultState::NotConfigured);
    assert_eq!(v.sync_now(), Err(SsyncError::NotConfigured));
    assert_eq!(f.remote.call_count(CallKind::GetVault), 0);
    assert!(
        v.probe_server(URL.into(), TOKEN.into())
            .unwrap()
            .vault_initialized
    );
    assert_eq!(v.state(), VaultState::NotConfigured);
    f.remote.fail_after(0, 1, RemoteError::Unauthorized);
    assert_eq!(
        v.configure(URL.into(), TOKEN.into(), "dev".into()),
        Err(SsyncError::Unauthorized)
    );
    assert_eq!(v.state(), VaultState::NotConfigured);
    v.configure(URL.into(), TOKEN.into(), "dev".into()).unwrap();
    assert_eq!(v.state(), VaultState::Locked);
    assert_eq!(v.get_node(ROOT_ID.into()), Err(SsyncError::Locked));
    assert_eq!(v.export_session_key(), Err(SsyncError::Locked));
    assert_eq!(
        v.unlock_with_password("wrong".into()),
        Err(SsyncError::WrongPassword)
    );
    assert!(matches!(
        v.unlock_with_recovery_key("invalid".into()),
        Err(SsyncError::InvalidArgument(_))
    ));
    v.unlock_with_password("pass phrase".into()).unwrap();
    assert_eq!(v.state(), VaultState::Unlocked);
    let session = v.export_session_key().unwrap();
    assert_eq!(session, SECRETS.1.as_bytes());
    v.lock().unwrap();
    assert_eq!(v.read_file(text(1), 0, 1), Err(SsyncError::Locked));
    assert_eq!(
        v.unlock_with_session_key(vec![0; 32]),
        Err(SsyncError::WrongPassword)
    );
    assert_eq!(v.state(), VaultState::Locked);
    drop(v);
    let calls = f.remote.call_count(CallKind::GetVault);
    let v = f.open();
    assert_eq!(v.state(), VaultState::Locked);
    v.unlock_with_session_key(session).unwrap();
    assert_eq!(calls, f.remote.call_count(CallKind::GetVault));
    let info = f.info(b"contents", None);
    let blob = f.blob_path(info.chunk_id(0).unwrap());
    f.append(vec![file(1, 0, "private", info)]);
    v.sync_now().unwrap();
    v.set_pinned(text(1), true).unwrap();
    v.pin_download_step(100).unwrap();
    assert!(blob.exists());
    let unrelated = blob.with_file_name("unrelated-user-file");
    fs::write(&unrelated, b"keep me").unwrap();
    v.reset().unwrap();
    assert_eq!(fs::read(unrelated).unwrap(), b"keep me");
    assert!(!blob.exists());
    assert_eq!(v.state(), VaultState::NotConfigured);
    drop(v);
    let v = f.open();
    assert_eq!(v.state(), VaultState::NotConfigured);
    v.configure(URL.into(), TOKEN.into(), "another dev".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    assert_eq!(v.child_count(ROOT_ID.into()).unwrap(), 0);
    assert!(v.list_pins(0, 1000).unwrap().is_empty());
    assert_eq!(v.sync_now().unwrap().applied_records, 1);
}
#[test]
fn incremental_sync_rejects_bad_record_but_applies_later_conflict_and_valid_ops() {
    let (f, v) = Fixture::configured();
    assert_eq!(v.sync_now().unwrap(), SyncResult::default());
    f.append(vec![file(1, 0, "photo.jpg", f.info(b"one", None))]);
    assert!(v.wait_for_changes(0).unwrap());
    assert_eq!(
        v.sync_now().unwrap(),
        SyncResult {
            head_seq: 1,
            applied_records: 1,
            rejected_records: 0,
            changed: true
        }
    );
    assert!(!v.wait_for_changes(0).unwrap());
    let bad = f.append(vec![dir(2, 0, "must not apply")]);
    let mut payload = f
        .remote
        .read_log(1, 1, 10000)
        .unwrap()
        .entries
        .remove(0)
        .payload;
    *payload.last_mut().unwrap() ^= 1;
    f.remote.store_log_payload_unchecked(bad, payload).unwrap();
    f.append_from_peer(vec![
        dir(3, 0, "bad/name"),
        file(1, 0, "photo.jpg", f.info(b"two", None)),
        dir(4, 0, "ok"),
    ]);
    assert_eq!(
        v.sync_now().unwrap(),
        SyncResult {
            head_seq: 3,
            applied_records: 1,
            rejected_records: 1,
            changed: true
        }
    );
    assert_eq!(v.get_node(text(2)), Err(SsyncError::NotFound));
    assert_eq!(v.get_node(text(3)), Err(SsyncError::NotFound));
    assert_eq!(v.child_count(ROOT_ID.into()).unwrap(), 3);
    let copy = hex::encode(fmt::index::conflict_id(&id(1), 1));
    assert_eq!(
        v.get_node(copy.clone()).unwrap().name,
        "photo (conflict 1).jpg"
    );
    assert_eq!(v.read_file(copy, 0, 99).unwrap(), b"one");
    assert_eq!(v.read_file(text(1), 0, 99).unwrap(), b"two");
    assert_eq!(
        v.sync_now().unwrap(),
        SyncResult {
            head_seq: 3,
            ..Default::default()
        }
    );
}
#[test]
fn page_and_cursor_roll_back_together_on_late_statement_failure() {
    let (f, v) = Fixture::configured();
    f.append(vec![dir(1, 0, "first")]);
    f.append(vec![dir(2, 0, "fail")]);
    f.db().execute_batch("CREATE TRIGGER abort_second BEFORE INSERT ON nodes WHEN new.name='fail' BEGIN SELECT RAISE(ABORT,'injected write failure'); END;").unwrap();
    assert!(matches!(v.sync_now(), Err(SsyncError::Io(_))));
    assert_eq!(v.child_count(ROOT_ID.into()).unwrap(), 0);
    let session = v.export_session_key().unwrap();
    drop(v);
    let db = f.db();
    for q in [
        "SELECT cursor FROM config",
        "SELECT count(*) FROM seen",
        "SELECT count(*) FROM counters",
    ] {
        assert_eq!(db.query_row(q, [], |r| r.get::<_, u64>(0)).unwrap(), 0);
    }
    db.execute_batch("DROP TRIGGER abort_second;").unwrap();
    drop(db);
    let v = f.open();
    v.unlock_with_session_key(session).unwrap();
    assert_eq!(v.sync_now().unwrap().applied_records, 2);
    assert_eq!(v.child_count(ROOT_ID.into()).unwrap(), 2);
}
#[test]
fn completed_page_survives_failure_fetching_next_page() {
    let (f, v) = Fixture::configured();
    for n in 1..=4097 {
        f.append(vec![dir(n, 0, "same")]);
    }
    f.remote
        .fail_after(2, 1, RemoteError::Network("offline".into())); // header, first page, failure
    assert!(matches!(v.sync_now(), Err(SsyncError::Network(_))));
    assert_eq!(v.child_count(ROOT_ID.into()).unwrap(), 4096);
    assert_eq!(v.get_node(text(4096)).unwrap().display_name, "same (4096)");
    assert_eq!(
        v.sync_now().unwrap(),
        SyncResult {
            head_seq: 4097,
            applied_records: 4097,
            rejected_records: 0,
            changed: true
        }
    );
}
#[test]
fn browsing_media_sorts_collisions_paging_and_visibility() {
    let (f, v) = Fixture::configured();
    let mut first = file(3, 2, "image.jpg", f.info(b"aa", Some(JPEG)));
    edit(&mut first).mtime_ms = 2;
    edit(&mut first).file.as_mut().unwrap().media = Some(fmt::record::Media {
        mime: "image/jpeg".into(),
        width: 25,
        height: 40,
        duration_ms: u64::MAX,
        taken_at_ms: 42,
    });
    let mut second = file(4, 2, "image.jpg", f.info(b"b", None));
    edit(&mut second).mtime_ms = 7;
    f.append(vec![
        dir(1, 0, "photos"),
        dir(2, 1, "holiday"),
        second,
        first,
        dir(5, 2, "z"),
        file(6, 2, "a", f.info(b"", None)),
    ]);
    v.sync_now().unwrap();
    let n = v.get_node(text(3)).unwrap();
    assert_eq!(
        (
            n.kind,
            n.width,
            n.height,
            n.size,
            n.duration_ms,
            n.taken_at_ms,
            n.mtime_ms,
            n.local,
            n.pin,
            n.has_thumb
        ),
        (
            NodeKind::File,
            25,
            40,
            2,
            u64::MAX,
            42,
            2,
            LocalState::None,
            PinState::None,
            true
        )
    );
    assert_eq!(n.mime, "image/jpeg");
    assert_eq!(n.display_name, "image.jpg");
    assert_eq!(v.get_node(text(4)).unwrap().display_name, "image.jpg (2)");
    assert_eq!(v.get_node(text(6)).unwrap().local, LocalState::Full);
    for (key, desc, expected) in [
        (SortKey::Name, false, [5, 6, 3, 4]),
        (SortKey::Name, true, [5, 3, 4, 6]),
        (SortKey::Size, true, [5, 3, 4, 6]),
        (SortKey::TakenAt, true, [5, 3, 6, 4]),
        (SortKey::Mtime, true, [5, 4, 3, 6]),
    ] {
        let page = |offset, limit| {
            v.list_children(text(2), key, desc, offset, limit)
                .unwrap()
                .into_iter()
                .map(|n| n.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(page(0, 99), expected.map(text));
        assert_eq!(page(1, 2), [text(expected[1]), text(expected[2])]);
        assert!(page(5, 2).is_empty());
    }
    assert_eq!(
        v.ancestors(text(3))
            .unwrap()
            .iter()
            .map(|n| n.name.as_str())
            .collect::<Vec<_>>(),
        ["photos", "holiday"]
    );
    assert!(v.ancestors(text(1)).unwrap().is_empty());
    assert_eq!(
        v.folder_stats(text(1)).unwrap(),
        FolderStats {
            file_count: 3,
            dir_count: 2,
            total_bytes: 3,
            local_bytes: 0
        }
    );
    f.append(vec![Op::remove(id(3), 1)]);
    v.sync_now().unwrap();
    assert_eq!(v.get_node(text(4)).unwrap().display_name, "image.jpg");
    f.append(vec![Op::remove(id(1), 1)]);
    v.sync_now().unwrap();
    assert!(
        v.list_children(ROOT_ID.into(), SortKey::Name, false, 0, 100)
            .unwrap()
            .is_empty()
    );
    assert_eq!(v.get_node(text(4)), Err(SsyncError::NotFound));
    assert_eq!(v.folder_stats(text(2)), Err(SsyncError::NotFound));
    assert!(v.search("jpg".into(), 0, 99).unwrap().is_empty());
    f.append(vec![dir(1, 0, "restored")]);
    v.sync_now().unwrap();
    assert_eq!(v.child_count(text(2)).unwrap(), 3);
    assert!(matches!(
        v.child_count(text(4)),
        Err(SsyncError::InvalidArgument(_))
    ));
    assert!(matches!(
        v.get_node("A".repeat(32)),
        Err(SsyncError::InvalidArgument(_))
    ));
}
#[test]
fn exact_display_lookup_and_keysets_match_offset_views() {
    let (f, v) = Fixture::configured();
    f.append(vec![
        dir(1, 0, "a"),
        dir(2, 0, "a"),
        dir(3, 0, "a (2)"),
        dir(4, 0, "hidden"),
        file(5, 0, "a", f.info(b"", None)),
        dir(6, 4, "a"),
    ]);
    f.append(vec![Op::remove(id(4), 1)]);
    v.sync_now().unwrap();
    let mut collisions = v
        .lookup_children(ROOT_ID, "a (2)")
        .unwrap()
        .into_iter()
        .map(|n| n.id)
        .collect::<Vec<_>>();
    collisions.sort();
    assert_eq!(collisions, [text(2), text(3)]);
    assert_eq!(v.lookup_children(ROOT_ID, "a (3)").unwrap()[0].id, text(5));
    assert!(v.lookup_children(ROOT_ID, "hidden").unwrap().is_empty());
    assert_eq!(v.lookup_children(&text(4), "a"), Err(SsyncError::NotFound));
    let mut cursor = None;
    let mut listed = vec![];
    loop {
        let page = v.children_after(ROOT_ID, cursor, 1).unwrap();
        listed.extend(page.nodes);
        cursor = page.next;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(
        listed,
        v.list_children(ROOT_ID.into(), SortKey::Name, false, 0, 10)
            .unwrap()
    );
    for query in ["a", "", "(2)"] {
        let mut cursor = None;
        let mut hits = vec![];
        loop {
            let page = v.search_after(query, cursor, 1).unwrap();
            hits.extend(page.nodes);
            cursor = page.next;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(hits, v.search(query.into(), 0, 10).unwrap());
    }
}

#[test]
fn search_is_literal_folded_nfc_all_terms_names_only() {
    let (f, v) = Fixture::configured();
    f.append(vec![
        dir(1, 0, "ไทย Straße Café"),
        file(2, 1, "Café_ไทย% \"yes\"", f.info(b"secret needle", None)),
        dir(3, 0, "needle folder"),
    ]);
    v.sync_now().unwrap();
    let find = |query: &str| {
        v.search(query.into(), 0, 30)
            .unwrap()
            .into_iter()
            .map(|n| n.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(find("STRASSE\tไท"), [text(1)]);
    assert_eq!(find("ย% CaFe\u{301}"), [text(2)]);
    assert_eq!(find("\"yes\""), [text(2)]);
    assert_eq!(find("needle"), [text(3)]);
    assert!(find("secret").is_empty());
    assert!(find("folder café").is_empty());
    assert_eq!(find("ไทย"), [text(1), text(2)]);
    assert_eq!(v.search("ไทย".into(), 1, 1).unwrap()[0].id, text(2));
    assert_eq!(find("_"), [text(2)]);
    assert_eq!(find("%"), [text(2)]);
    assert!(find("café\0").is_empty());
    f.append(vec![dir(1, 0, "new")]);
    v.sync_now().unwrap();
    assert_eq!(find("ไทย"), [text(2)]);
}
#[test]
fn long_poll_does_not_hold_index_mutex_or_start_a_background_worker() {
    let (f, v) = Fixture::configured();
    let v = Arc::new(v);
    let reader = Arc::clone(&v);
    let t = thread::spawn(move || reader.wait_for_changes(5));
    let until = Instant::now() + Duration::from_secs(4);
    while f.remote.call_count(CallKind::WaitLog) == 0 {
        assert!(Instant::now() < until);
        thread::yield_now();
    }
    assert_eq!(v.child_count(ROOT_ID.into()).unwrap(), 0);
    f.append(vec![dir(1, 0, "later")]);
    assert!(t.join().unwrap().unwrap());
    assert_eq!(v.child_count(ROOT_ID.into()).unwrap(), 0);
    v.sync_now().unwrap();
    assert_eq!(v.child_count(ROOT_ID.into()).unwrap(), 1);
}
#[test]
fn cached_file_keys_and_master_are_not_plain_in_sqlite_or_wal() {
    let (f, v) = Fixture::configured();
    let info = f.info(b"photo", None);
    let key = info.file_key.clone();
    f.append(vec![file(1, 0, "photo", info)]);
    v.sync_now().unwrap();
    v.read_file(text(1), 0, 5).unwrap();
    // While open the WAL holds the recent pages; closing checkpoints them into store.db.
    let check = |name: &str| {
        let bytes = fs::read(f.tmp.path().join("data").join(name)).unwrap();
        let local = SECRETS.1.local_key();
        assert!(
            !bytes
                .windows(32)
                .any(|w| w == key || w == SECRETS.1.as_bytes() || w == local.as_bytes())
        );
    };
    check("store.db-wal");
    v.lock().unwrap();
    check("store.db");
}
