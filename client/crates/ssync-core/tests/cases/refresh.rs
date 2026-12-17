use super::*;
use serde_json::{Value, json};
use ssync_core::{SsyncError, VaultState};
use ssync_net::{CallKind, RemoteError};
use std::fs;

fn replace(f: &Fixture, bytes: &[u8]) {
    let tag = f.remote.get_vault().unwrap().unwrap().etag;
    f.remote.replace_vault(bytes, &tag).unwrap();
}
fn swap_recovery_wrap() -> Vec<u8> {
    let mut h: Value = serde_json::from_slice(&SECRETS.0.to_json().unwrap()).unwrap();
    let other = VaultHeader::create("other").unwrap().0;
    let other: Value = serde_json::from_slice(&other.to_json().unwrap()).unwrap();
    h["wrap_recovery"] = other["wrap_recovery"].clone();
    serde_json::to_vec(&h).unwrap()
}
#[test]
fn password_change_arrives_on_sync_and_preserves_both_other_unlocks() {
    let (f, v) = Fixture::configured();
    let key = v.export_session_key().unwrap();
    let next = SECRETS
        .0
        .change_password("pass phrase", "new password")
        .unwrap()
        .to_json()
        .unwrap();
    replace(&f, &next);
    v.lock().unwrap();
    v.unlock_with_password("pass phrase".into()).unwrap();
    v.sync_now().unwrap();
    assert_eq!(fs::read(f.tmp.path().join("data/header")).unwrap(), next);
    v.lock().unwrap();
    assert_eq!(
        v.unlock_with_password("pass phrase".into()),
        Err(SsyncError::WrongPassword)
    );
    v.unlock_with_password("new password".into()).unwrap();
    v.lock().unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    v.lock().unwrap();
    v.unlock_with_session_key(key).unwrap();
}
#[test]
fn header_persistence_and_refresh_comparison_use_canonical_form() {
    let f = Fixture::new();
    let v = f.open();
    let path = f.tmp.path().join("data/header");
    let configure = || {
        v.configure(URL.into(), TOKEN.into(), "phone".into())
            .unwrap()
    };
    let with_space = |bytes: &[u8]| [b"\n   ", bytes, b"\t"].concat();
    let first = SECRETS.0.to_json().unwrap();
    replace(&f, &with_space(&first));
    configure();
    v.unlock_with_password("pass phrase".into()).unwrap();
    assert_eq!(fs::read(&path).unwrap(), first);
    // The same values with another wire representation aren't a header replacement.
    // A hard link keeps identity observable without timestamp-resolution assumptions.
    let link = f.tmp.path().join("linked-header");
    fs::hard_link(&path, &link).unwrap();
    replace(&f, &[first.as_slice(), b"  "].concat());
    v.sync_now().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            path.metadata().unwrap().ino(),
            link.metadata().unwrap().ino()
        );
    }
    for via_configure in [true, false] {
        let next = SECRETS
            .0
            .reset_password(&SECRETS.2, "new")
            .unwrap()
            .to_json()
            .unwrap();
        replace(&f, &with_space(&next));
        if via_configure {
            configure();
        } else {
            v.sync_now().unwrap();
        }
        assert_eq!(fs::read(&path).unwrap(), next);
    }
}

#[test]
fn configured_vault_accepts_verified_replacement_without_a_log_pull() {
    let (f, v) = Fixture::configured();
    let next = SECRETS
        .0
        .reset_password(&SECRETS.2, "changed")
        .unwrap()
        .to_json()
        .unwrap();
    replace(&f, &next);
    v.configure("new endpoint".into(), TOKEN.into(), "renamed".into())
        .unwrap();
    assert_eq!(f.remote.call_count(CallKind::ReadLog), 0);
    assert_eq!(fs::read(f.tmp.path().join("data/header")).unwrap(), next);
    v.lock().unwrap();
    assert_eq!(
        v.unlock_with_password("pass phrase".into()),
        Err(SsyncError::WrongPassword)
    );
    v.unlock_with_password("changed".into()).unwrap();
}

