//! Redacted audit (`--audit-json`): enabling the trail must leave every
//! response byte-for-byte identical. The stream content itself (schema,
//! enums, secret-freedom, drop accounting) is covered by unit tests on the
//! `Audit` sink; here we prove parity and reload-auditor wiring.

use std::path::Path;

use axum::http::Method;
use reqwest::RequestBuilder;
use serde_json::Value;
use ssync_server::{NamedPolicy, OpsConfig, Policy, Tokens};

use crate::{Running, error, hash, send};

const ALICE: &str = "ALICE-in-process-named-bearer-0123456789_abcdefghij";
const BOB: &str = "BOB-in-process-named-bearer-9876543210_hgfedcba-xyz";

fn named(dir: &Path) -> Policy {
    let file = dir.join("tokens");
    std::fs::write(
        &file,
        format!("ssync-named-tokens 1\nrevision 1\nalice rw {ALICE}\nbob ro {BOB}\n"),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    Policy::Named(NamedPolicy::load(&file).unwrap())
}

fn req(s: &Running, method: Method, route: &str, bearer: &str) -> RequestBuilder {
    s.client
        .request(method, format!("http://{}/v1/{route}", s.addr))
        .bearer_auth(bearer)
}

#[tokio::test]
async fn audit_on_leaves_every_response_identical() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start_ops(
        &dir.path().join("data"),
        named(dir.path()),
        OpsConfig {
            ops_stats: false,
            enable_scrub: false,
            ops_config_file: None,
            enable_limits: false,
            audit_json: true,
        },
    )
    .await;
    // The full standard request matrix behaves exactly as with audit off.
    let r = send(s.client.get(format!("http://{}/v1/health", s.addr)), 200).await;
    let health: Value = r.json().await.unwrap();
    assert_eq!(
        health,
        serde_json::json!({"status":"ok","protocol":1,"protocol_revision":3,"capabilities":["batch_blobs","fetch_batch","blob_16m_framed","packfile","h2"]})
    );
    send(
        req(&s, Method::PUT, "vault", ALICE)
            .header("if-none-match", "*")
            .body("wrapped"),
        201,
    )
    .await;
    let page = send(req(&s, Method::GET, "log", ALICE), 200).await;
    assert_eq!(
        page.headers()["content-type"],
        "application/vnd.ssync.log-frames"
    );
    send(
        req(&s, Method::PUT, &format!("blobs/{}", hash(b"photo")), ALICE).body("photo"),
        201,
    )
    .await;
    let blob = send(
        req(&s, Method::GET, &format!("blobs/{}", hash(b"photo")), ALICE),
        200,
    )
    .await;
    assert_eq!(blob.bytes().await.unwrap().as_ref(), b"photo" as &[u8]);
    error(
        req(&s, Method::PUT, "vault", BOB).body("x"),
        403,
        "forbidden",
    )
    .await;
    error(
        s.client
            .get(format!("http://{}/v1/stats", s.addr))
            .bearer_auth("WRONG-token-not-configured-0123456789"),
        401,
        "unauthorized",
    )
    .await;
    error(req(&s, Method::GET, "nope", ALICE), 404, "not_found").await;
    // HEAD follows existing auth semantics; a RO HEAD on a read route is
    // allowed, and HEAD error replies stay bodyless.
    send(req(&s, Method::HEAD, "stats", BOB), 200).await;
    send(req(&s, Method::HEAD, "nope", ALICE), 404).await;
    s.stop().await;
}

#[tokio::test]
async fn legacy_mode_with_audit_is_unchanged_and_has_no_ops_object() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start_ops(
        &dir.path().join("data"),
        Policy::Legacy(Tokens::new([crate::TOKEN]).unwrap()),
        OpsConfig {
            ops_stats: false,
            enable_scrub: false,
            ops_config_file: None,
            enable_limits: false,
            audit_json: true,
        },
    )
    .await;
    send(
        req(&s, Method::PUT, "vault", crate::TOKEN)
            .header("if-none-match", "*")
            .body("w"),
        201,
    )
    .await;
    let stats = send(req(&s, Method::GET, "stats", crate::TOKEN), 200).await;
    let body: Value = stats.json().await.unwrap();
    // Legacy stats stay bit-for-bit identical: no audit/ops fields leak in.
    assert!(body.get("ops").is_none());
    assert!(body.get("audit").is_none());
    s.stop().await;
}

#[tokio::test]
async fn reload_auditor_is_a_noop_without_audit_json() {
    let dir = tempfile::tempdir().unwrap();
    // Build a server directly so the auditor can be exercised before serve.
    let server = ssync_server::Server::bind_with_ops(
        &dir.path().join("data"),
        "127.0.0.1:0".parse().unwrap(),
        named(dir.path()),
        ssync_server::StorageConfig::default(),
        OpsConfig::default(),
        |_| Ok(()),
    )
    .await
    .unwrap();
    // The auditor exists even with audit off and must not panic.
    server.reload_auditor().refused();
    server
        .reload_auditor()
        .applied(&ssync_server::ReloadOutcome::Applied {
            revision: 3,
            draining: false,
        });
}
