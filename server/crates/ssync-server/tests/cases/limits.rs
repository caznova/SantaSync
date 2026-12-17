//! Bounded admission (`--enable-limits`): token buckets per credential and
//! global, a shared denial budget, and an in-flight mutation-body cap.
//! Limits are off by default and never throttle; refusals are pre-decision
//! 429s with the standard envelope; health stays exempt.

use std::path::Path;
use std::time::Duration;

use axum::http::{HeaderMap, Method};
use reqwest::RequestBuilder;
use serde_json::Value;
use ssync_server::{NamedPolicy, OpsConfig, Policy, Tokens};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::{Running, TOKEN, error, hash, send};

const ALICE: &str = "ALICE-in-process-named-bearer-0123456789_abcdefghij";
const BOB: &str = "BOB-in-process-named-bearer-9876543210_hgfedcba-xyz";
const CAROL: &str = "CAROL-in-process-named-bearer-qrstuvwxyz_11223344556677";

fn ops(dir: &Path, text: Option<&str>, enable: bool) -> OpsConfig {
    match text {
        Some(text) => {
            let file = dir.join("ops-config.toml");
            std::fs::write(&file, text).unwrap();
            OpsConfig {
                ops_stats: false,
                enable_scrub: false,
                ops_config_file: Some(file),
                enable_limits: enable,
                audit_json: false,
            }
        }
        None => OpsConfig {
            ops_stats: false,
            enable_scrub: false,
            ops_config_file: None,
            enable_limits: enable,
            audit_json: false,
        },
    }
}

fn legacy() -> Policy {
    Policy::Legacy(Tokens::new([TOKEN]).unwrap())
}

fn named(dir: &Path, rows: &[(&str, &str, &str)]) -> Policy {
    let mut text = String::from("ssync-named-tokens 1\nrevision 1\n");
    for (name, role, secret) in rows {
        text.push_str(&format!("{name} {role} {secret}\n"));
    }
    let file = dir.join("tokens");
    std::fs::write(&file, &text).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    Policy::Named(NamedPolicy::load(&file).unwrap())
}

const TINY: &str = "\
[limits]
requests_per_second = 1
request_burst = 1
global_requests_per_second = 10
global_request_burst = 10
auth_denials_per_second = 10
auth_denial_burst = 10
uploads_per_credential = 1
uploads_global = 1
";

/// Generous request budgets so only the upload cap is under test.
const UPLOAD_ONLY: &str = "\
[limits]
requests_per_second = 100
request_burst = 100
global_requests_per_second = 100
global_request_burst = 100
auth_denials_per_second = 10
auth_denial_burst = 10
uploads_per_credential = 1
uploads_global = 1
";

const UPLOAD_GLOBAL_ONLY: &str = "\
[limits]
requests_per_second = 100
request_burst = 100
global_requests_per_second = 100
global_request_burst = 100
auth_denials_per_second = 10
auth_denial_burst = 10
uploads_per_credential = 2
uploads_global = 2
";

fn req(s: &Running, method: Method, route: &str, bearer: &str) -> RequestBuilder {
    s.client
        .request(method, format!("http://{}/v1/{route}", s.addr))
        .bearer_auth(bearer)
}

/// Open a raw connection whose POST /v1/log headers are sent but whose body
/// never arrives, so the server holds an in-flight upload permit.
async fn stalled_log_upload(s: &Running, bearer: &str, tag: u8) -> tokio::net::TcpStream {
    use tokio::net::TcpStream;
    let mut conn = TcpStream::connect(s.addr).await.unwrap();
    let head = format!(
        "POST /v1/log HTTP/1.1\r\nHost: {}\r\nauthorization: Bearer {bearer}\r\n\
         content-length: 4\r\nx-ssync-record-id: {}\r\nconnection: keep-alive\r\n\r\n",
        s.addr,
        [tag; 16]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>(),
    );
    conn.write_all(head.as_bytes()).await.unwrap();
    conn.flush().await.unwrap();
    conn
}

async fn finish(conn: &mut tokio::net::TcpStream, body: &[u8]) -> Vec<u8> {
    conn.write_all(body).await.unwrap();
    conn.flush().await.unwrap();
    // Read one bounded chunk: the 201 reply is far smaller than this, and a
    // keep-alive connection never reaches EOF.
    let mut buf = vec![0u8; 512];
    let n = tokio::time::timeout(Duration::from_secs(10), conn.read(&mut buf))
        .await
        .expect("response within 10s")
        .unwrap();
    buf.truncate(n);
    buf
}

