//! Named bearer RO/RW credentials: role matrix, status precedence and the
//! storage-extension authorization seams (checkpoint publisher, GC operator).
use super::*;
use std::{fs, os::unix::fs::PermissionsExt};

const RO: &str = "RO-in-process-named-bearer-0123456789_abcdefghij";
const RW: &str = "RW-in-process-named-bearer-9876543210_hgfedcba-xyz";
const OTHER: &str = "OTHER-in-process-bearer-qrstuvwxyz_1234567890-ab";
const STRANGER: &str = "STRANGER-in-process-bearer-abcdefghijklmnopqrst";

fn named_file(dir: &Path, revision: u64, rows: &[(&str, &str, &str)]) -> std::path::PathBuf {
    let path = dir.join("named-tokens");
    let mut s = format!("ssync-named-tokens 1\nrevision {revision}\n");
    for (name, role, bearer) in rows {
        s.push_str(&format!("{name} {role} {bearer}\n"));
    }
    fs::write(&path, s).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    path
}

fn token_file(dir: &Path, name: &str, token: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("{token}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    path
}

fn as_named(dir: &Path, rows: &[(&str, &str, &str)]) -> ssync_server::Policy {
    ssync_server::Policy::Named(ssync_server::NamedPolicy::load(named_file(dir, 1, rows)).unwrap())
}

async fn start_named(rows: &[(&str, &str, &str)]) -> Running {
    // Keep the config directory alive for the duration of the test; the
    // server only reads the file, and tests are short-lived processes.
    let dir: &'static tempfile::TempDir = Box::leak(Box::new(tempfile::tempdir().unwrap()));
    Running::start_policy(&dir.path().join("data"), as_named(dir.path(), rows)).await
}

fn req(s: &Running, method: Method, route: &str, bearer: &str) -> RequestBuilder {
    s.client
        .request(method, format!("http://{}/v1/{route}", s.addr))
        .bearer_auth(bearer)
}

/// GC control routes live under `/v2`.
fn req2(s: &Running, method: Method, route: &str, bearer: &str) -> RequestBuilder {
    s.client
        .request(method, format!("http://{}/v2/{route}", s.addr))
        .bearer_auth(bearer)
}

#[tokio::test]
async fn named_role_matrix_and_status_precedence() {
    let s = start_named(&[("reader", "ro", RO), ("writer", "rw", RW)]).await;
    let public = |route| s.client.get(format!("http://{}/v1/{route}", s.addr));
    // Public health includes the storage capability and is key-exact.
    assert_eq!(
        json_ok(public("health"), 200).await,
        json!({"status":"ok","protocol":1,"protocol_revision":3,"capabilities":["batch_blobs","fetch_batch","blob_16m_framed","packfile","h2"]})
    );
    // HEAD health still requires a bearer; health GET is the only exemption.
    // HEAD errors carry the status code only, never a body.
    send(
        s.client
            .request(Method::HEAD, format!("http://{}/v1/health", s.addr)),
        401,
    )
    .await;
    // Missing, malformed and unknown bearers are 401, on reads and writes.
    for bearer in [None, Some("Basic x"), Some(STRANGER)] {
        let mut r = s
            .client
            .request(Method::GET, format!("http://{}/v1/stats", s.addr));
        if let Some(b) = bearer {
            r = r.bearer_auth(b);
        }
        error(r, 401, "unauthorized").await;
    }
    // RW writes normally in the same vault.
    send(
        req(&s, Method::PUT, "vault", RW)
            .header("if-none-match", "*")
            .body("wrapped"),
        201,
    )
    .await;
    let blob = hash(b"photo");
    send(
        req(&s, Method::PUT, &format!("blobs/{blob}"), RW).body("photo"),
        201,
    )
    .await;
    send(
        req(&s, Method::POST, "log", RW)
            .header("x-ssync-record-id", "ab".repeat(16))
            .body("record"),
        201,
    )
    .await;
    // RO may read everything, including stats, log reads and missing.
    for route in ["stats", "log/head", "vault", "log?after=0"] {
        let status = send(req(&s, Method::GET, route, RO), 200).await.status();
        assert!(status.is_success(), "{route}");
    }
    let ghost = "aa".repeat(32);
    let missing = json_ok(
        req(&s, Method::POST, "blobs/missing", RO)
            .header("content-type", "application/json")
            .body(format!("{{\"ids\":[\"{ghost}\"]}}")),
        200,
    )
    .await;
    assert_eq!(missing, json!({"missing":[ghost]}));
    // RO may not write, before any request validation of the target.
    for r in [
        req(&s, Method::PUT, &format!("blobs/{}", hash(b"x")), RO),
        req(&s, Method::PUT, "vault", RO),
        req(&s, Method::POST, "log", RO),
        req(&s, Method::PUT, "blobs/not-an-id", RO),
    ] {
        error(
            r.header("content-type", "application/octet-stream")
                .body("x"),
            403,
            "forbidden",
        )
        .await;
    }
    // The writes are visible to RO.
    assert_eq!(
        send(req(&s, Method::GET, &format!("blobs/{blob}"), RO), 200)
            .await
            .bytes()
            .await
            .unwrap(),
        "photo"
    );
    // Unsupported method is 404 after authentication, not 403/405.
    error(req(&s, Method::DELETE, "vault", RW), 404, "not_found").await;
    // Unknown route after authentication is 404.
    error(req(&s, Method::GET, "unknown-route", RW), 404, "not_found").await;
    s.stop().await;
}

#[tokio::test]
async fn named_empty_file_denies_all_authenticated_traffic() {
    let s = start_named(&[]).await;
    let public = s.client.get(format!("http://{}/v1/health", s.addr));
    assert_eq!(
        json_ok(public, 200).await,
        json!({"status":"ok","protocol":1,"protocol_revision":3,"capabilities":["batch_blobs","fetch_batch","blob_16m_framed","packfile","h2"]})
    );
    for route in ["stats", "vault"] {
        let mut r = s
            .client
            .request(Method::GET, format!("http://{}/v1/{route}", s.addr));
        r = r.bearer_auth(RW);
        error(r, 401, "unauthorized").await;
    }
    s.stop().await;
}

#[tokio::test]
async fn named_credentials_drive_checkpoint_and_gc_authorization() {
    let dir = tempfile::tempdir().unwrap();
    // The named tokens file itself is unused here; publishers/operators drive
    // the allowlists.
    let _ = named_file(dir.path(), 1, &[("reader", "ro", RO), ("writer", "rw", RW)]);
    // The RW secret is the checkpoint publisher and GC operator; the RO
    // secret is listed too: roles do not grant those, the allowlists do --
    // and the RO role still denies every write even when allowlisted.
    let publishers = token_file(dir.path(), "publishers", RO);
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&publishers)
            .unwrap();
        use std::io::Write as _;
        writeln!(f, "{RW}").unwrap();
    }
    let operators = token_file(dir.path(), "operators", RO);
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&operators)
            .unwrap();
        use std::io::Write as _;
        writeln!(f, "{RW}").unwrap();
    }
    let storage = ssync_server::StorageConfig {
        enable_checkpoint: true,
        checkpoint_publishers: Some(Tokens::load(Some(publishers.as_path()), None).unwrap()),
        enable_gc: true,
        enable_gc_sweep: false,
        managed_store: false,
        gc_operators: Some(Tokens::load(Some(operators.as_path()), None).unwrap()),
        ..Default::default()
    };
    let policy = as_named(
        dir.path(),
        &[
            ("reader", "ro", RO),
            ("writer", "rw", RW),
            ("other", "rw", OTHER),
        ],
    );
    let server = Server::bind_with_ops(
        dir.path().join("data"),
        "127.0.0.1:0".parse().unwrap(),
        policy,
        storage,
        ssync_server::OpsConfig::default(),
        |_| Ok(()),
    )
    .await
    .unwrap();
    let addr = server.local_addr().unwrap();
    let (stop, rx) = oneshot::channel();
    let task = tokio::spawn(server.serve(async {
        let _ = rx.await;
    }));
    let s = Running {
        client: client(),
        addr,
        stop,
        task,
        named: None,
    };
    // Vault and a first record must exist for checkpoint PUT bindings.
    send(
        req(&s, Method::PUT, "vault", RW)
            .header("if-none-match", "*")
            .body("wrapped"),
        201,
    )
    .await;
    send(
        req(&s, Method::POST, "log", RW)
            .header("x-ssync-record-id", "cd".repeat(16))
            .body("record"),
        201,
    )
    .await;
    // Features: checkpoint capability is visible to any valid bearer; the gc
    // capability only to the operator allowlist, never by role alone.
    let ro_features = json_ok(req(&s, Method::GET, "storage/features", RO), 200).await;
    assert_eq!(ro_features["checkpoint"], 1);
    assert_eq!(ro_features["gc"], "plan");
    let rw_features = json_ok(req(&s, Method::GET, "storage/features", RW), 200).await;
    assert_eq!(rw_features["checkpoint"], 1);
    assert_eq!(rw_features["gc"], "plan");
    let other_features = json_ok(req(&s, Method::GET, "storage/features", OTHER), 200).await;
    assert_eq!(other_features["checkpoint"], 1);
    assert!(other_features.get("gc").is_none());
    // RO is in the publisher allowlist, but the RO role cannot write: 403
    // before the allowlist probe and any body consumption.
    error(
        req(&s, Method::PUT, "checkpoint", RO)
            .header("content-type", "application/octet-stream")
            .header("content-length", "1")
            .body("x"),
        403,
        "forbidden",
    )
    .await;
    // RW may write in general but is not a publisher: 404.
    error(
        req(&s, Method::PUT, "checkpoint", OTHER)
            .header("content-type", "application/octet-stream")
            .header("content-length", "1")
            .body("x"),
        404,
        "not_found",
    )
    .await;
    // A published checkpoint is readable by RO and RW alike.
    let vault_etag = blake3::hash(b"wrapped").to_hex().to_string();
    let etag_header = format!("\"{vault_etag}\"");
    let d0 = blake3::hash(b"ssync/checkpoint-prefix/1");
    let mut h = blake3::Hasher::new();
    h.update(d0.as_bytes());
    h.update(&1u64.to_be_bytes());
    h.update(&(b"record".len() as u32).to_be_bytes());
    h.update(&[0xcdu8; 16]);
    h.update(b"record");
    let prefix = h.finalize().to_hex().to_string();
    let body = b"checkpoint-cipher";
    send(
        req(&s, Method::PUT, "checkpoint", RW)
            .header("content-type", "application/octet-stream")
            .header("x-ssync-checkpoint-seq", "1")
            .header("x-ssync-vault-etag", &etag_header)
            .header("x-ssync-prefix", &prefix)
            .header("if-none-match", "*")
            .body(body.as_slice().to_owned()),
        201,
    )
    .await;
    for bearer in [RO, RW] {
        let got = send(req(&s, Method::GET, "checkpoint", bearer), 200).await;
        assert_eq!(
            got.bytes().await.unwrap().as_ref(),
            body,
            "checkpoint readable by {bearer}"
        );
    }
    // GC routes follow the operator allowlist; the mutating ones additionally
    // require the RW role even for a listed RO operator.
    error(
        req2(&s, Method::POST, "gc/plans", OTHER)
            .header("content-type", "application/json")
            .body("{}"),
        404,
        "not_found",
    )
    .await;
    error(
        req2(&s, Method::POST, "gc/plans", RO)
            .header("content-type", "application/json")
            .body("{}"),
        403,
        "forbidden",
    )
    .await;
    // A listed RW operator drives a real plan; a listed RO operator may read
    // it but may not mark, seal or sweep it.
    let head = json_ok(req(&s, Method::GET, "log/head", RW), 200).await["seq"]
        .as_u64()
        .unwrap();
    let vault = send(req(&s, Method::GET, "vault", RW), 200).await;
    let vault_etag_quoted = vault.headers()["etag"].to_str().unwrap().to_owned();
    let plan_body = serde_json::json!({
        "request_id": "aa".repeat(16),
        "head": head,
        "vault_etag": vault_etag_quoted.trim_matches('"'),
        "coverage": "current-only",
    });
    let created = send(
        req2(&s, Method::POST, "gc/plans", RW)
            .header("content-type", "application/json")
            .body(plan_body.to_string()),
        201,
    )
    .await;
    let plan: Value = created.json().await.unwrap();
    let plan_id = plan["plan"].as_str().unwrap().to_owned();
    error(
        req2(&s, Method::PUT, &format!("gc/plans/{plan_id}/marks/0"), RO)
            .header("content-type", "application/octet-stream")
            .body([0u8; 32].as_slice().to_owned()),
        403,
        "forbidden",
    )
    .await;
    for bearer in [RO, RW] {
        json_ok(
            req2(&s, Method::GET, &format!("gc/plans/{plan_id}"), bearer),
            200,
        )
        .await;
    }
    s.stop().await;
}

#[tokio::test]
async fn legacy_mode_is_unchanged_by_named_mode_code_paths() {
    // Legacy tokens still authenticate every route with one unrestricted grant.
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    send(
        s.put("vault").header("if-none-match", "*").body("wrapped"),
        201,
    )
    .await;
    error(s.get("stats").bearer_auth(RO), 401, "unauthorized").await;
    let stats = json_ok(s.get("stats"), 200).await;
    assert!(stats.get("ops").is_none(), "no ops object in legacy mode");
    s.stop().await;
}
