//! `--ops-stats`: additive `ops` snapshot on authenticated GET /v1/stats and
//! the static `live` field on GET /v1/health. Legacy bodies stay exact; the
//! `[disk]` watermark config is validated at startup.
use super::*;

const RO: &str = "RO-in-process-stats-bearer-0123456789_abcdefghij";
const LEGACY_KEYS: [&str; 10] = [
    "protocol_revision",
    "capabilities",
    "protocol",
    "server_version",
    "vault_initialized",
    "blob_count",
    "blob_bytes",
    "log_head",
    "log_bytes",
    "waiting_polls",
];
const OPS_KEYS: [&str; 11] = [
    "schema",
    "active_uploads",
    "upload_limit",
    "rate_rejections_total",
    "upload_rejections_total",
    "audit_dropped_total",
    "disk_state",
    "disk_available_bytes",
    "disk_warning_bytes",
    "disk_sample_age_s",
    "scrub_enabled",
];

fn keys(v: &Value) -> Vec<&str> {
    v.as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>()
}

// serde_json sorts object keys; compare as sets.
fn sorted(mut v: Vec<&str>) -> Vec<&str> {
    v.sort_unstable();
    v
}

async fn cache_control(s: &Running, route: &str, bearer: Option<&str>) -> Option<String> {
    let mut req = s.client.get(format!("http://{}/v1/{route}", s.addr));
    if let Some(b) = bearer {
        req = req.bearer_auth(b);
    }
    timeout(DEADLINE, req.send())
        .await
        .unwrap()
        .unwrap()
        .headers()
        .get("cache-control")
        .map(|v| v.to_str().unwrap().to_owned())
}

fn ops_stats_only() -> ssync_server::OpsConfig {
    ssync_server::OpsConfig {
        ops_stats: true,
        ..Default::default()
    }
}

#[tokio::test]
async fn legacy_stats_and_health_bodies_are_exact() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(&dir.path().join("data")).await;
    let stats = json_ok(s.get("stats"), 200).await;
    assert_eq!(sorted(keys(&stats)), sorted(LEGACY_KEYS.to_vec()));
    assert_eq!(stats["protocol"], 1);
    assert!(stats["vault_initialized"].is_boolean()); // false on a fresh vault
    assert_eq!(stats["blob_count"], 0);
    assert!(stats["log_bytes"].is_u64());
    let health = json_ok(s.client.get(format!("http://{}/v1/health", s.addr)), 200).await;
    assert_eq!(
        health,
        json!({"status":"ok","protocol":1,"protocol_revision":3,"capabilities":["batch_blobs","fetch_batch","blob_16m_framed","packfile","h2"]})
    );
    // No cache headers in legacy mode.
    assert_eq!(cache_control(&s, "stats", Some(TOKEN)).await, None);
    assert_eq!(cache_control(&s, "health", None).await, None);
    s.stop().await;
}

#[tokio::test]
async fn ops_stats_extends_stats_and_health_additively() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start_ops(
        &dir.path().join("data"),
        Tokens::new([TOKEN]).unwrap().into(),
        ops_stats_only(),
    )
    .await;
    let stats = json_ok(s.get("stats"), 200).await;
    // All legacy fields survive with the same meaning; exactly one `ops`
    // object is appended at the top level.
    let mut expected = LEGACY_KEYS.to_vec();
    expected.push("ops");
    assert_eq!(sorted(keys(&stats)), sorted(expected));
    assert_eq!(sorted(keys(&stats["ops"])), sorted(OPS_KEYS.to_vec()));
    let ops = &stats["ops"];
    assert_eq!(ops["schema"], 1);
    assert_eq!(ops["active_uploads"], 0);
    assert_eq!(ops["upload_limit"], Value::Null); // limits off
    assert_eq!(ops["rate_rejections_total"], 0);
    assert_eq!(ops["upload_rejections_total"], 0);
    assert_eq!(ops["audit_dropped_total"], 0);
    assert_eq!(ops["disk_warning_bytes"], 1_073_741_824); // default threshold
    assert!(matches!(
        ops["disk_state"].as_str().unwrap(),
        "ok" | "low" | "unknown"
    ));
    if ops["disk_state"] == "ok" {
        assert!(ops["disk_available_bytes"].as_u64().unwrap() > 0);
        assert!(ops["disk_sample_age_s"].as_u64().unwrap() < 90);
    }
    assert_eq!(ops["scrub_enabled"], false);
    // Health gains the static live flag.
    let health = json_ok(s.client.get(format!("http://{}/v1/health", s.addr)), 200).await;
    assert_eq!(
        health,
        json!({"status":"ok","protocol":1,"live":true,"protocol_revision":3,"capabilities":["batch_blobs","fetch_batch","blob_16m_framed","packfile","h2"]})
    );
    // Both are marked no-store in opt-in mode.
    assert_eq!(
        cache_control(&s, "stats", Some(TOKEN)).await.as_deref(),
        Some("no-store")
    );
    assert_eq!(
        cache_control(&s, "health", None).await.as_deref(),
        Some("no-store")
    );
    s.stop().await;
}

