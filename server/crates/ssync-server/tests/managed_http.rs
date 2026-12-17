//! Real route tests for the opt-in managed-only HTTP surface
//! (protocol §11): a managed-format store served by `Server::bind_managed`
//! over real TCP, driving the reservations, vault and roots modules.
//!
//! `managed_http_reclaim` is the required sweep evidence: the only
//! reclaim-eligible synthetic staging is a durable checked record carrying
//! the producer's explicit abort (a `released` record whose abort wall
//! clock is past the 14-day grace) plus a real staged block; unresolved
//! staging, retained bytes and live reservations are never sealed and
//! never touched; the receipt is a durable fact that replays byte-exactly
//! across retries and restarts.
//!
//! `managed_http_abort_retry_and_history` is the required M01 vault
//! evidence: an explicit producer abort frees the content id while keeping
//! the abandoned staged block for the reviewed sweep, a producer retry
//! appends the same content as a permanent history root in a new
//! generation, and the entry, its replay and the recorded request outcome
//! all survive a restart.
//!
//! `managed_retained_read_after_reclaim_and_restart` is the required
//! retained-read and replay evidence: committed bytes read byte-exact over
//! `GET /v2/managed/retained/{target}` and the full history replayed in
//! bounded pages, while staged (uncommitted) bytes stay unexposable; an
//! unrelated explicitly-aborted allocation is then reclaimed by the sealed
//! sweep and the process restarts, and the retained reads and the replay
//! are byte-identical afterwards.

#![forbid(unsafe_code)]

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use ssync_server::{Server, Tokens};
use tokio::{sync::oneshot, task::JoinHandle};

const TOKEN: &str = "_in-process-managed-test-token_0123456789_-abcdefghij";

struct ManagedServer {
    addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    task: JoinHandle<std::io::Result<()>>,
}

impl ManagedServer {
    async fn start(root: &Path) -> Self {
        let tokens = Tokens::new([TOKEN]).unwrap();
        Self::start_policy(root, tokens.into()).await
    }

    async fn start_policy(root: &Path, policy: ssync_server::Policy) -> Self {
        let (tx, rx) = oneshot::channel();
        let server = Server::bind_managed(root, "127.0.0.1:0".parse().unwrap(), policy, |_| Ok(()))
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

    async fn stop(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        self.task.await.unwrap().unwrap();
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .http1_only()
        .build()
        .unwrap()
}

#[tokio::test]
async fn managed_head_matches_get_status_without_body() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("managed-store");
    ssync_server::managed::init(&root).unwrap();
    let srv = ManagedServer::start(&root).await;
    let c = client();
    for path in [
        "/v2/managed/log/head",
        "/v2/managed/log/entries/1",
        "/v2/managed/pins",
    ] {
        let get = c
            .get(srv.url(path))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap();
        let head = c
            .head(srv.url(path))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(head.status(), get.status(), "{path}");
        assert!(head.bytes().await.unwrap().is_empty());
    }
    srv.stop().await;
}

// ---- synthetic durable fixtures, exactly as the strict ledger accepts ----

const DAY_MICROS: u64 = 24 * 60 * 60 * 1_000_000;
const MICRO: u64 = 1;
/// One microsecond of lease and grace: a crafted record observed
/// abandoned immediately after a server start (a restarted process grants
/// a fresh lease, but 2 microseconds of uptime pass it).
const ELAPSED_TERM: u64 = MICRO;

fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros() as u64
}

fn payload(len: usize, fill: u8) -> ([u8; 32], Vec<u8>) {
    let bytes = vec![fill; len];
    let target = *blake3::hash(&bytes).as_bytes();
    (target, bytes)
}

/// The reservation identity the module derives: BLAKE3 over the domain,
/// the content id and the sequence number.
fn derive_id(target: &[u8; 32], seq: u64) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"ssync/managed-reservation/1");
    h.update(target);
    h.update(&seq.to_be_bytes());
    *h.finalize().as_bytes()
}

/// Encode one canonical, checked record file (trailing BLAKE3 digest over
/// every preceding byte) exactly as the module's own encoder would: the
/// `ssync-reservation 2` grammar with the abort wall clock.
#[allow(clippy::too_many_arguments)] // one field per record line, in file order
fn encode_record(
    id: &[u8; 32],
    seq: u64,
    target: &[u8; 32],
    length: u64,
    generation: u64,
    state: &str,
    lease_term_micros: u64,
    grace_term_micros: u64,
    created_unix_micros: u64,
    admitted_unix_micros: u64,
    released_unix_micros: u64,
) -> Vec<u8> {
    let mut body = String::from("ssync-reservation 2\n");
    for (key, value) in [
        ("id", hex::encode(id)),
        ("seq", seq.to_string()),
        ("target", hex::encode(target)),
        ("length", length.to_string()),
        ("generation", generation.to_string()),
        ("state", state.to_owned()),
        ("lease_term_micros", lease_term_micros.to_string()),
        ("grace_term_micros", grace_term_micros.to_string()),
        ("created_unix_micros", created_unix_micros.to_string()),
        ("admitted_unix_micros", admitted_unix_micros.to_string()),
        ("released_unix_micros", released_unix_micros.to_string()),
    ] {
        body.push_str(key);
        body.push(' ');
        body.push_str(&value);
        body.push('\n');
    }
    let digest = blake3::hash(body.as_bytes());
    body.push_str("digest ");
    body.push_str(&hex::encode(digest.as_bytes()));
    body.push('\n');
    body.into_bytes()
}

/// Write a synthetic durable record with an `age_days` wall-clock age and
/// fully elapsed lease/grace terms, exactly as the strict parser accepts
/// it. A `released` record carries its abort wall clock at the same age
/// (so a 15-day-old released record is past the 14-day abort grace).
/// Returns the derived reservation id.
fn craft_record(
    root: &Path,
    seq: u64,
    target: &[u8; 32],
    length: u64,
    state: &str,
    generation: u64,
    age_days: u64,
) -> [u8; 32] {
    let id = derive_id(target, seq);
    let created = now_unix_micros().saturating_sub(age_days * DAY_MICROS);
    let admitted = if state == "admitted" {
        created + DAY_MICROS
    } else {
        0
    };
    let released = if state == "released" { created } else { 0 };
    let bytes = encode_record(
        &id,
        seq,
        target,
        length,
        generation,
        state,
        ELAPSED_TERM,
        ELAPSED_TERM,
        created,
        admitted,
        released,
    );
    let dir = root.join("reservations");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{}.rec", hex::encode(id))), bytes).unwrap();
    id
}

/// Leave a real staged block, exactly as the stage route publishes it.
fn craft_stage_block(root: &Path, id: &[u8; 32], bytes: &[u8]) -> PathBuf {
    let dir = root.join("staging");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{}.stage", hex::encode(id)));
    std::fs::write(&path, bytes).unwrap();
    path
}

/// Write a permanently retained entry, exactly as admission publishes it.
fn craft_retained(root: &Path, target: &[u8; 32], bytes: &[u8]) -> PathBuf {
    let hex_target = hex::encode(target);
    let shard = root.join("retained").join(&hex_target[..2]);
    std::fs::create_dir_all(&shard).unwrap();
    let path = shard.join(&hex_target[2..]);
    std::fs::write(&path, bytes).unwrap();
    path
}

fn retained_path(root: &Path, target: &[u8; 32]) -> PathBuf {
    let hex_target = hex::encode(target);
    root.join("retained")
        .join(&hex_target[..2])
        .join(&hex_target[2..])
}