#[tokio::test]
async fn limits_off_never_throttles() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start_ops(
        &dir.path().join("data"),
        legacy(),
        ops(dir.path(), None, false),
    )
    .await;
    send(
        req(&s, Method::PUT, "vault", TOKEN)
            .header("if-none-match", "*")
            .body("wrapped"),
        201,
    )
    .await;
    // Far more requests than any tuned budget would allow: all succeed.
    for _ in 0..25 {
        send(req(&s, Method::GET, "stats", TOKEN), 200).await;
    }
    s.stop().await;
}

#[tokio::test]
async fn health_stays_exempt_under_limit_pressure() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start_ops(
        &dir.path().join("data"),
        legacy(),
        ops(dir.path(), Some(TINY), true),
    )
    .await;
    // Exhaust the authenticated budget with stats calls.
    send(req(&s, Method::GET, "stats", TOKEN), 200).await;
    error(req(&s, Method::GET, "stats", TOKEN), 429, "rate_limited").await;
    // Health is exempt from authenticated limits and unaffected.
    let r = send(s.client.get(format!("http://{}/v1/health", s.addr)), 200).await;
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["status"], "ok");
    s.stop().await;
}

#[tokio::test]
async fn request_budget_refusal_is_429_with_retry_after() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start_ops(
        &dir.path().join("data"),
        legacy(),
        ops(dir.path(), Some(TINY), true),
    )
    .await;
    send(
        req(&s, Method::PUT, "vault", TOKEN)
            .header("if-none-match", "*")
            .body("wrapped"),
        201,
    )
    .await;
    let refused = send(req(&s, Method::GET, "stats", TOKEN), 429).await;
    let headers: &HeaderMap = refused.headers();
    assert_eq!(headers["retry-after"], "1");
    assert_eq!(headers["content-type"], "application/json");
    // No connection-close for ordinary budget refusals; the framed envelope
    // is still possible.
    assert!(refused.headers().get("connection").is_none());
    // Refill grants again after the retry window.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    send(req(&s, Method::GET, "stats", TOKEN), 200).await;
    s.stop().await;
}

#[tokio::test]
async fn denials_are_401_within_budget_then_generic_429_with_close() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start_ops(
        &dir.path().join("data"),
        legacy(),
        ops(
            dir.path(),
            Some(&TINY.replace("auth_denial_burst = 10", "auth_denial_burst = 1")),
            true,
        ),
    )
    .await;
    // First bad bearer: normal 401 within the denial budget.
    error(
        s.client
            .get(format!("http://{}/v1/stats", s.addr))
            .bearer_auth("WRONG-token-not-configured-0123456789"),
        401,
        "unauthorized",
    )
    .await;
    // Budget exhausted: generic 429, connection close, no per-caller detail.
    let refused = send(
        s.client
            .get(format!("http://{}/v1/stats", s.addr))
            .bearer_auth("WRONG-token-not-configured-0123456789"),
        429,
    )
    .await;
    assert_eq!(refused.headers()["connection"], "close");
    assert_eq!(refused.headers()["retry-after"], "1");
    let body: Value = refused.json().await.unwrap();
    assert_eq!(body["error"]["code"], "rate_limited");
    // A valid bearer is unaffected by the denial budget.
    send(req(&s, Method::GET, "stats", TOKEN), 200).await;
    s.stop().await;
}

#[tokio::test]
async fn upload_cap_refuses_with_upload_busy_and_releases_on_completion() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start_ops(
        &dir.path().join("data"),
        legacy(),
        ops(dir.path(), Some(UPLOAD_ONLY), true),
    )
    .await;
    send(
        req(&s, Method::PUT, "vault", TOKEN)
            .header("if-none-match", "*")
            .body("wrapped"),
        201,
    )
    .await;
    // Hold the single global upload slot with a stalled body.
    let mut stalled = stalled_log_upload(&s, TOKEN, 0x11).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    // Another caller hits the (global == per-credential) cap.
    let refused = send(
        req(&s, Method::POST, "log", TOKEN)
            .header("x-ssync-record-id", "22".repeat(16))
            .body("other"),
        429,
    )
    .await;
    assert_eq!(refused.headers()["retry-after"], "1");
    let body: Value = refused.json().await.unwrap();
    assert_eq!(body["error"]["code"], "upload_busy");
    // Reads are not uploads: they still work while the slot is held.
    send(req(&s, Method::GET, "log", TOKEN), 200).await;
    // Finish the stalled upload; the permit is released and uploads resume.
    let response = finish(&mut stalled, b"body").await;
    assert!(response.starts_with(b"HTTP/1.1 201"), "got {response:?}");
    let ack: Value = send(
        req(&s, Method::POST, "log", TOKEN)
            .header("x-ssync-record-id", "33".repeat(16))
            .body("third"),
        201,
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(ack["seq"], 2);
    s.stop().await;
}

