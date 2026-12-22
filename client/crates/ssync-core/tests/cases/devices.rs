use super::*;
use ssync_testserver::TestServer;

#[test]
fn device_pairing_lifecycle_and_quota_over_http() {
    let server = TestServer::with_store(TOKEN, MemoryRemote::new()).unwrap();
    server
        .store()
        .create_vault(&SECRETS.0.to_json().unwrap())
        .unwrap();

    let tmp_a = tempfile::tempdir().unwrap();
    let va = Vault::open(
        tmp_a.path().join("data").to_str().unwrap().into(),
        tmp_a.path().join("cache").to_str().unwrap().into(),
    )
    .unwrap();
    va.configure(
        server.url().into(),
        TOKEN.into(),
        "device-a".into(),
    )
    .unwrap();
    va.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();

    // Device A shows a QR pairing; the URI carries server URL and code.
    let qr = va
        .create_device_pairing(None, "rw".to_string(), 300)
        .unwrap();
    assert!(qr.uri.starts_with("ssync://pair?"));
    assert!(qr.svg.contains("<svg"));
    assert_eq!(qr.role, "rw");

    // Device B claims the pairing over unauthenticated HTTP and joins.
    let tmp_b = tempfile::tempdir().unwrap();
    let vb = Vault::open(
        tmp_b.path().join("data").to_str().unwrap().into(),
        tmp_b.path().join("cache").to_str().unwrap().into(),
    )
    .unwrap();
    let claimed = vb
        .claim_device_pairing(qr.uri.clone(), "device-b".to_string())
        .unwrap();
    assert_eq!(claimed.device_name, "device-b");
    assert_eq!(claimed.role, "rw");
    assert_eq!(claimed.server_url, format!("{}/v1", server.url()));
    vb.configure(claimed.server_url.clone(), claimed.token.clone(), "device-b".to_string())
        .unwrap();
    vb.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    vb.sync_now().unwrap();

    // Both sides see the registry; only the bearer of the device token is current.
    let from_a = va.list_devices().unwrap();
    assert_eq!(from_a.len(), 1);
    assert_eq!(from_a[0].device_id, claimed.device_id);
    assert_eq!(from_a[0].name, "device-b");
    assert!(!from_a[0].is_current);
    assert!(from_a[0].revocable);
    assert!(from_a[0].last_sync_at_ms.is_some());
    let from_b = vb.list_devices().unwrap();
    assert!(from_b[0].is_current);
    assert!(!from_b[0].revocable);

    // Quota telemetry reaches ServerInfo.
    server.set_quota(Some((1000, 400)));
    let info = va
        .probe_server(server.url().into(), TOKEN.into())
        .unwrap();
    assert_eq!(info.quota_bytes, Some(1000));
    assert_eq!(info.used_bytes, Some(400));

    // Revoking B invalidates its per-device token immediately.
    va.revoke_device(claimed.device_id.clone()).unwrap();
    assert!(vb.sync_now().is_err());
    assert!(va.list_devices().unwrap().is_empty());
}