fn record_path(root: &Path, id: &[u8; 32]) -> PathBuf {
    root.join("reservations")
        .join(format!("{}.rec", hex::encode(id)))
}

// ---- wire helpers ----

async fn post_json(
    c: &reqwest::Client,
    srv: &ManagedServer,
    path: &str,
    body: &Value,
) -> reqwest::Response {
    c.post(srv.url(path))
        .bearer_auth(TOKEN)
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap()
}

async fn reclaim(
    c: &reqwest::Client,
    srv: &ManagedServer,
    manifest_id: &str,
    request: &str,
) -> reqwest::Response {
    post_json(
        c,
        srv,
        &format!("/v2/managed/sweeps/{manifest_id}/reclaim"),
        &json!({"request_id": request}),
    )
    .await
}

async fn err_code(r: reqwest::Response, status: u16, code: &str) -> Value {
    let st = r.status();
    let url = r.url().clone();
    let text = r.text().await.unwrap_or_default();
    assert_eq!(st.as_u16(), status, "status for {url}: {text}");
    let body: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body["error"]["code"], json!(code), "body: {body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|m| !m.is_empty())
    );
    body
}

// ---------------------------------------------------------------------------
// The required sweep evidence over real routes.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn managed_sweep_unstaged_length_is_declared_not_allocated() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("managed-store");
    ssync_server::managed::init(&root).unwrap();
    let (target, _) = payload(65536, 0x55);
    let id = craft_record(&root, 1, &target, 65536, "released", 2, 15);
    let srv = ManagedServer::start(&root).await;
    let c = client();
    let manifest: Value = post_json(&c, &srv, "/v2/managed/sweeps", &json!({}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(manifest["entries"][0]["id"], hex::encode(id));
    assert_eq!(manifest["entries"][0]["length"], 65536);
    let request = "ab".repeat(32);
    let receipt = reclaim(&c, &srv, manifest["manifest"].as_str().unwrap(), &request).await;
    assert_eq!(receipt.status(), 201);
    let receipt: Value = receipt.json().await.unwrap();
    assert_eq!(receipt["entries"][0]["length"], 65536);
    srv.stop().await;
}

#[tokio::test]
async fn managed_http_reclaim() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("managed-store");
    ssync_server::managed::init(&root).unwrap();

    // The only reclaim-eligible fixture: a durable, checked record that
    // carries the producer's explicit abort, 15 days old (past the 14-day
    // abort grace), with a real staged block still in place.
    let (target_a, bytes_a) = payload(13, 0xa1);
    let id_a = craft_record(&root, 1, &target_a, 13, "released", 2, 15);
    let stage_a = craft_stage_block(&root, &id_a, &bytes_a);

    // An unresolved staged record, even 15 days old, is never eligible:
    // only the producer's explicit abort declares work abandoned.
    let (target_u, bytes_u) = payload(6, 0x3c);
    let id_u = craft_record(&root, 2, &target_u, 6, "staged", 1, 15);
    let stage_u = craft_stage_block(&root, &id_u, &bytes_u);

    // Aged and admitted forever: permanent retained bytes no sweep touches.
    let (target_c, bytes_c) = payload(7, 0xc3);
    let id_c = craft_record(&root, 3, &target_c, 7, "admitted", 3, 15);
    craft_retained(&root, &target_c, &bytes_c);

    let srv = ManagedServer::start(&root).await;
    let c = client();

    // Authorization precedes every storage decision: no bearer is 401.
    let r = c
        .post(srv.url("/v2/managed/sweeps"))
        .header("content-type", "application/json")
        .body(b"{}".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);

    // Seal: exactly the one explicitly-abandoned synthetic entry. The
    // unresolved staged record (even older) and the admitted record are
    // never eligible.
    let r = post_json(&c, &srv, "/v2/managed/sweeps", &json!({})).await;
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap_or_default());
    let manifest: Value = r.json().await.unwrap();
    let manifest_id = manifest["manifest"].as_str().unwrap().to_owned();
    assert_eq!(hex::decode(&manifest_id).unwrap().len(), 32);
    let entries = manifest["entries"].as_array().unwrap();
    assert_eq!(
        entries.len(),
        1,
        "only the explicitly-abandoned entry is sealed: {manifest}"
    );
    assert_eq!(entries[0]["id"], json!(hex::encode(id_a)));
    assert_eq!(entries[0]["generation"], json!(2));
    assert_eq!(entries[0]["state"], json!("released"));
    assert_eq!(entries[0]["length"], json!(13));

    // A live reservation made through the routes: young and actively
    // leased, so it must never appear in any seal.
    let (target_g, bytes_g) = payload(5, 0x77);
    let r = post_json(
        &c,
        &srv,
        "/v2/managed/reservations",
        &json!({"target": hex::encode(target_g), "length": 5}),
    )
    .await;
    assert_eq!(r.status(), 201);
    let summary: Value = r.json().await.unwrap();
    let id_g = summary["id"].as_str().unwrap().to_owned();
    let r = c
        .put(srv.url(&format!("/v2/managed/reservations/{id_g}/stage")))
        .bearer_auth(TOKEN)
        .header("content-type", "application/octet-stream")
        .header(
            "x-ssync-generation",
            summary["generation"].as_u64().unwrap().to_string(),
        )
        .body(bytes_g.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap_or_default());
    let stage_g = root.join("staging").join(format!("{id_g}.stage"));
    assert!(stage_g.exists());

    // Reclaim: the first execution of a request id is 201 with the receipt.
    let request = hex::encode([7u8; 32]);
    let r = reclaim(&c, &srv, &manifest_id, &request).await;
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap_or_default());
    let receipt: Value = r.json().await.unwrap();
    assert_eq!(receipt["manifest"], json!(manifest_id));
    assert_eq!(receipt["request"], json!(request));
    let receipt_entries = receipt["entries"].as_array().unwrap();
    assert_eq!(receipt_entries.len(), 1);
    assert_eq!(receipt_entries[0]["id"], json!(hex::encode(id_a)));
    assert_eq!(receipt_entries[0]["target"], json!(hex::encode(target_a)));
    assert_eq!(receipt_entries[0]["length"], json!(13));
    assert_eq!(receipt_entries[0]["generation"], json!(2));

    // The reclaim unlinks exactly the explicitly-abandoned staging block;
    // the record itself is terminal and unchanged (no transition runs at
    // reclaim time: it was already released at generation 2).
    assert!(!stage_a.exists(), "the staging block must be reclaimed");
    let rec_a = std::fs::read_to_string(record_path(&root, &id_a)).unwrap();
    assert!(rec_a.contains("state released\n"), "{rec_a}");
    assert!(rec_a.contains("generation 2\n"), "{rec_a}");
    assert!(rec_a.contains("released_unix_micros "), "{rec_a}");

    // The unresolved staged record (older than the aborted one!) keeps its
    // block and its staged record: only explicit aborts are reclaimed.
    assert!(stage_u.exists(), "unresolved staging must survive");
    let rec_u = std::fs::read_to_string(record_path(&root, &id_u)).unwrap();
    assert!(rec_u.contains("state staged\n"), "{rec_u}");
    assert_eq!(std::fs::read(&stage_u).unwrap(), bytes_u);

    // Retained bytes are byte-identical; the admitted record is untouched;
    // the live reservation keeps its staging block.
    assert_eq!(
        std::fs::read(retained_path(&root, &target_c)).unwrap(),
        bytes_c
    );
    let rec_c = std::fs::read_to_string(record_path(&root, &id_c)).unwrap();
    assert!(rec_c.contains("state admitted\n"), "{rec_c}");
    assert!(stage_g.exists());

    // Durable retry: the identical request replays the exact receipt.
    let r = reclaim(&c, &srv, &manifest_id, &request).await;
    assert_eq!(r.status(), 200);
    let replay: Value = r.json().await.unwrap();
    assert_eq!(replay, receipt, "the durable receipt replays exactly");
    assert!(!stage_a.exists());

    // A different request id against the committed receipt is refused.
    err_code(
        post_json(
            &c,
            &srv,
            &format!("/v2/managed/sweeps/{manifest_id}/reclaim"),
            &json!({"request_id": hex::encode([8u8; 32])}),
        )
        .await,
        409,
        "sweep_conflict",
    )
    .await;

    // Restart: a fresh process re-opens the store; the receipt is still a
    // durable fact and replays identically.
    srv.stop().await;
    let srv = ManagedServer::start(&root).await;
    let r = reclaim(&c, &srv, &manifest_id, &request).await;
    assert_eq!(r.status(), 200);
    let after_restart: Value = r.json().await.unwrap();
    assert_eq!(after_restart, receipt, "the receipt survives a restart");
    assert!(stage_g.exists());

    // Nothing is eligible anymore: the reclaimed entry is named by its
    // receipt, the unresolved staged record stays ineligible, the admitted
    // record stays excluded, and the young live reservation is protected
    // by its age. Every surviving staging block stays.
    let r = post_json(&c, &srv, "/v2/managed/sweeps", &json!({})).await;
    assert_eq!(r.status(), 200);
    let fresh: Value = r.json().await.unwrap();
    assert_eq!(
        fresh["entries"].as_array().unwrap().len(),
        0,
        "nothing may be eligible after the reclaim: {fresh}"
    );
    assert!(stage_g.exists());
    assert!(
        stage_u.exists(),
        "unresolved staging must survive a fresh seal"
    );
    assert_eq!(
        std::fs::read(retained_path(&root, &target_c)).unwrap(),
        bytes_c
    );
    srv.stop().await;
}