#[tokio::test]
async fn ops_stats_keeps_read_only_access_and_status() {
    let dir = tempfile::tempdir().unwrap();
    let root: &'static tempfile::TempDir = Box::leak(Box::new(tempfile::tempdir().unwrap()));
    let named = root.path().join("named-tokens");
    std::fs::write(
        &named,
        format!("ssync-named-tokens 1\nrevision 1\nreader ro {RO}\n"),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&named, std::fs::Permissions::from_mode(0o600)).unwrap();
    let s = Running::start_ops(
        &dir.path().join("data"),
        ssync_server::Policy::Named(ssync_server::NamedPolicy::load(named).unwrap()),
        ops_stats_only(),
    )
    .await;
    // A read-only credential gets the same 200 and the same ops object.
    let stats = json_ok(
        s.client
            .get(format!("http://{}/v1/stats", s.addr))
            .bearer_auth(RO),
        200,
    )
    .await;
    assert_eq!(stats["ops"]["schema"], 1);
    // Health stays unauthenticated and static.
    let health = json_ok(s.client.get(format!("http://{}/v1/health", s.addr)), 200).await;
    assert_eq!(health["live"], true);
    s.stop().await;
}

#[tokio::test]
async fn ops_stats_reports_limits_when_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_dir = tempfile::tempdir().unwrap();
    let cfg = cfg_dir.path().join("ops.conf");
    std::fs::write(
        &cfg,
        "[limits]\nrequests_per_second = 20\nrequest_burst = 40\nglobal_requests_per_second = 200\nglobal_request_burst = 400\nauth_denials_per_second = 10\nauth_denial_burst = 20\nuploads_per_credential = 2\nuploads_global = 8\n[disk]\ndisk_warning_bytes = 0\n",
    )
    .unwrap();
    let s = Running::start_ops(
        &dir.path().join("data"),
        Tokens::new([TOKEN]).unwrap().into(),
        ssync_server::OpsConfig {
            ops_stats: true,
            enable_limits: true,
            ops_config_file: Some(cfg),
            ..Default::default()
        },
    )
    .await;
    let stats = json_ok(s.get("stats"), 200).await;
    assert_eq!(stats["ops"]["upload_limit"], 8);
    // A zero threshold reports the disabled state, not ok.
    assert_eq!(stats["ops"]["disk_state"], "disabled");
    assert_eq!(stats["ops"]["disk_available_bytes"], Value::Null);
    assert_eq!(stats["ops"]["disk_warning_bytes"], 0);
    s.stop().await;
}

#[tokio::test]
async fn disk_config_errors_fail_startup() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_dir = tempfile::tempdir().unwrap();
    for (name, body, expected) in [
        (
            "below-floor",
            "[disk]\ndisk_warning_bytes = 1\n",
            "hard floor",
        ),
        (
            "at-floor",
            &format!("[disk]\ndisk_warning_bytes = {}\n", 268_435_456),
            "hard floor",
        ),
        ("unknown-key", "[disk]\nwarning_bytes = 5\n", "unknown key"),
        (
            "non-integral",
            "[disk]\ndisk_warning_bytes = 1.5\n",
            "non-negative integer",
        ),
        (
            "duplicate",
            "[disk]\ndisk_warning_bytes = 0\ndisk_warning_bytes = 0\n",
            "duplicate key",
        ),
        (
            "duplicate-section",
            "[disk]\ndisk_warning_bytes = 0\n[disk]\n",
            "duplicate [disk] section",
        ),
    ] {
        let data = dir.path().join(name);
        let cfg = cfg_dir.path().join(name);
        std::fs::write(&cfg, body).unwrap();
        let result = ssync_server::Server::bind_with_ops(
            &data,
            "127.0.0.1:0".parse().unwrap(),
            Tokens::new([TOKEN]).unwrap().into(),
            ssync_server::StorageConfig::default(),
            ssync_server::OpsConfig {
                ops_stats: true,
                ops_config_file: Some(cfg),
                ..Default::default()
            },
            |_| Ok(()),
        )
        .await;
        let err = result.err().expect("invalid disk config started");
        assert!(err.to_string().contains(expected), "config {name}: {err:#}");
    }
    // Each bind owns its store; dropping a server is not a shutdown barrier.
    for body in [
        format!("[disk]\ndisk_warning_bytes = {}\n", 268_435_457),
        "[disk]\ndisk_warning_bytes = 0\n".to_owned(),
        "[disk]\n".to_owned(),
    ] {
        let store = tempfile::tempdir_in(dir.path()).unwrap();
        let data = store.path().join("data");
        let cfg = cfg_dir.path().join("ok.conf");
        std::fs::write(&cfg, body).unwrap();
        let server = ssync_server::Server::bind_with_ops(
            &data,
            "127.0.0.1:0".parse().unwrap(),
            Tokens::new([TOKEN]).unwrap().into(),
            ssync_server::StorageConfig::default(),
            ssync_server::OpsConfig {
                ops_stats: true,
                ops_config_file: Some(cfg),
                ..Default::default()
            },
            |_| Ok(()),
        )
        .await
        .expect("valid disk config");
        drop(server);
    }
}