#[test]
fn invalid_remote_headers_change_neither_header_nor_log_nor_settings() {
    let (f, v) = Fixture::configured();
    let original = fs::read(f.tmp.path().join("data/header")).unwrap();
    f.append(vec![dir(1, 0, "not yet applied")]);
    let foreign = VaultHeader::create("foreign").unwrap().0.to_json().unwrap();
    for bytes in [
        Some(foreign),
        Some(swap_recovery_wrap()),
        Some(b"not json".to_vec()),
        None,
    ] {
        if let Some(bytes) = &bytes {
            replace(&f, bytes);
        }
        for configure in [false, true] {
            if bytes.is_none() {
                f.remote.fail_after(0, 1, RemoteError::NotFound);
            }
            let reads = f.remote.call_count(CallKind::ReadLog);
            let result = if configure {
                v.configure("different".into(), "other".into(), "changed".into())
            } else {
                v.sync_now().map(drop)
            };
            if bytes.is_none() {
                assert_eq!(result, Err(SsyncError::NotFound));
            } else {
                assert!(matches!(result, Err(SsyncError::Corrupt(_))), "{result:?}");
            }
            assert_eq!(f.remote.call_count(CallKind::ReadLog), reads);
            assert_eq!(
                fs::read(f.tmp.path().join("data/header")).unwrap(),
                original
            );
            assert_eq!(v.child_count(ROOT_ID.into()).unwrap(), 0);
            assert_eq!(
                f.db()
                    .query_row("SELECT url FROM config", [], |r| r.get::<_, String>(0))
                    .unwrap(),
                URL
            );
            v.lock().unwrap();
            v.unlock_with_password("pass phrase".into()).unwrap();
        }
    }
}
#[test]
fn competing_syncs_do_not_apply_the_same_page_twice() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = f.open_remote(gate.remote(f.remote.clone()));
    v.configure(URL.into(), TOKEN.into(), "b".into()).unwrap();
    v.unlock_with_password("pass phrase".into()).unwrap();
    f.append(vec![dir(1, 0, "once")]);
    let rx = gate.arm(&[CallKind::ReadLog]);
    std::thread::scope(|s| {
        let a = s.spawn(|| v.sync_now());
        let b = s.spawn(|| v.sync_now());
        let go1 = rx.recv().unwrap().1;
        let go2 = rx.recv().unwrap().1;
        gate.disarm();
        go1.send(()).unwrap();
        go2.send(()).unwrap();
        let (a, b) = (a.join().unwrap(), b.join().unwrap());
        let winner = match (a, b) {
            (Ok(r), Err(SsyncError::Cancelled)) | (Err(SsyncError::Cancelled), Ok(r)) => r,
            pair => panic!("expected one overtaken sync: {pair:?}"),
        };
        assert_eq!(
            (
                winner.head_seq,
                winner.applied_records,
                winner.rejected_records
            ),
            (1, 1, 0)
        );
        let retry = v.sync_now().unwrap();
        assert_eq!(
            (
                retry.head_seq,
                retry.applied_records,
                retry.rejected_records
            ),
            (1, 0, 0)
        );
    });
    assert_eq!(v.child_count(ROOT_ID.into()).unwrap(), 1);
}

#[test]
fn reconfigure_header_write_failure_preserves_old_settings() {
    use ssync_testserver::{TEST_TOKEN, TestServer};
    let a = Fixture::new();
    let b = Fixture::new();
    a.append(vec![dir(1, 0, "from A")]);
    b.append(vec![dir(2, 0, "from B")]);
    replace(
        &b,
        &SECRETS
            .0
            .reset_password(&SECRETS.2, "other wrap")
            .unwrap()
            .to_json()
            .unwrap(),
    );
    let sa = TestServer::with_store(TEST_TOKEN, a.remote.clone()).unwrap();
    let sb = TestServer::with_store(TOKEN, b.remote.clone()).unwrap();
    let open = || {
        Vault::open(
            a.tmp.path().join("data").display().to_string(),
            a.tmp.path().join("cache").display().to_string(),
        )
        .unwrap()
    };
    let v = open();
    v.configure(sa.url().into(), TEST_TOKEN.into(), "A".into())
        .unwrap();
    v.unlock_with_password("pass phrase".into()).unwrap();
    let path = a.tmp.path().join("data/header");
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap(); // the atomic header publication will fail
    assert!(matches!(
        v.configure(sb.url().into(), TOKEN.into(), "B".into()),
        Err(SsyncError::Io(_))
    ));
    fs::remove_dir(&path).unwrap();
    fs::write(&path, SECRETS.0.to_json().unwrap()).unwrap();
    v.sync_now().unwrap();
    assert_eq!(v.get_node(text(1)).unwrap().name, "from A");
    drop(v);
    let (url, token, device): (String, String, String) = a
        .db()
        .query_row("SELECT url,token,device FROM config", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    assert_eq!(
        (url, token.as_str(), device.as_str()),
        (format!("{}/v1", sa.url()), TEST_TOKEN, "A")
    );
    a.append(vec![dir(3, 0, "again A")]);
    let v = open();
    v.unlock_with_password("pass phrase".into()).unwrap();
    assert_eq!(v.sync_now().unwrap().applied_records, 1);
    assert_eq!(v.get_node(text(3)).unwrap().name, "again A");
}

#[test]
fn oversized_local_header_is_corrupt_on_open_and_on_unlock() {
    let (f, v) = Fixture::configured();
    v.lock().unwrap();
    fs::write(f.tmp.path().join("data/header"), vec![b' '; 4097]).unwrap();
    assert!(matches!(
        v.unlock_with_password("pass phrase".into()),
        Err(SsyncError::Corrupt(_))
    ));
    drop(v);
    assert!(matches!(
        Vault::open(
            f.tmp.path().join("data").display().to_string(),
            f.tmp.path().join("cache").display().to_string()
        ),
        Err(SsyncError::Corrupt(_))
    ));
}

#[test]
fn altered_local_header_is_not_a_wrong_password() {
    let (f, v) = Fixture::configured();
    v.lock().unwrap();
    let path = f.tmp.path().join("data/header");
    let mut h: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    h["check"] = json!("00".repeat(32));
    fs::write(path, serde_json::to_vec(&h).unwrap()).unwrap();
    assert_eq!(
        v.unlock_with_password("wrong".into()),
        Err(SsyncError::WrongPassword)
    );
    assert!(matches!(
        v.unlock_with_password("pass phrase".into()),
        Err(SsyncError::Corrupt(_))
    ));
    assert_eq!(v.state(), VaultState::Locked);
}