// ---------------------------------------------------------------------------
// The reservation lifecycle over real routes: reserve, stage, renew, admit.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn managed_http_reservation_lifecycle() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("managed-store");
    ssync_server::managed::init(&root).unwrap();
    let srv = ManagedServer::start(&root).await;
    let c = client();

    let (target, bytes) = payload(9, 0x11);
    let target_hex = hex::encode(target);

    // Reserve: 201 with the derived identity at generation 1.
    let r = post_json(
        &c,
        &srv,
        "/v2/managed/reservations",
        &json!({"target": target_hex, "length": 9}),
    )
    .await;
    assert_eq!(r.status(), 201);
    let summary: Value = r.json().await.unwrap();
    let id = summary["id"].as_str().unwrap().to_owned();
    assert_eq!(summary["state"], json!("reserved"));
    assert_eq!(summary["generation"], json!(1));
    assert_eq!(summary["target"], json!(target_hex));
    assert_eq!(summary["length"], json!(9));
    assert_eq!(summary["lease"]["state"], json!("active"));

    // Lost-reply replay: the same content id and length answers the live
    // reservation with 200, like an existing v1 blob.
    let r = post_json(
        &c,
        &srv,
        "/v2/managed/reservations",
        &json!({"target": target_hex, "length": 9}),
    )
    .await;
    assert_eq!(r.status(), 200);
    let replayed: Value = r.json().await.unwrap();
    assert_eq!(replayed["id"], json!(id));

    // A different length for the same content id is the conflict.
    err_code(
        post_json(
            &c,
            &srv,
            "/v2/managed/reservations",
            &json!({"target": target_hex, "length": 8}),
        )
        .await,
        409,
        "target_taken",
    )
    .await;

    // Strict grammar: the managed routes define no query parameters.
    err_code(
        c.get(srv.url(&format!("/v2/managed/reservations/{id}?x=1")))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap(),
        400,
        "bad_request",
    )
    .await;

    // Strict control grammar: unknown fields, wrong types, wrong content
    // type and malformed ids are 400 before any state changes.
    let r = c
        .post(srv.url("/v2/managed/reservations"))
        .bearer_auth(TOKEN)
        .header("content-type", "application/json")
        .body(json!({"target": target_hex, "length": 9, "extra": 1}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    err_code(
        c.post(srv.url("/v2/managed/reservations"))
            .bearer_auth(TOKEN)
            .header("content-type", "application/json")
            .body(json!({"target": target_hex, "length": "9"}).to_string())
            .send()
            .await
            .unwrap(),
        400,
        "bad_request",
    )
    .await;
    err_code(
        c.post(srv.url("/v2/managed/reservations"))
            .bearer_auth(TOKEN)
            .header("content-type", "text/plain")
            .body(b"{}".to_vec())
            .send()
            .await
            .unwrap(),
        400,
        "bad_request",
    )
    .await;
    err_code(
        c.get(srv.url("/v2/managed/reservations/zz"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap(),
        400,
        "bad_request",
    )
    .await;
    err_code(
        c.get(srv.url(&format!("/v2/managed/reservations/{}", "a".repeat(64))))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap(),
        404,
        "unknown_reservation",
    )
    .await;

    // Stage: the fencing token is a required header; caps are enforced
    // before the body is read.
    err_code(
        c.put(srv.url(&format!("/v2/managed/reservations/{id}/stage")))
            .bearer_auth(TOKEN)
            .header("content-type", "application/octet-stream")
            .body(bytes.clone())
            .send()
            .await
            .unwrap(),
        400,
        "bad_request",
    )
    .await;
    err_code(
        c.put(srv.url(&format!("/v2/managed/reservations/{id}/stage")))
            .bearer_auth(TOKEN)
            .header("content-type", "application/octet-stream")
            .header("x-ssync-generation", "1")
            .header("content-length", "0")
            .send()
            .await
            .unwrap(),
        413,
        "too_large",
    )
    .await;
    err_code(
        c.put(srv.url(&format!("/v2/managed/reservations/{id}/stage")))
            .bearer_auth(TOKEN)
            .header("content-type", "text/plain")
            .header("x-ssync-generation", "1")
            .body(bytes.clone())
            .send()
            .await
            .unwrap(),
        400,
        "bad_request",
    )
    .await;
    // A stale generation never reaches the bytes.
    err_code(
        c.put(srv.url(&format!("/v2/managed/reservations/{id}/stage")))
            .bearer_auth(TOKEN)
            .header("content-type", "application/octet-stream")
            .header("x-ssync-generation", "5")
            .body(bytes.clone())
            .send()
            .await
            .unwrap(),
        409,
        "generation_stale",
    )
    .await;
    // Wrong content: refused without any state change or staging block.
    let wrong = vec![0xff; 9];
    err_code(
        c.put(srv.url(&format!("/v2/managed/reservations/{id}/stage")))
            .bearer_auth(TOKEN)
            .header("content-type", "application/octet-stream")
            .header("x-ssync-generation", "1")
            .body(wrong)
            .send()
            .await
            .unwrap(),
        422,
        "hash_mismatch",
    )
    .await;
    err_code(
        c.put(srv.url(&format!("/v2/managed/reservations/{id}/stage")))
            .bearer_auth(TOKEN)
            .header("content-type", "application/octet-stream")
            .header("x-ssync-generation", "1")
            .body(bytes[..8].to_vec())
            .send()
            .await
            .unwrap(),
        409,
        "length_mismatch",
    )
    .await;
    assert_eq!(std::fs::read_dir(root.join("staging")).unwrap().count(), 0);

    // The correct staging: 201, staged at generation 2, block on disk.
    let r = c
        .put(srv.url(&format!("/v2/managed/reservations/{id}/stage")))
        .bearer_auth(TOKEN)
        .header("content-type", "application/octet-stream")
        .header("x-ssync-generation", "1")
        .body(bytes.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let staged: Value = r.json().await.unwrap();
    assert_eq!(staged["state"], json!("staged"));
    assert_eq!(staged["generation"], json!(2));
    let stage_path = root.join("staging").join(format!("{id}.stage"));
    assert!(stage_path.exists());

    // A replayed stage after a lost reply: the same bytes answer 200 with
    // the durable summary and stage nothing again.
    let r = c
        .put(srv.url(&format!("/v2/managed/reservations/{id}/stage")))
        .bearer_auth(TOKEN)
        .header("content-type", "application/octet-stream")
        .header("x-ssync-generation", "1")
        .body(bytes.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let replay: Value = r.json().await.unwrap();
    assert_eq!(replay, staged);

    // Renew: restarts the lease, bumps the generation; a stale generation
    // is refused and changes nothing.
    err_code(
        post_json(
            &c,
            &srv,
            &format!("/v2/managed/reservations/{id}/renew"),
            &json!({"generation": 1}),
        )
        .await,
        409,
        "generation_stale",
    )
    .await;
    let r = post_json(
        &c,
        &srv,
        &format!("/v2/managed/reservations/{id}/renew"),
        &json!({"generation": 2}),
    )
    .await;
    assert_eq!(r.status(), 200);
    let renewed: Value = r.json().await.unwrap();
    assert_eq!(renewed["generation"], json!(3));
    assert_eq!(renewed["lease"]["state"], json!("active"));

    // Admit: fenced by the generation; a stale one is the conflict.
    err_code(
        post_json(
            &c,
            &srv,
            &format!("/v2/managed/reservations/{id}/admit"),
            &json!({"generation": 1}),
        )
        .await,
        409,
        "generation_stale",
    )
    .await;
    let r = post_json(
        &c,
        &srv,
        &format!("/v2/managed/reservations/{id}/admit"),
        &json!({"generation": 3}),
    )
    .await;
    assert_eq!(r.status(), 201);
    let admission: Value = r.json().await.unwrap();
    assert_eq!(admission["id"], json!(id));
    assert_eq!(admission["target"], json!(target_hex));
    assert_eq!(admission["length"], json!(9));
    assert_eq!(admission["generation"], json!(4));
    // The bytes are permanently retained and the staging block is gone.
    assert_eq!(std::fs::read(retained_path(&root, &target)).unwrap(), bytes);
    assert!(!stage_path.exists());

    // A replayed admit regardless of generation answers the recorded
    // outcome and changes nothing.
    let r = post_json(
        &c,
        &srv,
        &format!("/v2/managed/reservations/{id}/admit"),
        &json!({"generation": 0}),
    )
    .await;
    assert_eq!(r.status(), 200);
    let replay: Value = r.json().await.unwrap();
    assert_eq!(replay, admission);

    // Terminal states are never renewed.
    err_code(
        post_json(
            &c,
            &srv,
            &format!("/v2/managed/reservations/{id}/renew"),
            &json!({"generation": 4}),
        )
        .await,
        409,
        "wrong_state",
    )
    .await;

    // The content id is taken forever: the same length replays the
    // admitted reservation (idempotent, like an existing v1 blob) and a
    // different length is the conflict.
    let r = post_json(
        &c,
        &srv,
        "/v2/managed/reservations",
        &json!({"target": target_hex, "length": 9}),
    )
    .await;
    assert_eq!(r.status(), 200);
    let again: Value = r.json().await.unwrap();
    assert_eq!(again["id"], json!(id));
    assert_eq!(again["state"], json!("admitted"));
    err_code(
        post_json(
            &c,
            &srv,
            "/v2/managed/reservations",
            &json!({"target": target_hex, "length": 8}),
        )
        .await,
        409,
        "target_taken",
    )
    .await;

    // Status reads the durable truth.
    let r = c
        .get(srv.url(&format!("/v2/managed/reservations/{id}")))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let status: Value = r.json().await.unwrap();
    assert_eq!(status["state"], json!("admitted"));
    assert_eq!(status["generation"], json!(4));

    // Sweep on an empty ledger: a seal with no eligible entries is a valid
    // empty manifest, and its reclaim produces an empty receipt that
    // replays exactly.
    let r = post_json(&c, &srv, "/v2/managed/sweeps", &json!({})).await;
    assert_eq!(r.status(), 200);
    let manifest: Value = r.json().await.unwrap();
    assert_eq!(manifest["entries"].as_array().unwrap().len(), 0);
    let empty_manifest = manifest["manifest"].as_str().unwrap().to_owned();
    let r = post_json(
        &c,
        &srv,
        &format!("/v2/managed/sweeps/{empty_manifest}/reclaim"),
        &json!({"request_id": hex::encode([3u8; 32])}),
    )
    .await;
    assert_eq!(r.status(), 201);
    let empty_receipt: Value = r.json().await.unwrap();
    assert_eq!(empty_receipt["entries"].as_array().unwrap().len(), 0);
    let r = post_json(
        &c,
        &srv,
        &format!("/v2/managed/sweeps/{empty_manifest}/reclaim"),
        &json!({"request_id": hex::encode([3u8; 32])}),
    )
    .await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap(), empty_receipt);
    // A manifest id nothing sealed under is the unknown-sweep envelope.
    err_code(
        post_json(
            &c,
            &srv,
            &format!("/v2/managed/sweeps/{}/reclaim", "ff".repeat(32)),
            &json!({"request_id": hex::encode([3u8; 32])}),
        )
        .await,
        404,
        "unknown_sweep",
    )
    .await;

    srv.stop().await;
}

// ---------------------------------------------------------------------------
// Managed-only binding and role decisions.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn managed_bind_is_managed_only_and_roles_are_exact() {
    let parent = tempfile::tempdir().unwrap();

    // A plain directory and a legacy v1-shaped directory are never bound.
    let plain = parent.path().join("plain");
    std::fs::create_dir(&plain).unwrap();
    let err = Server::bind_managed(
        &plain,
        "127.0.0.1:0".parse().unwrap(),
        Tokens::new([TOKEN]).unwrap().into(),
        |_| Ok(()),
    )
    .await
    .err()
    .expect("a plain directory is not a managed store");
    assert!(
        format!("{err:#}").contains("managed reservations require a managed store"),
        "{err:#}"
    );

    let legacy = parent.path().join("legacy");
    std::fs::create_dir(&legacy).unwrap();
    std::fs::write(legacy.join("journal"), b"v1 journal bytes").unwrap();
    std::fs::write(legacy.join("LOCK"), b"ssync-data 1\n").unwrap();
    std::fs::create_dir(legacy.join("blobs")).unwrap();
    let before = std::fs::read(legacy.join("journal")).unwrap();
    let err = Server::bind_managed(
        &legacy,
        "127.0.0.1:0".parse().unwrap(),
        Tokens::new([TOKEN]).unwrap().into(),
        |_| Ok(()),
    )
    .await
    .err()
    .expect("a v1 vault is never served as a managed store");
    assert!(
        format!("{err:#}").contains("managed reservations require a managed store"),
        "{err:#}"
    );
    assert_eq!(std::fs::read(legacy.join("journal")).unwrap(), before);
    assert!(
        !legacy.join("reservations").exists(),
        "nothing was created in the refused directory"
    );

    // On a real managed store, roles follow the shared bearer model:
    // writes are rw-only and reads are open to every valid credential.
    let root = parent.path().join("managed-store");
    ssync_server::managed::init(&root).unwrap();
    let ro_file = parent.path().join("tokens");
    const RO: &str = "ro-token-bbbbbbbbbbbbbbbbbbbbbbbbbb";
    std::fs::write(
        &ro_file,
        format!("ssync-named-tokens 1\nrevision 1\nstore rw {TOKEN}\nreader ro {RO}\n"),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&ro_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let policy = ssync_server::Policy::Named(ssync_server::NamedPolicy::load(&ro_file).unwrap());
    let srv = ManagedServer::start_policy(&root, policy).await;
    let c = client();

    // Unknown bearer: 401.
    err_code(
        c.post(srv.url("/v2/managed/sweeps"))
            .bearer_auth("not-a-token-aaaaaaaaaaaaaaaaaaaa")
            .header("content-type", "application/json")
            .body(b"{}".to_vec())
            .send()
            .await
            .unwrap(),
        401,
        "unauthorized",
    )
    .await;
    // A named read-only credential may read a reservation status (404 for
    // an unknown one proves the route decision, not the credential).
    err_code(
        c.get(srv.url(&format!("/v2/managed/reservations/{}", "a".repeat(64))))
            .bearer_auth(RO)
            .send()
            .await
            .unwrap(),
        404,
        "unknown_reservation",
    )
    .await;
    // ...but never call a write route: 403 decided before the body.
    err_code(
        c.post(srv.url("/v2/managed/sweeps"))
            .bearer_auth(RO)
            .header("content-type", "application/json")
            .body(b"{}".to_vec())
            .send()
            .await
            .unwrap(),
        403,
        "forbidden",
    )
    .await;
    err_code(
        c.post(srv.url("/v2/managed/reservations"))
            .bearer_auth(RO)
            .header("content-type", "application/json")
            .body(json!({"target": "a".repeat(64), "length": 1}).to_string())
            .send()
            .await
            .unwrap(),
        403,
        "forbidden",
    )
    .await;

    // Health stays unauthenticated and byte-exact.
    let r = c.get(srv.url("/v1/health")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"status":"ok","protocol":1})
    );

    srv.stop().await;
}

// ---------------------------------------------------------------------------
// M01: explicit producer abort, producer retry, and the managed sync vault
// history surface over real routes.
// ---------------------------------------------------------------------------

/// An append's wire shape: the request id, the reservation id and the
/// caller's generation travel as `x-ssync-*` headers; the frame is the
/// octet-stream body.
async fn append(
    c: &reqwest::Client,
    srv: &ManagedServer,
    request: &str,
    reservation: &str,
    generation: u64,
    frame: &[u8],
) -> reqwest::Response {
    c.post(srv.url("/v2/managed/log"))
        .bearer_auth(TOKEN)
        .header("content-type", "application/octet-stream")
        .header("x-ssync-request", request)
        .header("x-ssync-reservation", reservation)
        .header("x-ssync-generation", generation.to_string())
        .body(frame.to_vec())
        .send()
        .await
        .unwrap()
}

/// Reserve and stage one content through the routes; returns (id hex,
/// current generation).
async fn reserve_and_stage(
    c: &reqwest::Client,
    srv: &ManagedServer,
    bytes: &[u8],
) -> (String, u64) {
    let target = *blake3::hash(bytes).as_bytes();
    let r = post_json(
        c,
        srv,
        "/v2/managed/reservations",
        &json!({"target": hex::encode(target), "length": bytes.len()}),
    )
    .await;
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap_or_default());
    let created: Value = r.json().await.unwrap();
    let id = created["id"].as_str().unwrap().to_owned();
    let generation = created["generation"].as_u64().unwrap();
    let r = c
        .put(srv.url(&format!("/v2/managed/reservations/{id}/stage")))
        .bearer_auth(TOKEN)
        .header("content-type", "application/octet-stream")
        .header("x-ssync-generation", generation.to_string())
        .body(bytes.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap_or_default());
    let staged: Value = r.json().await.unwrap();
    (id, staged["generation"].as_u64().unwrap())
}

#[tokio::test]
async fn managed_http_abort_retry_and_history() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("managed-store");
    ssync_server::managed::init(&root).unwrap();
    let srv = ManagedServer::start(&root).await;
    let c = client();

    // The first attempt stages content and then aborts explicitly.
    let bytes = vec![0xb0u8; 21];
    let (id1, gen1) = reserve_and_stage(&c, &srv, &bytes).await;
    let stage1 = root.join("staging").join(format!("{id1}.stage"));
    assert!(stage1.exists());

    // Abort is fenced by the generation and answers the released summary.
    err_code(
        post_json(
            &c,
            &srv,
            &format!("/v2/managed/reservations/{id1}/abort"),
            &json!({"generation": gen1 - 1}),
        )
        .await,
        409,
        "generation_stale",
    )
    .await;
    let r = post_json(
        &c,
        &srv,
        &format!("/v2/managed/reservations/{id1}/abort"),
        &json!({"generation": gen1}),
    )
    .await;
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap_or_default());
    let aborted: Value = r.json().await.unwrap();
    assert_eq!(aborted["state"], json!("released"));
    assert_eq!(aborted["generation"], json!(gen1 + 1));

    // The explicit abort keeps the staged block in place for the reviewed
    // sweep, and a lost abort reply replays the recorded summary at any
    // generation.
    assert!(
        stage1.exists(),
        "the abandoned block must survive the abort"
    );
    let r = post_json(
        &c,
        &srv,
        &format!("/v2/managed/reservations/{id1}/abort"),
        &json!({"generation": 0}),
    )
    .await;
    assert_eq!(r.status(), 200);
    let replay: Value = r.json().await.unwrap();
    assert_eq!(replay, aborted);
    assert!(stage1.exists());
    // An unknown reservation is the unknown envelope.
    err_code(
        post_json(
            &c,
            &srv,
            &format!("/v2/managed/reservations/{}/abort", "9".repeat(64)),
            &json!({"generation": 1}),
        )
        .await,
        404,
        "unknown_reservation",
    )
    .await;

    // The freed content id is reservable again: the producer retry.
    let (id2, gen2) = reserve_and_stage(&c, &srv, &bytes).await;
    assert_ne!(id2, id1, "a fresh reservation identity per sequence");
    let r = c
        .get(srv.url(&format!("/v2/managed/reservations/{id2}")))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.json::<Value>().await.unwrap()["seq"], json!(2));

    // The retry appends the content as a permanent history root. The
    // append is the commit point: the content is retained, the staging
    // block is gone and the reservation is admitted.
    let frame = b"retry op: commit this application frame";
    let request = hex::encode([4u8; 32]);
    let r = append(&c, &srv, &request, &id2, gen2, frame).await;
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap_or_default());
    let reply: Value = r.json().await.unwrap();
    assert_eq!(reply["created"], json!(true));
    let entry = &reply["entry"];
    assert_eq!(entry["seq"], json!(1));
    assert_eq!(entry["request"], json!(request));
    assert_eq!(entry["reservation"], json!(id2));
    assert_eq!(
        entry["target"],
        json!(hex::encode(*blake3::hash(&bytes).as_bytes()))
    );
    assert_eq!(entry["length"], json!(bytes.len()));
    assert_eq!(entry["generation"], json!(gen2 + 1));
    assert_eq!(entry["frame_len"], json!(frame.len()));
    let admission = &reply["admission"];
    assert_eq!(admission["id"], json!(id2));
    assert_eq!(admission["generation"], json!(gen2 + 1));
    let retained_target = *blake3::hash(&bytes).as_bytes();
    let retained = retained_path(&root, &retained_target);
    assert_eq!(std::fs::read(&retained).unwrap(), bytes);
    assert!(!root.join("staging").join(format!("{id2}.stage")).exists());

    // The lost-reply replay: the identical append answers the recorded
    // outcome with 200 and appends nothing.
    let r = append(&c, &srv, &request, &id2, 0, frame).await;
    assert_eq!(r.status(), 200);
    let replayed: Value = r.json().await.unwrap();
    assert_eq!(replayed["created"], json!(false));
    assert_eq!(replayed["entry"], json!(entry));
    let r = c
        .get(srv.url("/v2/managed/log/head"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"head": 1}));

    // Conflicts: the same request id with different bytes or a different
    // reservation is refused without appending.
    err_code(
        append(&c, &srv, &request, &id2, 0, b"different bytes").await,
        409,
        "request_conflict",
    )
    .await;
    let (id3, _gen3) = reserve_and_stage(&c, &srv, &[0x5eu8; 4]).await;
    err_code(
        append(&c, &srv, &request, &id3, 2, frame).await,
        409,
        "request_conflict",
    )
    .await;
    // A stale generation on a fresh request is the fencing conflict, and
    // an unknown reservation is the unknown envelope.
    err_code(
        append(&c, &srv, &hex::encode([5u8; 32]), &id3, 1, frame).await,
        409,
        "generation_stale",
    )
    .await;
    err_code(
        append(&c, &srv, &hex::encode([6u8; 32]), &"8".repeat(64), 1, frame).await,
        404,
        "unknown_reservation",
    )
    .await;
    // Framing: the empty frame and the oversized frame are refused before
    // any state changes; the missing headers are 400.
    // An empty body never carries a Content-Length on the wire, so the
    // length gate answers before the module's own empty-frame refusal.
    err_code(
        append(&c, &srv, &hex::encode([7u8; 32]), &id3, 2, b"").await,
        411,
        "length_required",
    )
    .await;
    err_code(
        append(
            &c,
            &srv,
            &hex::encode([7u8; 32]),
            &id3,
            2,
            &vec![0u8; 1024 * 1024 + 1],
        )
        .await,
        413,
        "too_large",
    )
    .await;
    let r = c
        .post(srv.url("/v2/managed/log"))
        .bearer_auth(TOKEN)
        .header("content-type", "application/octet-stream")
        .header("x-ssync-generation", "2")
        .body(b"no request id".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let r = c
        .post(srv.url("/v2/managed/log"))
        .bearer_auth(TOKEN)
        .header("content-type", "application/json")
        .header("x-ssync-request", &hex::encode([7u8; 32]))
        .header("x-ssync-reservation", &id3)
        .header("x-ssync-generation", "2")
        .body(b"{}".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(
        c.get(srv.url("/v2/managed/log/head"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap(),
        json!({"head": 1})
    );

    // Entry reads: the metadata headers carry the header and the exact
    // frame is the body.
    let r = c
        .get(srv.url("/v2/managed/log/entries/1"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.headers().get("x-ssync-seq").unwrap().to_str().unwrap(),
        "1",
        "entry metadata headers"
    );
    assert_eq!(
        r.headers()
            .get("x-ssync-request")
            .unwrap()
            .to_str()
            .unwrap(),
        request
    );
    assert_eq!(
        r.headers()
            .get("x-ssync-reservation")
            .unwrap()
            .to_str()
            .unwrap(),
        id2
    );
    assert_eq!(
        r.headers()
            .get("x-ssync-generation")
            .unwrap()
            .to_str()
            .unwrap(),
        "3"
    );
    assert_eq!(
        r.bytes().await.unwrap().as_ref(),
        frame,
        "the exact committed frame bytes"
    );
    // Unknown and malformed sequences are the unknown envelope.
    err_code(
        c.get(srv.url("/v2/managed/log/entries/2"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap(),
        404,
        "unknown_entry",
    )
    .await;
    err_code(
        c.get(srv.url("/v2/managed/log/entries/0"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap(),
        404,
        "unknown_entry",
    )
    .await;
    err_code(
        c.get(srv.url("/v2/managed/log/entries/-1"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap(),
        404,
        "unknown_entry",
    )
    .await;
    err_code(
        c.get(srv.url("/v2/managed/log/entries/notaseq"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap(),
        404,
        "unknown_entry",
    )
    .await;

    // The lost-reply lookup by request id answers the recorded entry
    // without resending the frame.
    let r = c
        .get(srv.url(&format!("/v2/managed/log/requests/{request}")))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let lookup: Value = r.json().await.unwrap();
    assert_eq!(lookup, json!(entry));
    err_code(
        c.get(srv.url(&format!(
            "/v2/managed/log/requests/{}",
            hex::encode([9u8; 32])
        )))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap(),
        404,
        "unknown_request",
    )
    .await;
    err_code(
        c.get(srv.url("/v2/managed/log/requests/zz"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap(),
        404,
        "unknown_request",
    )
    .await;

    // Restart: the old aborted block is still staged for the reviewed
    // sweep; the history entry, its frame and the recorded request
    // outcome all survive; the retry replay still answers 200.
    srv.stop().await;
    let srv = ManagedServer::start(&root).await;
    assert!(stage1.exists(), "the abandoned block survives the restart");
    let r = c
        .get(srv.url("/v2/managed/log/entries/1"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.headers()
            .get("x-ssync-request")
            .unwrap()
            .to_str()
            .unwrap(),
        request
    );
    assert_eq!(r.bytes().await.unwrap().as_ref(), frame);
    let r = append(&c, &srv, &request, &id2, 0, frame).await;
    assert_eq!(r.status(), 200);
    let after: Value = r.json().await.unwrap();
    assert_eq!(after["created"], json!(false));
    assert_eq!(after["entry"], json!(entry));
    let r = c
        .get(srv.url("/v2/managed/log/head"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"head": 1}));
    // The retained history root verifies after the restart.
    assert_eq!(std::fs::read(&retained).unwrap(), bytes);
    srv.stop().await;
}

// ---------------------------------------------------------------------------
// The retained-byte read and paginated replay over real routes: committed
// bytes only, before and after the reclaim of an unrelated aborted
// allocation and a process restart.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn managed_retained_read_after_reclaim_and_restart() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("managed-store");
    ssync_server::managed::init(&root).unwrap();

    // The unrelated aborted allocation, disposable synthetic data: a
    // durable, checked record carrying the producer's explicit abort
    // (released, 15 days old — past the 14-day grace) plus a real staged
    // block. It shares nothing with the committed history under test.
    let (target_x, bytes_x) = payload(11, 0xe1);
    let id_x = craft_record(&root, 1, &target_x, 11, "released", 2, 15);
    let stage_x = craft_stage_block(&root, &id_x, &bytes_x);

    let srv = ManagedServer::start(&root).await;
    let c = client();

    // Two committed appends: the retained bytes and the replay history
    // under test. The append is the commit point that publishes both.
    let bytes_a = vec![0xa5u8; 4096];
    let target_a = hex::encode(*blake3::hash(&bytes_a).as_bytes());
    let (id_a, gen_a) = reserve_and_stage(&c, &srv, &bytes_a).await;
    let frame_a = b"history op one";
    let r = append(&c, &srv, &hex::encode([1u8; 32]), &id_a, gen_a, frame_a).await;
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap_or_default());
    let entry_a: Value = r.json().await.unwrap();
    assert_eq!(entry_a["created"], json!(true));
    let bytes_b = vec![0xb6u8; 9];
    let target_b = hex::encode(*blake3::hash(&bytes_b).as_bytes());
    let (id_b, gen_b) = reserve_and_stage(&c, &srv, &bytes_b).await;
    let frame_b = b"history op two";
    let r = append(&c, &srv, &hex::encode([2u8; 32]), &id_b, gen_b, frame_b).await;
    assert_eq!(r.status(), 201);

    // A staged-but-never-committed reservation: its bytes exist only
    // under staging/ and no route may ever serve them.
    let bytes_c = vec![0xc7u8; 6];
    let target_c = hex::encode(*blake3::hash(&bytes_c).as_bytes());
    let (id_c, _gen_c) = reserve_and_stage(&c, &srv, &bytes_c).await;
    let stage_c = root.join("staging").join(format!("{id_c}.stage"));
    assert!(stage_c.exists());

    // The retained read is authenticated: no bearer is 401, decided
    // before any storage decision.
    let r = c
        .get(srv.url(&format!("/v2/managed/retained/{target_a}")))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);

    // The committed bytes read back byte-exact, bounded by their own
    // entry: exact octet-stream length and the content id as the ETag.
    let read = |srv: &ManagedServer, target: &str| {
        let url = srv.url(&format!("/v2/managed/retained/{target}"));
        let c = client();
        async move { c.get(url).bearer_auth(TOKEN).send().await.unwrap() }
    };
    let r = read(&srv, &target_a).await;
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.headers().get("content-type").unwrap().to_str().unwrap(),
        "application/octet-stream"
    );
    assert_eq!(
        r.headers().get("content-length").unwrap().to_str().unwrap(),
        bytes_a.len().to_string()
    );
    assert_eq!(
        r.headers().get("etag").unwrap().to_str().unwrap(),
        format!("\"{target_a}\"")
    );
    assert_eq!(r.bytes().await.unwrap().as_ref(), &bytes_a[..]);
    let r = read(&srv, &target_b).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.bytes().await.unwrap().as_ref(), &bytes_b[..]);

    // Staged, uncommitted bytes are never exposed: the staged-only
    // reservation, the aborted-and-reclaimed content id and an unknown
    // id are all the same unknown-object envelope; a malformed id is a
    // 400; the strict grammar has no query parameters.
    err_code(read(&srv, &target_c).await, 404, "unknown_object").await;
    err_code(
        read(&srv, &hex::encode(target_x)).await,
        404,
        "unknown_object",
    )
    .await;
    err_code(
        read(&srv, &hex::encode([0xf5u8; 32])).await,
        404,
        "unknown_object",
    )
    .await;
    err_code(read(&srv, "zz").await, 400, "bad_request").await;
    err_code(
        c.get(srv.url(&format!("/v2/managed/retained/{target_a}?x=1")))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap(),
        400,
        "bad_request",
    )
    .await;

    // The paginated replay: the full committed history from 0, exactly
    // the two committed entries with their exact frames; nothing staged,
    // aborted or reclaimed ever appears.
    let page = |srv: &ManagedServer, after: &str| {
        let url = srv.url(&format!("/v2/managed/log/page/{after}"));
        let c = client();
        async move { c.get(url).bearer_auth(TOKEN).send().await.unwrap() }
    };
    let r = page(&srv, "0").await;
    assert_eq!(r.status(), 200);
    let page0: Value = r.json().await.unwrap();
    assert_eq!(page0["head"], json!(2));
    let entries = page0["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{page0}");
    assert_eq!(entries[0]["seq"], json!(1));
    assert_eq!(entries[0]["target"], json!(target_a));
    assert_eq!(entries[0]["frame"], json!(hex::encode(frame_a)));
    assert_eq!(entries[1]["seq"], json!(2));
    assert_eq!(entries[1]["target"], json!(target_b));
    assert_eq!(entries[1]["frame"], json!(hex::encode(frame_b)));
    // Paging resumes exactly at the cursor and catching up is an empty
    // page, not an error.
    let r = page(&srv, "1").await;
    assert_eq!(r.status(), 200);
    let page1: Value = r.json().await.unwrap();
    assert_eq!(page1["head"], json!(2));
    assert_eq!(page1["entries"], json!([entries[1].clone()]));
    let r = page(&srv, "2").await;
    assert_eq!(r.status(), 200);
    let page2: Value = r.json().await.unwrap();
    assert_eq!(page2, json!({"head": 2, "entries": []}));
    // A malformed cursor is a client error; a cursor past the head is
    // simply caught up.
    err_code(page(&srv, "-1").await, 400, "bad_request").await;
    err_code(page(&srv, "nope").await, 400, "bad_request").await;
    err_code(
        page(&srv, "000000000000000000000").await,
        400,
        "bad_request",
    )
    .await;
    let r = page(&srv, "999").await;
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"head": 2, "entries": []})
    );

    // Reclaim the unrelated aborted allocation: seal answers exactly the
    // one explicitly-abandoned synthetic entry; the committed history and
    // the staged-only reservation are never eligible.
    let r = post_json(&c, &srv, "/v2/managed/sweeps", &json!({})).await;
    assert_eq!(r.status(), 200);
    let manifest: Value = r.json().await.unwrap();
    let manifest_entries = manifest["entries"].as_array().unwrap();
    assert_eq!(manifest_entries.len(), 1, "{manifest}");
    assert_eq!(manifest_entries[0]["id"], json!(hex::encode(id_x)));
    let manifest_id = manifest["manifest"].as_str().unwrap().to_owned();
    let r = reclaim(&c, &srv, &manifest_id, &hex::encode([0x2au8; 32])).await;
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap_or_default());
    assert!(!stage_x.exists(), "the aborted staging block is reclaimed");
    assert!(stage_c.exists(), "unresolved staging is never reclaimed");

    // The reclaim touched no committed byte: the retained reads stay
    // byte-exact and the replay stays identical.
    let r = read(&srv, &target_a).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.bytes().await.unwrap().as_ref(), &bytes_a[..]);
    let r = read(&srv, &target_b).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.bytes().await.unwrap().as_ref(), &bytes_b[..]);
    let r = page(&srv, "0").await;
    assert_eq!(r.status(), 200);
    let after_reclaim: Value = r.json().await.unwrap();
    assert_eq!(
        after_reclaim, page0,
        "the replay is untouched by the reclaim"
    );

    // Process restart: a fresh server re-opens the store.
    srv.stop().await;
    let srv = ManagedServer::start(&root).await;

    // The retained bytes survive the restart byte-exact.
    let r = read(&srv, &target_a).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.bytes().await.unwrap().as_ref(), &bytes_a[..]);
    let r = read(&srv, &target_b).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.bytes().await.unwrap().as_ref(), &bytes_b[..]);

    // Staged bytes stay unexposed after the restart; the reclaimed abort
    // never becomes readable.
    err_code(read(&srv, &target_c).await, 404, "unknown_object").await;
    err_code(
        read(&srv, &hex::encode(target_x)).await,
        404,
        "unknown_object",
    )
    .await;
    assert!(stage_c.exists(), "unresolved staging survives the restart");

    // The full replay is identical after the restart: same head, same
    // entries, same exact frames.
    let r = page(&srv, "0").await;
    assert_eq!(r.status(), 200);
    let after_restart: Value = r.json().await.unwrap();
    assert_eq!(after_restart, page0, "the replay survives the restart");
    let r = page(&srv, "2").await;
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"head": 2, "entries": []})
    );

    srv.stop().await;
}

