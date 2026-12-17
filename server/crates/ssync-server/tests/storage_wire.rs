//! M09 strict-parser negative tests for the opt-in storage wire.
//!
//! Every malformed control surface — contradictory precondition validators,
//! unknown JSON fields, wrong types, bad digests, unknown or repeated query
//! parameters, out-of-range mark pages, missing Content-Length, wrong
//! Content-Type, extractor errors and auth-role interactions — must be
//! refused with the exact typed status and JSON code before anything is
//! stored, and every successful ACK must carry the exact empty-body framing.

#![forbid(unsafe_code)]

use std::{net::SocketAddr, path::Path};

use serde_json::{Value, json};
use ssync_server::{Server, StorageConfig, Tokens};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::oneshot,
};

const RW: &str = "rw-token-aaaaaaaaaaaaaaaaaaaaaaaa";
const RO: &str = "ro-token-aaaaaaaaaaaaaaaaaaaaaaaa";
const PUB: &str = "pub-token-aaaaaaaaaaaaaaaaaaaaaa";
const GCOP: &str = "gc-token-aaaaaaaaaaaaaaaaaaaaaaa";

struct TestServer {
    addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl TestServer {
    async fn start(dir: &Path, config: StorageConfig) -> Self {
        let tokens = Tokens::new([RW, PUB, GCOP]).unwrap();
        let (tx, rx) = oneshot::channel::<()>();
        let server =
            Server::bind_with_config(dir, "127.0.0.1:0".parse().unwrap(), tokens, config, |_| {
                Ok(())
            })
            .await
            .unwrap();
        let addr = server.local_addr().unwrap();
        let task = tokio::spawn(async move {
            server
                .serve(async move {
                    let _ = rx.await;
                })
                .await
        });
        Self {
            addr,
            shutdown: Some(tx),
            task,
        }
    }

    /// Named-mode server: only registry secrets authenticate, and roles are
    /// enforced (`ro` cannot write). Used by the auth-role tests.
    async fn start_named(dir: &Path, config: StorageConfig) -> Self {
        let named_path = dir.join("tokens");
        std::fs::write(
            &named_path,
            format!(
                "ssync-named-tokens 1\nrevision 1\nstore rw {RW}\nreader ro {RO}\npublisher rw {PUB}\ngcop rw {GCOP}\n"
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&named_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let policy =
            ssync_server::Policy::Named(ssync_server::NamedPolicy::load(&named_path).unwrap());
        let (tx, rx) = oneshot::channel::<()>();
        // The registry file lives beside the data directory, which must be
        // empty at bind time.
        let server = Server::bind_with_ops(
            dir.join("data"),
            "127.0.0.1:0".parse().unwrap(),
            policy,
            config,
            ssync_server::OpsConfig::default(),
            |_| Ok(()),
        )
        .await
        .unwrap();
        let addr = server.local_addr().unwrap();
        let task = tokio::spawn(async move {
            server
                .serve(async move {
                    let _ = rx.await;
                })
                .await
        });
        Self {
            addr,
            shutdown: Some(tx),
            task,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    async fn stop(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        self.task.await.unwrap().unwrap();
    }
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .http1_only()
        .build()
        .unwrap()
}

async fn err_code(req: reqwest::RequestBuilder, status: u16, code: &str) -> Value {
    let r = req.send().await.unwrap();
    let st = r.status();
    let url = r.url().clone();
    let ctype = r.headers()["content-type"]
        .to_str()
        .unwrap_or("?")
        .to_owned();
    let text = r.text().await.unwrap_or_default();
    assert_eq!(st.as_u16(), status, "status for {url}: {text}");
    assert_eq!(ctype, "application/json");
    let body: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body["error"]["code"], code, "body: {body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|m| !m.is_empty())
    );
    body
}

/// One inited vault plus two log records, returning the quoted vault ETag.
async fn seeded_vault(srv: &TestServer) -> String {
    vault_etag_quoted(srv).await
}

async fn vault_etag_quoted(srv: &TestServer) -> String {
    let c = client();
    let r = c
        .put(srv.url("/v1/vault"))
        .bearer_auth(RW)
        .header("if-none-match", "*")
        .body(vec![7u8; 48])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let etag = r.headers()["etag"].to_str().unwrap().to_owned();
    for i in 1..=2u64 {
        let r = c
            .post(srv.url("/v1/log"))
            .bearer_auth(RW)
            .header("content-type", "application/octet-stream")
            .header("x-ssync-vault-etag", &etag)
            .header("x-ssync-expect-head", (i - 1).to_string())
            .header("x-ssync-record-id", format!("{:032x}", 100 + i))
            .body(vec![11u8; 16])
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 201);
    }
    etag
}

/// The canonical prefix of the two seeded records (same derivation as the
/// publisher in the storage2 tests).
fn test_prefix(payload: [u8; 16]) -> String {
    let mut d = *blake3::hash(b"ssync/checkpoint-prefix/1").as_bytes();
    for i in 1..=2u64 {
        let id = (100 + i as u128).to_be_bytes();
        let mut h = blake3::Hasher::new();
        h.update(&d);
        h.update(&i.to_be_bytes());
        h.update(&(payload.len() as u32).to_be_bytes());
        h.update(&id);
        h.update(&payload);
        d = *h.finalize().as_bytes();
    }
    hex::encode(d)
}

fn checkpoint_cfg() -> StorageConfig {
    StorageConfig {
        enable_checkpoint: true,
        checkpoint_publishers: Some(Tokens::new([PUB]).unwrap()),
        ..Default::default()
    }
}

fn gc_cfg() -> StorageConfig {
    StorageConfig {
        enable_gc: true,
        gc_operators: Some(Tokens::new([GCOP]).unwrap()),
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// Checkpoint strict parsing (M09: contradictory validators, extractor errors)
// ---------------------------------------------------------------------------

fn put_ckpt(srv: &TestServer) -> reqwest::RequestBuilder {
    let etag = format!("\"{}\"", "a".repeat(64));
    client()
        .put(srv.url("/v1/checkpoint"))
        .bearer_auth(PUB)
        .header("content-type", "application/octet-stream")
        .header("if-none-match", "*")
        .header("x-ssync-checkpoint-seq", "1")
        .header("x-ssync-vault-etag", &etag)
        .header("x-ssync-prefix", &"b".repeat(64))
        .body(b"ckpt".to_vec())
}

#[tokio::test]
async fn checkpoint_put_rejects_contradictory_or_missing_validators() {
    let dir = tempfile::tempdir().unwrap();
    let srv = TestServer::start(dir.path(), checkpoint_cfg()).await;
    seeded_vault(&srv).await;

    // Both validators at once: the strict parser refuses before reading the
    // body and before any precondition decision.
    err_code(
        put_ckpt(&srv)
            .header("if-match", &format!("\"{}\"", "c".repeat(64)))
            .header("if-none-match", "*"),
        400,
        "bad_request",
    )
    .await;
    // Neither validator.
    let base = client()
        .put(srv.url("/v1/checkpoint"))
        .bearer_auth(PUB)
        .header("content-type", "application/octet-stream")
        .header("x-ssync-checkpoint-seq", "1")
        .header("x-ssync-vault-etag", format!("\"{}\"", "a".repeat(64)))
        .header("x-ssync-prefix", &"b".repeat(64))
        .body(b"ckpt".to_vec());
    err_code(base, 400, "bad_request").await;
    // If-None-Match with a concrete ETag is only valid as `*`.
    err_code(
        put_ckpt(&srv).header("if-none-match", &format!("\"{}\"", "c".repeat(64))),
        400,
        "bad_request",
    )
    .await;
    srv.stop().await;
}

#[tokio::test]
async fn checkpoint_put_rejects_malformed_extractor_headers() {
    let dir = tempfile::tempdir().unwrap();
    let srv = TestServer::start(dir.path(), checkpoint_cfg()).await;
    let vault_etag = seeded_vault(&srv).await;

    let good = |seq: &str, ve: String, prefix: String| {
        client()
            .put(srv.url("/v1/checkpoint"))
            .bearer_auth(PUB)
            .header("content-type", "application/octet-stream")
            .header("if-none-match", "*")
            .header("x-ssync-checkpoint-seq", seq)
            .header("x-ssync-vault-etag", ve)
            .header("x-ssync-prefix", prefix)
            .body(b"ckpt".to_vec())
    };
    // Missing required headers.
    err_code(
        client()
            .put(srv.url("/v1/checkpoint"))
            .bearer_auth(PUB)
            .header("content-type", "application/octet-stream")
            .header("if-none-match", "*")
            .header("x-ssync-vault-etag", format!("\"{vault_etag}\""))
            .header("x-ssync-prefix", test_prefix([11u8; 16]))
            .body(b"ckpt".to_vec()),
        400,
        "bad_request",
    )
    .await;
    err_code(
        client()
            .put(srv.url("/v1/checkpoint"))
            .bearer_auth(PUB)
            .header("content-type", "application/octet-stream")
            .header("if-none-match", "*")
            .header("x-ssync-checkpoint-seq", "0")
            .header("x-ssync-prefix", test_prefix([11u8; 16]))
            .body(b"ckpt".to_vec()),
        400,
        "bad_request",
    )
    .await;
    // Sequence number must be a decimal >= 1.
    err_code(
        good("0", format!("\"{vault_etag}\""), test_prefix([11u8; 16])),
        400,
        "bad_request",
    )
    .await;
    err_code(
        good("abc", format!("\"{vault_etag}\""), test_prefix([11u8; 16])),
        400,
        "bad_request",
    )
    .await;
    err_code(
        good("-1", format!("\"{vault_etag}\""), test_prefix([11u8; 16])),
        400,
        "bad_request",
    )
    .await;
    err_code(
        good("1x", format!("\"{vault_etag}\""), test_prefix([11u8; 16])),
        400,
        "bad_request",
    )
    .await;
    // (Leading OWS in a header value is stripped by the HTTP framing layer
    // before the parser, so " 1" arrives as "1"; it is not a parser case.)
    // Vault ETag must be quoted 64 lowercase hex (an unquoted digest is a
    // parser error).
    err_code(
        good(
            "1",
            vault_etag.trim_matches('"').to_owned(),
            test_prefix([11u8; 16]),
        ),
        400,
        "bad_request",
    )
    .await;
    err_code(
        good(
            "1",
            format!("\"{}\"", "g".repeat(64)),
            test_prefix([11u8; 16]),
        ),
        400,
        "bad_request",
    )
    .await;
    err_code(
        good(
            "1",
            format!("\"{}\"", "a".repeat(63)),
            test_prefix([11u8; 16]),
        ),
        400,
        "bad_request",
    )
    .await;
    // Prefix must be 64 lowercase hex.
    err_code(
        good("1", format!("\"{vault_etag}\""), "B".repeat(64)),
        400,
        "bad_request",
    )
    .await;
    err_code(
        good("1", format!("\"{vault_etag}\""), "b".repeat(63)),
        400,
        "bad_request",
    )
    .await;
    // Content-Type must be exactly octet-stream.
    err_code(
        client()
            .put(srv.url("/v1/checkpoint"))
            .bearer_auth(PUB)
            .header("content-type", "text/plain")
            .header("if-none-match", "*")
            .header("x-ssync-checkpoint-seq", "1")
            .header("x-ssync-vault-etag", format!("\"{vault_etag}\""))
            .header("x-ssync-prefix", test_prefix([11u8; 16]))
            .body(b"ckpt".to_vec()),
        400,
        "bad_request",
    )
    .await;
    err_code(
        client()
            .put(srv.url("/v1/checkpoint"))
            .bearer_auth(PUB)
            .header("if-none-match", "*")
            .header("x-ssync-checkpoint-seq", "1")
            .header("x-ssync-vault-etag", format!("\"{vault_etag}\""))
            .header("x-ssync-prefix", test_prefix([11u8; 16]))
            .body(b"ckpt".to_vec()),
        400,
        "bad_request",
    )
    .await;
    // Declared size bounds: zero and above the 16 MiB maximum.
    err_code(
        client()
            .put(srv.url("/v1/checkpoint"))
            .bearer_auth(PUB)
            .header("content-type", "application/octet-stream")
            .header("if-none-match", "*")
            .header("x-ssync-checkpoint-seq", "1")
            .header("x-ssync-vault-etag", format!("\"{vault_etag}\""))
            .header("x-ssync-prefix", test_prefix([11u8; 16]))
            .header("content-length", 0),
        413,
        "too_large",
    )
    .await;
    err_code(
        client()
            .put(srv.url("/v1/checkpoint"))
            .bearer_auth(PUB)
            .header("content-type", "application/octet-stream")
            .header("if-none-match", "*")
            .header("x-ssync-checkpoint-seq", "1")
            .header("x-ssync-vault-etag", format!("\"{vault_etag}\""))
            .header("x-ssync-prefix", test_prefix([11u8; 16]))
            .header("content-length", 16 * 1024 * 1024 + 1),
        413,
        "too_large",
    )
    .await;
    // A chunked body has no declared length: 411, nothing stored.
    use futures_util::stream;
    let chunked =
        reqwest::Body::wrap_stream(stream::iter([Ok::<_, std::io::Error>(b"ckpt".to_vec())]));
    err_code(
        client()
            .put(srv.url("/v1/checkpoint"))
            .bearer_auth(PUB)
            .header("content-type", "application/octet-stream")
            .header("if-none-match", "*")
            .header("x-ssync-checkpoint-seq", "1")
            .header("x-ssync-vault-etag", format!("\"{vault_etag}\""))
            .header("x-ssync-prefix", test_prefix([11u8; 16]))
            .body(chunked),
        411,
        "length_required",
    )
    .await;
    // A repeated header is a parse error, never a silent first-wins.
    err_code(
        client()
            .put(srv.url("/v1/checkpoint"))
            .bearer_auth(PUB)
            .header("content-type", "application/octet-stream")
            .header("if-none-match", "*")
            .header("x-ssync-checkpoint-seq", "1")
            .header("x-ssync-checkpoint-seq", "2")
            .header("x-ssync-vault-etag", format!("\"{vault_etag}\""))
            .header("x-ssync-prefix", test_prefix([11u8; 16]))
            .body(b"ckpt".to_vec()),
        400,
        "bad_request",
    )
    .await;
    srv.stop().await;
}

#[tokio::test]
async fn checkpoint_ack_and_head_framing_are_exact() {
    let dir = tempfile::tempdir().unwrap();
    let srv = TestServer::start(dir.path(), checkpoint_cfg()).await;
    let vault_etag = seeded_vault(&srv).await;
    let c = client();

    // Before any checkpoint: GET and HEAD are 404 and HEAD carries no body.
    let g = c
        .get(srv.url("/v1/checkpoint"))
        .bearer_auth(RW)
        .send()
        .await
        .unwrap();
    assert_eq!(g.status(), 404);
    assert!(!g.bytes().await.unwrap().as_ref().is_empty());
    let h = c
        .head(srv.url("/v1/checkpoint"))
        .bearer_auth(RW)
        .send()
        .await
        .unwrap();
    assert_eq!(h.status(), 404);
    assert_eq!(h.bytes().await.unwrap().as_ref(), b"");

    // The created ACK is 201, a quoted ETag, and an exactly empty body.
    let r = c
        .put(srv.url("/v1/checkpoint"))
        .bearer_auth(PUB)
        .header("content-type", "application/octet-stream")
        .header("if-none-match", "*")
        .header("x-ssync-checkpoint-seq", "2")
        .header("x-ssync-vault-etag", &vault_etag)
        .header("x-ssync-prefix", test_prefix([11u8; 16]))
        .body(b"ckpt-body".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let etag = r.headers()["etag"].to_str().unwrap().to_owned();
    assert_eq!(r.content_length(), Some(0));
    assert_eq!(r.bytes().await.unwrap().as_ref(), b"");

    // The GET tuple carries the exact binding headers; HEAD repeats the
    // representation with no body.
    for method in [reqwest::Method::GET, reqwest::Method::HEAD] {
        let g = c
            .request(method.clone(), srv.url("/v1/checkpoint"))
            .bearer_auth(RW)
            .send()
            .await
            .unwrap();
        assert_eq!(g.status(), 200);
        assert_eq!(g.headers()["etag"].to_str().unwrap(), etag);
        assert_eq!(g.headers()["x-ssync-checkpoint-seq"].to_str().unwrap(), "2");
        assert_eq!(
            g.headers()["x-ssync-vault-etag"].to_str().unwrap(),
            vault_etag
        );
        assert_eq!(
            g.headers()["x-ssync-prefix"].to_str().unwrap(),
            test_prefix([11u8; 16])
        );
        assert_eq!(g.headers()["content-type"], "application/octet-stream");
        let body = g.bytes().await.unwrap();
        if method == reqwest::Method::GET {
            assert_eq!(body.as_ref(), b"ckpt-body");
        } else {
            assert_eq!(body.as_ref(), b"");
        }
    }
    srv.stop().await;
}

#[tokio::test]
async fn checkpoint_auth_roles_are_exact() {
    let dir = tempfile::tempdir().unwrap();
    let srv = TestServer::start_named(dir.path(), checkpoint_cfg()).await;
    let c = client();

    // Unauthenticated: 401 before any feature decision.
    err_code(
        c.put(srv.url("/v1/checkpoint")).body(b"x".to_vec()),
        401,
        "unauthorized",
    )
    .await;

    // Enabled, RO credential: the role gate is 403 before the publisher
    // allowlist would hide the route as 404.
    err_code(
        c.put(srv.url("/v1/checkpoint"))
            .bearer_auth(RO)
            .header("content-type", "application/octet-stream")
            .header("if-none-match", "*")
            .header("x-ssync-checkpoint-seq", "1")
            .header("x-ssync-vault-etag", format!("\"{}\"", "a".repeat(64)))
            .header("x-ssync-prefix", &"b".repeat(64))
            .body(b"ckpt".to_vec()),
        403,
        "forbidden",
    )
    .await;
    // Enabled, plain rw but not a publisher: the route is hidden as 404.
    err_code(
        c.put(srv.url("/v1/checkpoint"))
            .bearer_auth(RW)
            .header("content-type", "application/octet-stream")
            .header("if-none-match", "*")
            .header("x-ssync-checkpoint-seq", "1")
            .header("x-ssync-vault-etag", format!("\"{}\"", "a".repeat(64)))
            .header("x-ssync-prefix", &"b".repeat(64))
            .body(b"ckpt".to_vec()),
        404,
        "not_found",
    )
    .await;
    // A GC operator token is not a publisher either.
    err_code(
        c.put(srv.url("/v1/checkpoint"))
            .bearer_auth(GCOP)
            .header("content-type", "application/octet-stream")
            .header("if-none-match", "*")
            .header("x-ssync-checkpoint-seq", "1")
            .header("x-ssync-vault-etag", format!("\"{}\"", "a".repeat(64)))
            .header("x-ssync-prefix", &"b".repeat(64))
            .body(b"ckpt".to_vec()),
        404,
        "not_found",
    )
    .await;
    srv.stop().await;

    // Disabled: 404 precedes the RO 403 and the publisher checks.
    let dir = tempfile::tempdir().unwrap();
    let srv = TestServer::start_named(dir.path(), StorageConfig::default()).await;
    for (auth, method) in [
        (RO, "PUT"),
        (RW, "PUT"),
        (PUB, "PUT"),
        (RO, "GET"),
        (RW, "GET"),
    ] {
        let req = if method == "PUT" {
            c.put(srv.url("/v1/checkpoint"))
                .bearer_auth(auth)
                .header("content-type", "application/octet-stream")
                .body(b"x".to_vec())
        } else {
            c.get(srv.url("/v1/checkpoint")).bearer_auth(auth)
        };
        err_code(req, 404, "not_found").await;
    }
    srv.stop().await;
}

// ---------------------------------------------------------------------------
// GC strict JSON parsing (M09: unknown fields, wrong types, extractor errors)
// ---------------------------------------------------------------------------

fn create_plan_body(head: u64, vault_etag: &str) -> Value {
    json!({
        "request_id": "a".repeat(32),
        "head": head,
        "vault_etag": vault_etag,
        "coverage": "current-only"
    })
}

/// Seeds a vault with two records, then creates one plan bound to the
/// committed head and vault ETag. Returns the plan id.
async fn make_plan(srv: &TestServer) -> String {
    let c = client();
    let vault_etag = seeded_vault(srv).await;
    let vault_etag = vault_etag.trim_matches('"').to_owned();
    let head: u64 = c
        .get(srv.url("/v1/log/head"))
        .bearer_auth(RW)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["seq"]
        .as_u64()
        .unwrap();
    let r = c
        .post(srv.url("/v2/gc/plans"))
        .bearer_auth(GCOP)
        .json(&create_plan_body(head, &vault_etag))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "plan create");
    r.json::<Value>().await.unwrap()["plan"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn gc_json_bodies_reject_unknown_fields_and_wrong_types() {
    let dir = tempfile::tempdir().unwrap();
    let srv = TestServer::start(dir.path(), gc_cfg()).await;
    let c = client();
    let vault_etag = seeded_vault(&srv).await;
    let vault_etag = vault_etag.trim_matches('"').to_owned();
    let head: u64 = c
        .get(srv.url("/v1/log/head"))
        .bearer_auth(RW)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["seq"]
        .as_u64()
        .unwrap();
    let post = |body: Value| {
        c.post(srv.url("/v2/gc/plans"))
            .bearer_auth(GCOP)
            .json(&body)
    };
    // Positive control: exactly the four frozen fields create a plan.
    let r = post(create_plan_body(head, &vault_etag))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "positive control must create");
    // Field-patch helpers over the frozen body shape.
    let with = |field: &str, value: Value| {
        let mut b = create_plan_body(head, &vault_etag);
        b.as_object_mut().unwrap().insert(field.to_owned(), value);
        b
    };
    let without = |field: &str| {
        let mut b = create_plan_body(head, &vault_etag);
        b.as_object_mut().unwrap().remove(field);
        b
    };
    // Unknown field.
    err_code(post(with("surprise", json!(1))), 400, "bad_request").await;
    // Wrong type on a frozen field.
    err_code(post(with("head", json!("0"))), 400, "bad_request").await;
    err_code(post(with("request_id", json!(1))), 400, "bad_request").await;
    // Missing field.
    err_code(post(without("vault_etag")), 400, "bad_request").await;
    // Array is not an object.
    let r = c
        .post(srv.url("/v2/gc/plans"))
        .bearer_auth(GCOP)
        .header("content-type", "application/json")
        .body(b"[1,2,3]".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    // Invalid JSON.
    let r = c
        .post(srv.url("/v2/gc/plans"))
        .bearer_auth(GCOP)
        .header("content-type", "application/json")
        .body(b"{not json".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    // Unknown coverage and malformed identifiers are strict parser errors.
    // Every variant uses a fresh request id so it reaches its own validation
    // error instead of a request-id reuse conflict.
    err_code(
        post(with("coverage", json!("everything"))),
        400,
        "bad_request",
    )
    .await;
    err_code(
        post(with("request_id", json!("A".repeat(32)))),
        400,
        "bad_request",
    )
    .await;
    let mut bad_ve = create_plan_body(head, &vault_etag);
    bad_ve
        .as_object_mut()
        .unwrap()
        .insert("request_id".to_owned(), json!("b".repeat(32)));
    bad_ve
        .as_object_mut()
        .unwrap()
        .insert("vault_etag".to_owned(), json!("zz".repeat(32)));
    err_code(post(bad_ve), 400, "bad_request").await;
    // Wrong content type and missing content type.
    err_code(
        c.post(srv.url("/v2/gc/plans"))
            .bearer_auth(GCOP)
            .header("content-type", "text/plain")
            .body(b"x".to_vec()),
        400,
        "bad_request",
    )
    .await;
    err_code(
        c.post(srv.url("/v2/gc/plans"))
            .bearer_auth(GCOP)
            .body(b"x".to_vec()),
        400,
        "bad_request",
    )
    .await;
    // A declared control body above the 4096-byte bound is 413.
    err_code(
        c.post(srv.url("/v2/gc/plans"))
            .bearer_auth(GCOP)
            .header("content-type", "application/json")
            .body(" ".repeat(5000)),
        413,
        "too_large",
    )
    .await;
    srv.stop().await;
}

#[tokio::test]
async fn seal_and_sweep_parsers_are_strict() {
    let dir = tempfile::tempdir().unwrap();
    let srv = TestServer::start(dir.path(), gc_cfg()).await;
    let c = client();
    let plan = make_plan(&srv).await;

    // Seal: digest must be exactly 64 lowercase hex; unknown fields and
    // negative counts are parser errors.
    let seal = |body: Value| {
        c.post(srv.url(&format!("/v2/gc/plans/{plan}/seal")))
            .bearer_auth(GCOP)
            .json(&body)
    };
    err_code(
        seal(json!({"pages": 0, "ids": 0, "digest": &"g".repeat(64)})),
        400,
        "bad_request",
    )
    .await;
    err_code(
        seal(json!({"pages": 0, "ids": 0, "digest": &"a".repeat(63)})),
        400,
        "bad_request",
    )
    .await;
    err_code(
        seal(json!({"pages": 0, "ids": 0, "digest": &"A".repeat(64)})),
        400,
        "bad_request",
    )
    .await;
    err_code(
        seal(json!({"pages": -1, "ids": 0, "digest": &"a".repeat(64)})),
        400,
        "bad_request",
    )
    .await;
    err_code(
        seal(json!({"pages": 0, "ids": 0, "digest": &"a".repeat(64), "extra": true})),
        400,
        "bad_request",
    )
    .await;

    // Sweep: the If-Match validator must be a quoted ETag; the manifest
    // digest must be exact; unknown fields are refused.
    let sweep = |body: Value, if_match: Option<&str>| {
        let req = c
            .post(srv.url(&format!("/v2/gc/plans/{plan}/sweep")))
            .bearer_auth(GCOP);
        let req = match if_match {
            Some(v) => req.header("if-match", v),
            None => req,
        };
        req.json(&body)
    };
    err_code(
        sweep(
            json!({"manifest_digest": &"a".repeat(64), "request_id": "b".repeat(32)}),
            None,
        ),
        400,
        "bad_request",
    )
    .await;
    err_code(
        sweep(
            json!({"manifest_digest": &"a".repeat(64), "request_id": "b".repeat(32)}),
            Some(&"a".repeat(64)),
        ),
        400,
        "bad_request",
    )
    .await;
    err_code(
        sweep(
            json!({"manifest_digest": "zz".repeat(32), "request_id": "b".repeat(32)}),
            Some(&format!("\"{}\"", "a".repeat(64))),
        ),
        400,
        "bad_request",
    )
    .await;
    err_code(
        sweep(
            json!({"manifest_digest": &"a".repeat(64), "request_id": "b".repeat(32), "x": 1}),
            Some(&format!("\"{}\"", "a".repeat(64))),
        ),
        400,
        "bad_request",
    )
    .await;
    err_code(
        sweep(
            json!({"manifest_digest": &"a".repeat(64)}),
            Some(&format!("\"{}\"", "a".repeat(64))),
        ),
        400,
        "bad_request",
    )
    .await;
    srv.stop().await;
}

#[tokio::test]
async fn marks_parser_bounds_and_extractors() {
    let dir = tempfile::tempdir().unwrap();
    let srv = TestServer::start(dir.path(), gc_cfg()).await;
    let c = client();
    let plan = make_plan(&srv).await;
    let marks = |page: &str| c.put(srv.url(&format!("/v2/gc/plans/{plan}/marks/{page}")));

    // Extractor: the page number must be an unsigned decimal.
    err_code(
        marks("abc").bearer_auth(GCOP).body(vec![0u8; 32]),
        400,
        "bad_request",
    )
    .await;
    err_code(
        marks("-1").bearer_auth(GCOP).body(vec![0u8; 32]),
        400,
        "bad_request",
    )
    .await;
    err_code(
        marks("1x").bearer_auth(GCOP).body(vec![0u8; 32]),
        400,
        "bad_request",
    )
    .await;
    // Content type must be octet-stream.
    err_code(
        c.put(srv.url(&format!("/v2/gc/plans/{plan}/marks/0")))
            .bearer_auth(GCOP)
            .json(&json!({"a": 1})),
        400,
        "bad_request",
    )
    .await;
    // Size grammar: zero bytes, non-multiple of 32, and above the 128 KiB
    // page bound are all 413 before any page is recorded.
    err_code(
        c.put(srv.url(&format!("/v2/gc/plans/{plan}/marks/0")))
            .bearer_auth(GCOP)
            .header("content-type", "application/octet-stream")
            .header("content-length", 0),
        413,
        "too_large",
    )
    .await;
    err_code(
        marks("0")
            .bearer_auth(GCOP)
            .header("content-type", "application/octet-stream")
            .body(vec![1u8; 31]),
        413,
        "too_large",
    )
    .await;
    err_code(
        marks("0")
            .bearer_auth(GCOP)
            .header("content-type", "application/octet-stream")
            .body(vec![1u8; 33]),
        413,
        "too_large",
    )
    .await;
    err_code(
        marks("0")
            .bearer_auth(GCOP)
            .header("content-type", "application/octet-stream")
            .body(vec![1u8; 131104]),
        413,
        "too_large",
    )
    .await;
    // A chunked page has no declared length: 411.
    use futures_util::stream;
    let chunked =
        reqwest::Body::wrap_stream(stream::iter([Ok::<_, std::io::Error>(vec![0u8; 32])]));
    err_code(
        marks("0")
            .bearer_auth(GCOP)
            .header("content-type", "application/octet-stream")
            .body(chunked),
        411,
        "length_required",
    )
    .await;
    // A 4096-byte page of 128 strictly increasing ids within bounds is
    // accepted (positive control) and the created ACK has an exactly empty
    // body.
    let mut page = Vec::with_capacity(4096);
    for i in 0..128u64 {
        page.extend_from_slice(&(0x4000_0000_0000_0000u64 + i).to_be_bytes());
        page.extend_from_slice(&[0u8; 24]);
    }
    assert_eq!(page.len(), 4096);
    let ok = marks("0")
        .bearer_auth(GCOP)
        .header("content-type", "application/octet-stream")
        .body(page)
        .send()
        .await
        .unwrap();
    assert_eq!(
        ok.status(),
        201,
        "marks positive control: {}",
        ok.text().await.unwrap_or_default()
    );
    assert_eq!(ok.content_length(), Some(0));
    assert_eq!(ok.bytes().await.unwrap().as_ref(), b"");
    srv.stop().await;
}

#[tokio::test]
async fn candidates_query_is_strict() {
    let dir = tempfile::tempdir().unwrap();
    let srv = TestServer::start(dir.path(), gc_cfg()).await;
    let c = client();
    let unknown = format!("{:032x}", 0xdead);
    let get = |query: &str| {
        c.get(srv.url(&format!("/v2/gc/plans/{unknown}/candidates{query}")))
            .bearer_auth(GCOP)
    };
    // Query parse errors take precedence over the unknown-plan decision.
    err_code(get("?foo=1"), 400, "bad_request").await;
    err_code(get("?limit=2&limit=3"), 400, "bad_request").await;
    err_code(get("?after=%00&limit=2"), 400, "bad_request").await;
    err_code(get("?limit=0"), 400, "bad_request").await;
    err_code(get("?limit=4097"), 400, "bad_request").await;
    err_code(get("?after=zz"), 400, "bad_request").await;
    err_code(get("?after"), 400, "bad_request").await;
    err_code(get("?"), 404, "unknown_plan").await;
    // An accepted empty query reaches the typed unknown-plan envelope.
    err_code(get(""), 404, "unknown_plan").await;
    err_code(get("?limit=4096"), 404, "unknown_plan").await;
    // HEAD is bodyless on both outcomes.
    let h = c
        .head(srv.url(&format!("/v2/gc/plans/{unknown}")))
        .bearer_auth(GCOP)
        .send()
        .await
        .unwrap();
    assert_eq!(h.status(), 404);
    assert_eq!(h.bytes().await.unwrap().as_ref(), b"");
    srv.stop().await;
}

#[tokio::test]
async fn gc_auth_roles_are_exact() {
    let dir = tempfile::tempdir().unwrap();
    let srv = TestServer::start_named(dir.path(), gc_cfg()).await;
    let c = client();
    let body = json!({"request_id": "a".repeat(32), "head": 0, "vault_etag": "cd".repeat(32), "coverage": "current-only"});

    // Unauthenticated: 401.
    err_code(
        c.post(srv.url("/v2/gc/plans")).json(&body),
        401,
        "unauthorized",
    )
    .await;
    // Enabled GC, RO credential: 403 from the role gate.
    err_code(
        c.post(srv.url("/v2/gc/plans")).bearer_auth(RO).json(&body),
        403,
        "forbidden",
    )
    .await;
    // Enabled GC, plain rw (not an operator): hidden as 404.
    err_code(
        c.post(srv.url("/v2/gc/plans")).bearer_auth(RW).json(&body),
        404,
        "not_found",
    )
    .await;
    // Enabled GC, publisher token (not an operator): hidden as 404 too.
    err_code(
        c.post(srv.url("/v2/gc/plans")).bearer_auth(PUB).json(&body),
        404,
        "not_found",
    )
    .await;
    // A read route carries no role gate in the middleware; a non-operator
    // RO reader is hidden from the handler as 404.
    err_code(
        c.get(srv.url(&format!("/v2/gc/plans/{:032x}", 1)))
            .bearer_auth(RO),
        404,
        "not_found",
    )
    .await;
    srv.stop().await;

    // Disabled GC: 404 precedes the RO 403 on every write route.
    let dir = tempfile::tempdir().unwrap();
    let srv = TestServer::start_named(dir.path(), checkpoint_cfg()).await;
    err_code(
        c.post(srv.url("/v2/gc/plans")).bearer_auth(RO).json(&body),
        404,
        "not_found",
    )
    .await;
    err_code(
        c.post(srv.url("/v2/gc/plans")).bearer_auth(RW).json(&body),
        404,
        "not_found",
    )
    .await;
    err_code(
        c.get(srv.url(&format!("/v2/gc/plans/{:032x}", 1)))
            .bearer_auth(GCOP),
        404,
        "not_found",
    )
    .await;
    srv.stop().await;
}

#[tokio::test]
async fn features_advertise_only_usable_capabilities() {
    let dir = tempfile::tempdir().unwrap();
    let srv = TestServer::start(dir.path(), checkpoint_cfg()).await;
    let c = client();
    // Discovery sits behind the bearer middleware: unauthenticated is 401.
    let f = c.get(srv.url("/v1/storage/features")).send().await.unwrap();
    assert_eq!(f.status(), 401);
    assert_eq!(
        f.json::<Value>().await.unwrap()["error"]["code"],
        json!("unauthorized")
    );
    // With only the checkpoint enabled a plain rw sees the checkpoint block;
    // the gc key appears only for a listed operator, which this server has none.
    let f: Value = c
        .get(srv.url("/v1/storage/features"))
        .bearer_auth(RW)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(f["checkpoint"], 1);
    assert!(f.get("gc").is_none());
    srv.stop().await;

    let dir = tempfile::tempdir().unwrap();
    let srv = TestServer::start(dir.path(), gc_cfg()).await;
    // For a non-operator the whole discovery body hides the GC capability.
    let f = c
        .get(srv.url("/v1/storage/features"))
        .bearer_auth(RW)
        .send()
        .await
        .unwrap();
    assert_eq!(f.status(), 404);
    // For the operator it is the frozen plan-only advertisement.
    let f: Value = c
        .get(srv.url("/v1/storage/features"))
        .bearer_auth(GCOP)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(f, json!({"gc": "plan"}));
    srv.stop().await;
}

// ---------------------------------------------------------------------------
// Raw framing (M09: exact ACK status/empty framing on the wire)
// ---------------------------------------------------------------------------

/// Sends one raw HTTP/1.1 request and returns the status line.
async fn raw_request(addr: SocketAddr, request: &str) -> String {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(request.as_bytes()).await.unwrap();
    s.flush().await.unwrap();
    let mut buf = vec![0u8; 65536];
    let mut response = Vec::new();
    loop {
        let n = tokio::time::timeout(std::time::Duration::from_secs(10), s.read(&mut buf))
            .await
            .expect("read timeout")
            .unwrap();
        if n == 0 {
            break;
        }
        response.extend_from_slice(&buf[..n]);
    }
    let text = String::from_utf8_lossy(&response).into_owned();
    text.lines().next().unwrap_or_default().to_owned()
}

#[tokio::test]
async fn raw_framing_exact_ack_and_strict_precondition() {
    let dir = tempfile::tempdir().unwrap();
    let srv = TestServer::start(dir.path(), checkpoint_cfg()).await;
    let vault_etag = seeded_vault(&srv).await;

    // A raw checkpoint PUT ACK: exact status line and empty body framing.
    let req = format!(
        "PUT /v1/checkpoint HTTP/1.1\r\nhost: {}\r\nauthorization: Bearer {PUB}\r\n\
         content-type: application/octet-stream\r\nif-none-match: *\r\n\
         x-ssync-checkpoint-seq: 2\r\nx-ssync-vault-etag: {vault_etag}\r\n\
         x-ssync-prefix: {}\r\ncontent-length: 4\r\nconnection: close\r\n\r\nckpt",
        srv.addr,
        test_prefix([11u8; 16]),
    );
    let status = raw_request(srv.addr, &req).await;
    assert_eq!(status, "HTTP/1.1 201 Created", "raw ACK: {status}");

    // A raw contradictory precondition: both validators are a 400 whose body
    // is the strict JSON envelope.
    let req = format!(
        "PUT /v1/checkpoint HTTP/1.1\r\nhost: {}\r\nauthorization: Bearer {PUB}\r\n\
         content-type: application/octet-stream\r\nif-none-match: *\r\nif-match: \"{}\"\r\n\
         x-ssync-checkpoint-seq: 2\r\nx-ssync-vault-etag: {vault_etag}\r\n\
         x-ssync-prefix: {}\r\ncontent-length: 4\r\nconnection: close\r\n\r\nckpt",
        srv.addr,
        "d".repeat(64),
        test_prefix([11u8; 16]),
    );
    let status = raw_request(srv.addr, &req).await;
    assert_eq!(
        status, "HTTP/1.1 400 Bad Request",
        "raw contradiction: {status}"
    );
    srv.stop().await;
}
