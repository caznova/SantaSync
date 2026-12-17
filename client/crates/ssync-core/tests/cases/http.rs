use super::*;
use axum::{body::Body, response::Response};
use ssync_core::{SsyncError, SyncResult, VaultState};
use ssync_testserver::{TEST_TOKEN, TestServer};

#[test]
fn head_regression_keeps_page_and_reports_its_changes_after_reopen() {
    let f = Fixture::new();
    let peer = std::sync::Arc::new(TestServer::with_store(TEST_TOKEN, f.remote.clone()).unwrap());
    f.append(vec![dir(1, 0, "one")]);
    f.append(vec![]);
    let entries = f.remote.read_log(0, 256, 32 << 20).unwrap().entries;
    let mut bytes = Vec::new();
    for mut entry in entries {
        if entry.seq == 2 {
            entry.payload[0] ^= 1;
        }
        bytes.extend_from_slice(&entry.seq.to_be_bytes());
        bytes.extend_from_slice(&(entry.payload.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&entry.record_id);
        bytes.extend_from_slice(&entry.payload);
    }
    let gate = tap::Gate::default();
    let v = f.open_remote(gate.remote(ssync_net::HttpRemote::new(peer.url(), TEST_TOKEN).unwrap()));
    v.configure(peer.url().into(), TEST_TOKEN.into(), "d".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    let events = gate.arm(&[ssync_net::CallKind::GetVault]);
    std::thread::scope(|s| {
        let task = s.spawn(|| v.sync_now());
        let go = events.recv().unwrap().1;
        peer.reply_once_log(
            Response::builder()
                .header("content-type", "application/vnd.ssync.log-frames")
                .header("x-ssync-head-seq", "3")
                .body(Body::from(bytes))
                .unwrap(),
        );
        go.send(()).unwrap();
        assert!(matches!(task.join().unwrap(), Err(SsyncError::Protocol(_))));
    });
    assert_eq!(v.get_node(text(1)).unwrap().name, "one");
    let key = v.export_session_key().unwrap();
    drop(v);
    let v = f.open();
    v.unlock_with_session_key(key).unwrap();
    let result = v.sync_now().unwrap();
    assert_eq!(
        (
            result.head_seq,
            result.applied_records,
            result.rejected_records,
            result.changed
        ),
        (2, 1, 1, true)
    );
    assert_eq!(
        v.sync_now().unwrap(),
        SyncResult {
            head_seq: 2,
            ..Default::default()
        }
    );
}

#[test]
fn http_vault_rejects_replay_without_reserving_ids_from_unauthenticated_frames() {
    let f = Fixture::new();
    let server = TestServer::with_store(TEST_TOKEN, f.remote.clone()).unwrap();
    let open = || {
        Vault::open(
            f.tmp.path().join("http-data").to_str().unwrap().into(),
            f.tmp.path().join("http-cache").to_str().unwrap().into(),
        )
        .unwrap()
    };
    let v = open();
    assert_eq!(
        v.probe_server(server.url().into(), "w".repeat(32)),
        Err(SsyncError::Unauthorized)
    );
    assert_eq!(
        v.probe_server(server.url().into(), TEST_TOKEN.into())
            .unwrap()
            .protocol,
        1
    );
    v.configure(server.url().into(), TEST_TOKEN.into(), "phone".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    f.append(vec![file(1, 0, "authentic", f.info(b"photo bytes", None))]);
    let entry = f.remote.read_log(0, 1, 100000).unwrap().entries.remove(0);
    let mut bytes = Vec::new();
    for seq in 1u64..=3 {
        let mut payload = entry.payload.clone();
        if seq == 1 {
            *payload.last_mut().unwrap() ^= 1;
        }
        bytes.extend_from_slice(&seq.to_be_bytes());
        bytes.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&entry.record_id);
        bytes.extend_from_slice(&payload);
    }
    // Sync now GETs the header first. Install the malicious log reply only after
    // that real HTTP GET has returned, so the frame test still exercises read_log.
    drop(v);
    let peer = std::sync::Arc::new(server);
    let response = std::sync::Mutex::new(Some(
        Response::builder()
            .header("content-type", "application/vnd.ssync.log-frames")
            .header("x-ssync-head-seq", "3")
            .body(Body::from(bytes))
            .unwrap(),
    ));
    let server = peer.clone();
    let remote = tap::Tap::new(
        ssync_net::HttpRemote::new(peer.url(), TEST_TOKEN).unwrap(),
        move |kind| {
            // Install the malicious log reply once the header GET returned;
            // it serves the first log-page read, skipping the capability probe.
            if kind == ssync_net::CallKind::GetVault
                && let Some(reply) = response.lock().unwrap().take()
            {
                server.reply_once_log(reply);
            }
        },
    );
    let v = Vault::open_with_remote(
        f.tmp.path().join("http-data").to_str().unwrap().into(),
        f.tmp.path().join("http-cache").to_str().unwrap().into(),
        Box::new(remote),
    )
    .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    assert_eq!(
        v.sync_now().unwrap(),
        SyncResult {
            head_seq: 3,
            applied_records: 1,
            rejected_records: 2,
            changed: true
        }
    );
    assert_eq!(v.read_file(text(1), 0, 100).unwrap(), b"photo bytes");
    let db = keyed(&f.tmp.path().join("http-data/store.db"), &SECRETS.1);
    assert_eq!(
        db.query_row("SELECT created FROM nodes", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        2
    );
    let key = v.export_session_key().unwrap();
    drop(v);
    drop(peer);
    // Real constructor and real configured URL, but no listener remains.
    let v = open();
    assert_eq!(v.state(), VaultState::Locked);
    v.unlock_with_session_key(key).unwrap();
    assert_eq!(v.read_file(text(1), 0, 100).unwrap(), b"photo bytes");
}