#[tokio::test]
async fn managed_http_pins_and_restores() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("managed-store");
    ssync_server::managed::init(&root).unwrap();
    let srv = ManagedServer::start(&root).await;
    let c = client();

    // Two retained history roots via appends.
    let bytes1 = vec![0xd1u8; 9];
    let (id1, gen1) = reserve_and_stage(&c, &srv, &bytes1).await;
    let target1 = hex::encode(*blake3::hash(&bytes1).as_bytes());
    let r = append(&c, &srv, &hex::encode([1u8; 32]), &id1, gen1, b"frame-1").await;
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap_or_default());
    let bytes2 = vec![0xd2u8; 9];
    let (id2, gen2) = reserve_and_stage(&c, &srv, &bytes2).await;
    let target2 = hex::encode(*blake3::hash(&bytes2).as_bytes());
    let r = append(&c, &srv, &hex::encode([2u8; 32]), &id2, gen2, b"frame-2").await;
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap_or_default());

    // Pin: strict label grammar, existing history only.
    err_code(
        c.put(srv.url("/v2/managed/pins/.hidden"))
            .bearer_auth(TOKEN)
            .header("content-type", "application/json")
            .body(json!({"target": target1}).to_string())
            .send()
            .await
            .unwrap(),
        400,
        "bad_request",
    )
    .await;
    // A slash can never be a label: the route itself does not match a
    // multi-segment path, so the request is a plain 404.
    let r = c
        .put(srv.url("/v2/managed/pins/with/slash"))
        .bearer_auth(TOKEN)
        .header("content-type", "application/json")
        .body(json!({"target": target1}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    err_code(
        c.put(srv.url("/v2/managed/pins/absent"))
            .bearer_auth(TOKEN)
            .header("content-type", "application/json")
            .body(json!({"target": hex::encode([0xffu8; 32])}).to_string())
            .send()
            .await
            .unwrap(),
        404,
        "unknown_object",
    )
    .await;

    let r = c
        .put(srv.url("/v2/managed/pins/albums-2024"))
        .bearer_auth(TOKEN)
        .header("content-type", "application/json")
        .body(json!({"target": target1}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap_or_default());
    let pin: Value = r.json().await.unwrap();
    assert_eq!(pin["label"], json!("albums-2024"));
    assert_eq!(pin["target"], json!(target1));
    // Exact replay, then the conflict on a different target.
    let r = c
        .put(srv.url("/v2/managed/pins/albums-2024"))
        .bearer_auth(TOKEN)
        .header("content-type", "application/json")
        .body(json!({"target": target1}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap(), pin);
    err_code(
        c.put(srv.url("/v2/managed/pins/albums-2024"))
            .bearer_auth(TOKEN)
            .header("content-type", "application/json")
            .body(json!({"target": target2}).to_string())
            .send()
            .await
            .unwrap(),
        409,
        "pin_conflict",
    )
    .await;
    // A pin is a durable checked file under pins/ and is listed.
    assert!(root.join("pins").join("albums-2024.root").is_file());
    let r = c
        .get(srv.url("/v2/managed/pins/albums-2024"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap(), pin);
    let r = c
        .get(srv.url("/v2/managed/pins"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"pins": [pin]}));
    err_code(
        c.get(srv.url("/v2/managed/pins/nope"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap(),
        404,
        "unknown_pin",
    )
    .await;

    // Restore: strict target grammar and existing history only.
    err_code(
        post_json(
            &c,
            &srv,
            "/v2/managed/restores",
            &json!({"request_id": hex::encode([3u8; 32]), "targets": []}),
        )
        .await,
        400,
        "bad_request",
    )
    .await;
    err_code(
        post_json(
            &c,
            &srv,
            "/v2/managed/restores",
            &json!({"request_id": hex::encode([3u8; 32]), "targets": [target1, target1]}),
        )
        .await,
        400,
        "bad_request",
    )
    .await;
    err_code(
        post_json(
            &c,
            &srv,
            "/v2/managed/restores",
            &json!({"request_id": hex::encode([3u8; 32]), "targets": [hex::encode([0xeeu8; 32])]}),
        )
        .await,
        404,
        "unknown_object",
    )
    .await;

    let request = hex::encode([3u8; 32]);
    let r = post_json(
        &c,
        &srv,
        "/v2/managed/restores",
        &json!({"request_id": request, "targets": [target2, target1]}),
    )
    .await;
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap_or_default());
    let restore: Value = r.json().await.unwrap();
    assert_eq!(restore["request"], json!(request));
    assert_eq!(restore["state"], json!("registered"));
    // The target set is stored in canonical ascending id order.
    let mut sorted = vec![target1.clone(), target2.clone()];
    sorted.sort();
    assert_eq!(restore["targets"], json!(sorted));
    // Exact replay in any input order; a different set is the conflict.
    let r = post_json(
        &c,
        &srv,
        "/v2/managed/restores",
        &json!({"request_id": request, "targets": [target1, target2]}),
    )
    .await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap(), restore);
    err_code(
        post_json(
            &c,
            &srv,
            "/v2/managed/restores",
            &json!({"request_id": request, "targets": [target1]}),
        )
        .await,
        409,
        "request_conflict",
    )
    .await;
    assert!(
        root.join("restores")
            .join(format!("{request}.restore"))
            .is_file()
    );

    // Completion is durable and idempotent; an unfinished restore stays
    // registered.
    let r = post_json(
        &c,
        &srv,
        &format!("/v2/managed/restores/{request}/complete"),
        &json!({}),
    )
    .await;
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap_or_default());
    let completed: Value = r.json().await.unwrap();
    assert_eq!(completed["state"], json!("completed"));
    assert!(completed["completed_unix_micros"].as_u64().unwrap() > 0);
    let r = post_json(
        &c,
        &srv,
        &format!("/v2/managed/restores/{request}/complete"),
        &json!({}),
    )
    .await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap(), completed);
    let (pending_request, target_set) = (hex::encode([4u8; 32]), vec![target1.clone()]);
    let r = post_json(
        &c,
        &srv,
        "/v2/managed/restores",
        &json!({"request_id": pending_request, "targets": target_set}),
    )
    .await;
    assert_eq!(r.status(), 201);
    assert_eq!(
        r.json::<Value>().await.unwrap()["state"],
        json!("registered")
    );
    err_code(
        post_json(
            &c,
            &srv,
            &format!("/v2/managed/restores/{}/complete", hex::encode([5u8; 32])),
            &json!({}),
        )
        .await,
        404,
        "unknown_restore",
    )
    .await;
    err_code(
        c.get(srv.url("/v2/managed/restores/zz"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap(),
        404,
        "unknown_restore",
    )
    .await;

    // Restart: both registries are durable facts; deletion removes only
    // the declaration, never the retained namespace.
    srv.stop().await;
    let srv = ManagedServer::start(&root).await;
    let r = c
        .get(srv.url("/v2/managed/pins/albums-2024"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap(), pin);
    let r = c
        .get(srv.url(&format!("/v2/managed/restores/{request}")))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap(), completed);
    let r = c
        .get(srv.url(&format!("/v2/managed/restores/{pending_request}")))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.json::<Value>().await.unwrap()["state"],
        json!("registered")
    );
    let r = c
        .delete(srv.url("/v2/managed/pins/albums-2024"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    err_code(
        c.get(srv.url("/v2/managed/pins/albums-2024"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap(),
        404,
        "unknown_pin",
    )
    .await;
    err_code(
        c.delete(srv.url("/v2/managed/pins/albums-2024"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap(),
        404,
        "unknown_pin",
    )
    .await;
    let r = c
        .get(srv.url("/v2/managed/log/entries/1"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "history is untouched by root bookkeeping");
    srv.stop().await;
}