#[tokio::test]
async fn global_upload_cap_spans_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start_ops(
        &dir.path().join("data"),
        named(
            dir.path(),
            &[
                ("alice", "rw", ALICE),
                ("bob", "rw", BOB),
                ("carol", "rw", CAROL),
            ],
        ),
        ops(dir.path(), Some(UPLOAD_GLOBAL_ONLY), true),
    )
    .await;
    send(
        req(&s, Method::PUT, "vault", ALICE)
            .header("if-none-match", "*")
            .body("wrapped"),
        201,
    )
    .await;
    // Two credentials each hold one slot; a third from either is refused on
    // the global cap even though its per-credential budget is not exhausted.
    let mut a = stalled_log_upload(&s, ALICE, 0x44).await;
    let mut b = stalled_log_upload(&s, BOB, 0x55).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let refused = send(
        req(&s, Method::POST, "log", CAROL)
            .header("x-ssync-record-id", "66".repeat(16))
            .body("x"),
        429,
    )
    .await;
    let body: Value = refused.json().await.unwrap();
    assert_eq!(body["error"]["code"], "upload_busy");
    assert!(finish(&mut a, b"aaaa").await.starts_with(b"HTTP/1.1 201"));
    assert!(finish(&mut b, b"bbbb").await.starts_with(b"HTTP/1.1 201"));
    // Slots released: uploads work again.
    send(
        req(&s, Method::POST, "log", CAROL)
            .header("x-ssync-record-id", "77".repeat(16))
            .body("third"),
        201,
    )
    .await;
    s.stop().await;
}

#[tokio::test]
async fn bad_ops_config_fails_startup_even_with_limits_off() {
    let dir = tempfile::tempdir().unwrap();
    // Unknown key, missing key, non-integral value, duplicate key.
    for text in [
        TINY.replace("request_burst = 1", "request_burst = 1\nmystery = 2"),
        TINY.replace("request_burst = 1\n", ""),
        TINY.replace("request_burst = 1", "request_burst = 1.5"),
        TINY.replace(
            "uploads_global = 1",
            "uploads_global = 1\nuploads_global = 1",
        ),
    ] {
        let result = ssync_server::Server::bind_with_ops(
            &dir.path().join("data"),
            "127.0.0.1:0".parse().unwrap(),
            legacy(),
            ssync_server::StorageConfig::default(),
            ops(dir.path(), Some(&text), false),
            |_| Ok(()),
        )
        .await;
        assert!(result.is_err(), "accepted invalid ops config: {text}");
    }
    // A valid config with the feature off starts fine.
    let result = ssync_server::Server::bind_with_ops(
        &dir.path().join("data"),
        "127.0.0.1:0".parse().unwrap(),
        legacy(),
        ssync_server::StorageConfig::default(),
        ops(dir.path(), Some(TINY), false),
        |_| Ok(()),
    )
    .await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn limits_preserve_normal_authorization_errors() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start_ops(
        &dir.path().join("data"),
        named(dir.path(), &[("alice", "rw", ALICE), ("bob", "ro", BOB)]),
        ops(dir.path(), Some(UPLOAD_ONLY), true),
    )
    .await;
    send(
        req(&s, Method::PUT, "vault", ALICE)
            .header("if-none-match", "*")
            .body("wrapped"),
        201,
    )
    .await;
    // A valid RO bearer is still forbidden (limits charged, outcome kept);
    // an unlisted bearer is still 401; unknown routes still 404.
    error(
        req(&s, Method::PUT, &format!("blobs/{}", hash(b"x")), BOB).body("x"),
        403,
        "forbidden",
    )
    .await;
    error(
        s.client
            .get(format!("http://{}/v1/stats", s.addr))
            .bearer_auth(CAROL),
        401,
        "unauthorized",
    )
    .await;
    error(req(&s, Method::GET, "nope", ALICE), 404, "not_found").await;
    send(
        req(&s, Method::PUT, &format!("blobs/{}", hash(b"x")), ALICE).body("x"),
        201,
    )
    .await;
    s.stop().await;
}
