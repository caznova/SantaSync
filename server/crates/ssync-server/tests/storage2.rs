use std::{net::SocketAddr, path::Path, sync::Arc};

use serde_json::{Value, json};
use ssync_server::{Server, StorageConfig, Tokens};
use tokio::sync::oneshot;

#[tokio::test]
async fn managed_store_and_sweep_enablement_are_refused() {
    // Audit 3 MUST: reopening the same already-used v1 directory with
    // --managed-store/--enable-gc-sweep must not start; a managed store is a
    // separate new-from-empty format, never a flag on a v1 server.
    let dir = tempfile::tempdir().unwrap();
    let tokens = Tokens::new(["user-token-aaaaaaaaaaaaaaaaaaaaa"]).unwrap();
    for config in [
        StorageConfig {
            managed_store: true,
            ..Default::default()
        },
        StorageConfig {
            enable_gc_sweep: true,
            ..Default::default()
        },
        StorageConfig {
            enable_gc: true,
            enable_gc_sweep: true,
            managed_store: true,
            gc_operators: Some(Tokens::new(["gc-token-aaaaaaaaaaaaaaaaaaaaaaa"]).unwrap()),
            ..Default::default()
        },
    ] {
        let err = Server::bind_with_config(
            dir.path(),
            "127.0.0.1:0".parse().unwrap(),
            tokens.clone(),
            config,
            |_| Ok(()),
        )
        .await;
        let err = match err {
            Ok(_) => panic!("managed/sweep configuration must be refused"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("excluded from sweep"), "{err}");
    }
}

struct TestServer {
    addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl TestServer {
    async fn start(dir: &Path, tokens: Tokens, config: StorageConfig) -> Self {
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

#[tokio::test]
async fn default_off_returns_404_and_401() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = Tokens::new(["user-token-aaaaaaaaaaaaaaaaaaaaa"]).unwrap();
    let srv = TestServer::start(dir.path(), tokens, StorageConfig::default()).await;
    let client = reqwest::Client::new();

    // Unauthenticated -> 401
    let r = client
        .get(srv.url("/v1/storage/features"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);

    // Authenticated but disabled -> 404
    for path in ["/v1/storage/features", "/v1/checkpoint", "/v2/gc/plans"] {
        let r = client
            .get(srv.url(path))
            .bearer_auth("user-token-aaaaaaaaaaaaaaaaaaaaa")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404, "expected 404 for {path}");
    }

    srv.stop().await;
}

#[tokio::test]
async fn checkpoint_put_get_cas_restart_and_race() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = Tokens::new([
        "reader-token-aaaaaaaaaaaaaaaaaaa",
        "pub-token-aaaaaaaaaaaaaaaaaaaaaa",
    ])
    .unwrap();
    let pubs = Tokens::new(["pub-token-aaaaaaaaaaaaaaaaaaaaaa"]).unwrap();
    let cfg = StorageConfig {
        enable_checkpoint: true,
        checkpoint_publishers: Some(pubs.clone()),
        ..Default::default()
    };
    let srv = TestServer::start(dir.path(), tokens.clone(), cfg.clone()).await;
    let client = reqwest::Client::new();

    // Features endpoint
    let feat: Value = client
        .get(srv.url("/v1/storage/features"))
        .bearer_auth("reader-token-aaaaaaaaaaaaaaaaaaa")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(feat["checkpoint"], 1);
    assert_eq!(feat["max_checkpoint_bytes"], 16 * 1024 * 1024);
    assert!(feat.get("gc").is_none());

    // Initialize vault & append 2 log records
    let vault_body = vec![1u8; 64];
    let vault_res = client
        .put(srv.url("/v1/vault"))
        .bearer_auth("pub-token-aaaaaaaaaaaaaaaaaaaaaa")
        .header("if-none-match", "*")
        .body(vault_body)
        .send()
        .await
        .unwrap();
    assert_eq!(vault_res.status(), 201);
    let vault_etag = vault_res
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();

    for i in 1..=2u64 {
        let id = format!("{:032x}", i);
        let res = client
            .post(srv.url("/v1/log"))
            .bearer_auth("pub-token-aaaaaaaaaaaaaaaaaaaaaa")
            .header("content-type", "application/octet-stream")
            .header("x-ssync-device", "test-device")
            .header("x-ssync-vault-etag", &vault_etag)
            .header("x-ssync-expect-head", (i - 1).to_string())
            .header("x-ssync-record-id", id)
            .body(vec![42u8; 16])
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 201);
    }

    let test_prefix = |seq: u64| -> String {
        let mut d = *blake3::hash(b"ssync/checkpoint-prefix/1").as_bytes();
        let payload = [42u8; 16];
        for i in 1..=seq {
            let id = (i as u128).to_be_bytes();
            let mut h = blake3::Hasher::new();
            h.update(&d);
            h.update(&i.to_be_bytes());
            h.update(&(payload.len() as u32).to_be_bytes());
            h.update(&id);
            h.update(&payload);
            d = *h.finalize().as_bytes();
        }
        hex::encode(d)
    };
    let prefix = test_prefix(1);
    // Non-publisher cannot PUT
    let r = client
        .put(srv.url("/v1/checkpoint"))
        .bearer_auth("reader-token-aaaaaaaaaaaaaaaaaaa")
        .header("content-type", "application/octet-stream")
        .header("if-none-match", "*")
        .header("x-ssync-checkpoint-seq", "1")
        .header("x-ssync-vault-etag", &vault_etag)
        .header("x-ssync-prefix", &prefix)
        .body(b"ckpt-1".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    // Publisher creates checkpoint at seq 1
    let r = client
        .put(srv.url("/v1/checkpoint"))
        .bearer_auth("pub-token-aaaaaaaaaaaaaaaaaaaaaa")
        .header("content-type", "application/octet-stream")
        .header("if-none-match", "*")
        .header("x-ssync-checkpoint-seq", "1")
        .header("x-ssync-vault-etag", &vault_etag)
        .header("x-ssync-prefix", &prefix)
        .body(b"ckpt-1".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let etag1 = r
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();

    // Reader can GET
    let g = client
        .get(srv.url("/v1/checkpoint"))
        .bearer_auth("reader-token-aaaaaaaaaaaaaaaaaaa")
        .send()
        .await
        .unwrap();
    assert_eq!(g.status(), 200);
    assert_eq!(g.headers().get("etag").unwrap().to_str().unwrap(), etag1);
    assert_eq!(
        g.headers()
            .get("x-ssync-checkpoint-seq")
            .unwrap()
            .to_str()
            .unwrap(),
        "1"
    );
    assert_eq!(g.bytes().await.unwrap().as_ref(), b"ckpt-1");

    // Concurrent CAS race: two publishers race with etag1 -> one 200, one 412
    let c = Arc::new(client.clone());
    let u = srv.url("/v1/checkpoint");
    let ve = vault_etag.clone();
    let p = test_prefix(2);
    let e1 = etag1.clone();
    let t1 = tokio::spawn({
        let (c, u, ve, p, e1) = (c.clone(), u.clone(), ve.clone(), p.clone(), e1.clone());
        async move {
            c.put(&u)
                .bearer_auth("pub-token-aaaaaaaaaaaaaaaaaaaaaa")
                .header("content-type", "application/octet-stream")
                .header("if-match", &e1)
                .header("x-ssync-checkpoint-seq", "2")
                .header("x-ssync-vault-etag", &ve)
                .header("x-ssync-prefix", &p)
                .body(b"ckpt-2a".to_vec())
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        }
    });
    let t2 = tokio::spawn(async move {
        c.put(&u)
            .bearer_auth("pub-token-aaaaaaaaaaaaaaaaaaaaaa")
            .header("content-type", "application/octet-stream")
            .header("if-match", &e1)
            .header("x-ssync-checkpoint-seq", "2")
            .header("x-ssync-vault-etag", &ve)
            .header("x-ssync-prefix", &p)
            .body(b"ckpt-2b".to_vec())
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    });
    let mut statuses = vec![t1.await.unwrap(), t2.await.unwrap()];
    statuses.sort();
    assert_eq!(statuses, vec![200, 412]);

    // Restart server and verify durability
    srv.stop().await;
    let srv2 = TestServer::start(dir.path(), tokens, cfg).await;
    let g2 = client
        .get(srv2.url("/v1/checkpoint"))
        .bearer_auth("reader-token-aaaaaaaaaaaaaaaaaaa")
        .send()
        .await
        .unwrap();
    assert_eq!(g2.status(), 200);
    let body2 = g2.bytes().await.unwrap();
    assert!(body2.as_ref() == b"ckpt-2a" || body2.as_ref() == b"ckpt-2b");
    srv2.stop().await;
}

#[tokio::test]
async fn gc_plan_and_plan_only_sweep_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = Tokens::new([
        "user-token-aaaaaaaaaaaaaaaaaaaaa",
        "gc-token-aaaaaaaaaaaaaaaaaaaaaaa",
    ])
    .unwrap();
    let gc_ops = Tokens::new(["gc-token-aaaaaaaaaaaaaaaaaaaaaaa"]).unwrap();
    let cfg = StorageConfig {
        enable_gc: true,
        gc_operators: Some(gc_ops),
        ..Default::default()
    };
    let srv = TestServer::start(dir.path(), tokens, cfg).await;
    let client = reqwest::Client::new();

    // Initialize vault
    let vault_res = client
        .put(srv.url("/v1/vault"))
        .bearer_auth("user-token-aaaaaaaaaaaaaaaaaaaaa")
        .header("if-none-match", "*")
        .body(vec![1u8; 32])
        .send()
        .await
        .unwrap();
    assert_eq!(vault_res.status(), 201);
    let vault_etag = vault_res
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .trim_matches('"')
        .to_owned();

    // Non-operator cannot access /v2/gc/plans
    let r = client
        .post(srv.url("/v2/gc/plans"))
        .bearer_auth("user-token-aaaaaaaaaaaaaaaaaaaaa")
        .json(&json!({
            "request_id": "a".repeat(32),
            "head": 0,
            "vault_etag": vault_etag,
            "coverage": "current-only"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    // Operator creates plan
    let r = client
        .post(srv.url("/v2/gc/plans"))
        .bearer_auth("gc-token-aaaaaaaaaaaaaaaaaaaaaaa")
        .json(&json!({
            "request_id": "a".repeat(32),
            "head": 0,
            "vault_etag": vault_etag,
            "coverage": "current-only"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let plan: Value = r.json().await.unwrap();
    let plan_id = plan["plan"].as_str().unwrap().to_owned();

    // Seal empty stream
    let empty_digest = hex::encode(blake3::hash(&[]).as_bytes());
    let seal = client
        .post(srv.url(&format!("/v2/gc/plans/{plan_id}/seal")))
        .bearer_auth("gc-token-aaaaaaaaaaaaaaaaaaaaaaa")
        .json(&json!({
            "pages": 0,
            "ids": 0,
            "digest": empty_digest
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(seal.status(), 200);
    let seal_etag = seal
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let seal_body: Value = seal.json().await.unwrap();
    assert_eq!(seal_body["sweepable"], false);
    assert_eq!(seal_body["reason"], "legacy_v1");

    // Sweep is refused on plan-only deployment
    let sweep = client
        .post(srv.url(&format!("/v2/gc/plans/{plan_id}/sweep")))
        .bearer_auth("gc-token-aaaaaaaaaaaaaaaaaaaaaaa")
        .header("if-match", &seal_etag)
        .json(&json!({
            "manifest_digest": seal_body["manifest_digest"],
            "request_id": "b".repeat(32)
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(sweep.status(), 409);
    let sweep_err: Value = sweep.json().await.unwrap();
    assert_eq!(sweep_err["error"]["code"], "sweep_disabled");

    srv.stop().await;
}

#[tokio::test]
async fn prefix_mismatch_returns_412() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = Tokens::new(["pub-token-aaaaaaaaaaaaaaaaaaaaaa"]).unwrap();
    let cfg = StorageConfig {
        enable_checkpoint: true,
        checkpoint_publishers: Some(tokens.clone()),
        ..Default::default()
    };
    let srv = TestServer::start(dir.path(), tokens, cfg).await;
    let client = reqwest::Client::new();

    let vault_res = client
        .put(srv.url("/v1/vault"))
        .bearer_auth("pub-token-aaaaaaaaaaaaaaaaaaaaaa")
        .header("if-none-match", "*")
        .body(vec![1u8; 64])
        .send()
        .await
        .unwrap();
    assert_eq!(vault_res.status(), 201);
    let vault_etag = vault_res
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();

    let res = client
        .post(srv.url("/v1/log"))
        .bearer_auth("pub-token-aaaaaaaaaaaaaaaaaaaaaa")
        .header("content-type", "application/octet-stream")
        .header("x-ssync-device", "test-device")
        .header("x-ssync-vault-etag", &vault_etag)
        .header("x-ssync-expect-head", "0")
        .header("x-ssync-record-id", format!("{:032x}", 1))
        .body(vec![42u8; 16])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 201);

    // An all-zero prefix does not match verified history and must be rejected with 412.
    let r = client
        .put(srv.url("/v1/checkpoint"))
        .bearer_auth("pub-token-aaaaaaaaaaaaaaaaaaaaaa")
        .header("content-type", "application/octet-stream")
        .header("if-none-match", "*")
        .header("x-ssync-checkpoint-seq", "1")
        .header("x-ssync-vault-etag", &vault_etag)
        .header("x-ssync-prefix", "0".repeat(64))
        .body(b"ckpt-bad-prefix".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 412);
    srv.stop().await;
}

/// Coherence MUST: a blob publication between plan creation and the seal
/// moves the store's mutation epoch, so the seal must refuse the snapshot as
/// stale even though the log head and the vault header are unchanged. Only
/// the shared mutation epoch catches namespace-only mutations; a plan must
/// never freeze over a store that already moved.
#[tokio::test]
async fn blob_publish_between_plan_and_seal_is_stale() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = Tokens::new([
        "user-token-aaaaaaaaaaaaaaaaaaaaa",
        "gc-token-aaaaaaaaaaaaaaaaaaaaaaa",
    ])
    .unwrap();
    let cfg = StorageConfig {
        enable_gc: true,
        gc_operators: Some(Tokens::new(["gc-token-aaaaaaaaaaaaaaaaaaaaaaa"]).unwrap()),
        ..Default::default()
    };
    let srv = TestServer::start(dir.path(), tokens, cfg).await;
    let client = reqwest::Client::new();
    let gc_auth = "gc-token-aaaaaaaaaaaaaaaaaaaaaaa";

    let vault_res = client
        .put(srv.url("/v1/vault"))
        .bearer_auth("user-token-aaaaaaaaaaaaaaaaaaaaa")
        .header("if-none-match", "*")
        .body(vec![1u8; 32])
        .send()
        .await
        .unwrap();
    assert_eq!(vault_res.status(), 201);
    let vault_etag = vault_res
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .trim_matches('"')
        .to_owned();

    // Open a plan at head 0.
    let r = client
        .post(srv.url("/v2/gc/plans"))
        .bearer_auth(gc_auth)
        .json(&json!({
            "request_id": "d".repeat(32),
            "head": 0,
            "vault_etag": vault_etag,
            "coverage": "current-only"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let plan_id = r.json::<Value>().await.unwrap()["plan"]
        .as_str()
        .unwrap()
        .to_owned();

    // A blob publication commits: a namespace-only mutation (head and vault
    // header unchanged). The plan's snapshot must be invalidated by it.
    let body = b"coherence probe blob".to_vec();
    let id = *blake3::hash(&body).as_bytes();
    let put = client
        .put(srv.url(&format!("/v1/blobs/{}", hex::encode(id))))
        .bearer_auth("user-token-aaaaaaaaaaaaaaaaaaaaa")
        .header("content-type", "application/octet-stream")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), 201);

    // Sealing a plan frozen over the moved store is a typed stale refusal,
    // never a silently rebased report.
    let empty_digest = hex::encode(blake3::hash(&[]).as_bytes());
    let seal = client
        .post(srv.url(&format!("/v2/gc/plans/{plan_id}/seal")))
        .bearer_auth(gc_auth)
        .json(&json!({"pages": 0, "ids": 0, "digest": empty_digest}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        seal.status(),
        409,
        "namespace-only mutation must invalidate the plan"
    );
    let err: Value = seal.json().await.unwrap();
    assert_eq!(err["error"]["code"], "stale");

    srv.stop().await;
}

/// End-to-end MUST 2/3 contract over HTTP: mark pages with exact-retry
/// semantics, a seal that is idempotent on retry, candidates paginated from
/// the durable manifest, and typed envelopes for unknown plans and late
/// marks.
#[tokio::test]
async fn gc_marks_seal_candidates_and_retries_over_http() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = Tokens::new([
        "user-token-aaaaaaaaaaaaaaaaaaaaa",
        "gc-token-aaaaaaaaaaaaaaaaaaaaaaa",
    ])
    .unwrap();
    let gc_ops = Tokens::new(["gc-token-aaaaaaaaaaaaaaaaaaaaaaa"]).unwrap();
    let cfg = StorageConfig {
        enable_gc: true,
        gc_operators: Some(gc_ops),
        ..Default::default()
    };
    let srv = TestServer::start(dir.path(), tokens, cfg).await;
    let client = reqwest::Client::new();
    let gc_auth = "gc-token-aaaaaaaaaaaaaaaaaaaaaaa";

    let vault_res = client
        .put(srv.url("/v1/vault"))
        .bearer_auth("user-token-aaaaaaaaaaaaaaaaaaaaa")
        .header("if-none-match", "*")
        .body(vec![1u8; 32])
        .send()
        .await
        .unwrap();
    assert_eq!(vault_res.status(), 201);
    let vault_etag = vault_res
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .trim_matches('"')
        .to_owned();

    // Three blobs in the canonical namespace; the lexicographically first
    // will be marked. IDs are the content hashes (PUT verifies them).
    let bodies: Vec<Vec<u8>> = vec![
        b"integration blob zero".to_vec(),
        b"integration blob one!!".to_vec(),
        b"integration blob two!!".to_vec(),
    ];
    let mut blob_ids: Vec<([u8; 32], Vec<u8>)> = bodies
        .into_iter()
        .map(|b| (*blake3::hash(&b).as_bytes(), b))
        .collect();
    blob_ids.sort_by_key(|(id, _)| *id);
    for (id, body) in &blob_ids {
        let r = client
            .put(srv.url(&format!("/v1/blobs/{}", hex::encode(id))))
            .bearer_auth("user-token-aaaaaaaaaaaaaaaaaaaaa")
            .header("content-type", "application/octet-stream")
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 201);
    }
    let (b0, b1, b2) = (blob_ids[0].0, blob_ids[1].0, blob_ids[2].0);
    // Mixed-layout migration fixture: a marked ID and an unmarked ID each
    // have a legacy loose copy as well as a committed packed copy. Neither
    // copy may bypass the mark or inflate the logical candidate totals.
    for (id, body) in &blob_ids[..2] {
        let name = hex::encode(id);
        let leaf = dir.path().join("blobs").join(&name[..2]).join(&name[2..4]);
        std::fs::create_dir_all(&leaf).unwrap();
        std::fs::write(leaf.join(name), body).unwrap();
    }
    let pack_path = dir.path().join("packs/00000000.pack");
    let pack_before = std::fs::read(&pack_path).unwrap();

    // Create the plan.
    let r = client
        .post(srv.url("/v2/gc/plans"))
        .bearer_auth(gc_auth)
        .json(&json!({
            "request_id": "c".repeat(32),
            "head": 0,
            "vault_etag": vault_etag,
            "coverage": "current-only"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let plan_id = r.json::<Value>().await.unwrap()["plan"]
        .as_str()
        .unwrap()
        .to_owned();

    // One mark page naming the first blob. The exact retry returns 200
    // without change (201 was the original created response).
    let marks_url = srv.url(&format!("/v2/gc/plans/{plan_id}/marks/0"));
    let page_bytes = hex::encode(b0);
    let r1 = client
        .put(&marks_url)
        .bearer_auth(gc_auth)
        .header("content-type", "application/octet-stream")
        .body(hex::decode(&page_bytes).unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), 201);
    let retry = client
        .put(&marks_url)
        .bearer_auth(gc_auth)
        .header("content-type", "application/octet-stream")
        .body(hex::decode(&page_bytes).unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(retry.status(), 200, "exact page retry is idempotent");
    // A non-octet-stream content type is rejected, never recorded.
    let wrong_ct = client
        .put(&marks_url)
        .bearer_auth(gc_auth)
        .header("content-type", "text/plain")
        .body(hex::decode(&page_bytes).unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_ct.status(), 400);
    // A different page number for identical bytes conflicts.
    let wrong_page = client
        .put(srv.url(&format!("/v2/gc/plans/{plan_id}/marks/1")))
        .bearer_auth(gc_auth)
        .header("content-type", "application/octet-stream")
        .body(hex::decode(&page_bytes).unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_page.status(), 409);

    // Seal once; the retry returns the identical representation.
    let digest = hex::encode(blake3::hash(&hex::decode(&page_bytes).unwrap()).as_bytes());
    let seal_url = srv.url(&format!("/v2/gc/plans/{plan_id}/seal"));
    let seal_body = json!({"pages": 1, "ids": 1, "digest": digest});
    let seal1 = client
        .post(&seal_url)
        .bearer_auth(gc_auth)
        .json(&seal_body)
        .send()
        .await
        .unwrap();
    assert_eq!(seal1.status(), 200);
    let etag1 = seal1
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let body1: Value = seal1.json().await.unwrap();
    assert_eq!(body1["marked_ids"], 1);
    assert_eq!(body1["candidate_ids"], 2);
    assert_eq!(
        body1["candidate_bytes"],
        blob_ids[1..]
            .iter()
            .map(|(_, b)| b.len() as u64)
            .sum::<u64>()
    );
    assert_eq!(body1["sweepable"], false);
    assert_eq!(body1["reason"], "legacy_v1");
    let seal2 = client
        .post(&seal_url)
        .bearer_auth(gc_auth)
        .json(&seal_body)
        .send()
        .await
        .unwrap();
    assert_eq!(seal2.status(), 200);
    assert_eq!(
        seal2.headers().get("etag").unwrap().to_str().unwrap(),
        etag1
    );
    // A different seal declaration now conflicts.
    let conflict = client
        .post(&seal_url)
        .bearer_auth(gc_auth)
        .json(&json!({"pages": 1, "ids": 2, "digest": digest}))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), 409);
    // Marks are refused after the plan is sealed.
    let late = client
        .put(srv.url(&format!("/v2/gc/plans/{plan_id}/marks/1")))
        .bearer_auth(gc_auth)
        .header("content-type", "application/octet-stream")
        .body(vec![9u8; 32])
        .send()
        .await
        .unwrap();
    assert_eq!(late.status(), 409);

    // Candidates paginate from the durable manifest.
    let c1 = client
        .get(srv.url(&format!("/v2/gc/plans/{plan_id}/candidates?limit=1")))
        .bearer_auth(gc_auth)
        .send()
        .await
        .unwrap();
    assert_eq!(c1.status(), 200);
    let page1: Value = c1.json().await.unwrap();
    assert_eq!(page1["items"].as_array().unwrap().len(), 1);
    assert_eq!(page1["items"][0]["id"], json!(hex::encode(b1)));
    let next = page1["next"].as_str().unwrap().to_owned();
    let c2 = client
        .get(srv.url(&format!(
            "/v2/gc/plans/{plan_id}/candidates?limit=1&after={next}"
        )))
        .bearer_auth(gc_auth)
        .send()
        .await
        .unwrap();
    let page2: Value = c2.json().await.unwrap();
    assert_eq!(page2["items"][0]["id"], json!(hex::encode(b2)));
    assert!(page2["next"].is_null());

    // A sealed estimate is not deletion authority, even with a valid CAS
    // and exact manifest. Both marked and unmarked packed bytes survive.
    let sweep = client
        .post(srv.url(&format!("/v2/gc/plans/{plan_id}/sweep")))
        .bearer_auth(gc_auth)
        .header("if-match", &etag1)
        .json(&json!({
            "manifest_digest": body1["manifest_digest"],
            "request_id": "e".repeat(32)
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(sweep.status(), 409);
    assert_eq!(
        sweep.json::<Value>().await.unwrap()["error"]["code"],
        "sweep_disabled"
    );
    assert_eq!(std::fs::read(&pack_path).unwrap(), pack_before);
    for (id, body) in &blob_ids {
        let response = client
            .get(srv.url(&format!("/v1/blobs/{}", hex::encode(id))))
            .bearer_auth(gc_auth)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.bytes().await.unwrap().as_ref(), body);
    }

    // Unknown plan is a typed 404, not a generic error.
    let unknown = hex::encode(&blake3::hash(b"nope").as_bytes()[..16]);
    let r = client
        .get(srv.url(&format!("/v2/gc/plans/{unknown}")))
        .bearer_auth(gc_auth)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let err: Value = r.json().await.unwrap();
    assert_eq!(err["error"]["code"], "unknown_plan");

    srv.stop().await;
    let reopened = TestServer::start(
        dir.path(),
        Tokens::new([gc_auth]).unwrap(),
        StorageConfig::default(),
    )
    .await;
    for (id, body) in &blob_ids {
        let response = client
            .get(reopened.url(&format!("/v1/blobs/{}", hex::encode(id))))
            .bearer_auth(gc_auth)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.bytes().await.unwrap().as_ref(), body);
    }
    assert_eq!(std::fs::read(&pack_path).unwrap(), pack_before);
    reopened.stop().await;
}

#[tokio::test]
async fn upgraded_directory_physically_sweeps_loose_and_packed_candidates_and_verifies() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let user_auth = "user-token-aaaaaaaaaaaaaaaaaaaaa";
    let gc_auth = "gc-token-aaaaaaaaaaaaaaaaaaaaaaa";
    let tokens = Tokens::new([user_auth, gc_auth]).unwrap();

    // 1. Seed an ordinary v1 vault with 2 micro-blobs (packed) and 2 loose blobs (>= 64 KiB).
    let srv = TestServer::start(dir.path(), tokens.clone(), StorageConfig::default()).await;
    let client = reqwest::Client::new();

    let vault_body = br#"{"format":1,"vault_id":"0123456789abcdef0123456789abcdef"}"#;
    let r = client
        .put(srv.url("/v1/vault"))
        .bearer_auth(user_auth)
        .header("if-none-match", "*")
        .header("content-type", "application/json")
        .body(vault_body.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let vault_etag = r
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .trim_matches('"')
        .to_owned();

    let keep_micro = b"keep-packed-micro-blob-bytes".to_vec();
    let drop_micro = b"drop-packed-micro-blob-bytes".to_vec();
    let keep_loose = vec![0x41u8; 70_000];
    let drop_loose = vec![0x5Au8; 80_000];

    let mut ids = Vec::new();
    for body in [&keep_micro, &drop_micro, &keep_loose, &drop_loose] {
        let id = *blake3::hash(body).as_bytes();
        let res = client
            .put(srv.url(&format!("/v1/blobs/{}", hex::encode(id))))
            .bearer_auth(user_auth)
            .header("content-type", "application/octet-stream")
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 201);
        ids.push(id);
    }
    let (id_keep_micro, id_drop_micro, id_keep_loose, id_drop_loose) =
        (ids[0], ids[1], ids[2], ids[3]);

    srv.stop().await;

    // 2. Offline `upgrade_gc` verifies and stamps `gc/sweep_v2`.
    ssync_server::upgrade_gc(dir.path()).unwrap();

    // 3. Start with `enable_gc` + `enable_gc_sweep` and zero grace for test execution.
    let (tx, rx) = oneshot::channel::<()>();
    let cfg = StorageConfig {
        enable_gc: true,
        enable_gc_sweep: true,
        gc_operators: Some(Tokens::new([gc_auth]).unwrap()),
        ..Default::default()
    };
    let server = Server::bind_with_config(
        dir.path(),
        "127.0.0.1:0".parse().unwrap(),
        tokens.clone(),
        cfg,
        |_| Ok(()),
    )
    .await
    .unwrap()
    .with_gc_grace(std::time::Duration::ZERO);
    let addr = server.local_addr().unwrap();
    let task = tokio::spawn(async move {
        server
            .serve(async move {
                let _ = rx.await;
            })
            .await
    });
    let base_url = format!("http://{addr}");

    // Health advertises `gc_sweep`.
    let health: Value = client
        .get(format!("{base_url}/v1/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        health["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "gc_sweep")
    );

    // Create plan with `history-and-reservations` coverage.
    let created = client
        .post(format!("{base_url}/v2/gc/plans"))
        .bearer_auth(gc_auth)
        .json(&json!({
            "request_id": "1".repeat(32),
            "head": 0,
            "vault_etag": vault_etag,
            "coverage": "history-and-reservations"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let plan_json: Value = created.json().await.unwrap();
    let plan_id = plan_json["plan"].as_str().unwrap().to_owned();

    // Mark only `id_keep_micro` and `id_keep_loose` (sorted lexicographically).
    let mut retained = vec![id_keep_micro, id_keep_loose];
    retained.sort();
    let mut mark_page = Vec::with_capacity(64);
    for id in &retained {
        mark_page.extend_from_slice(id);
    }
    let mark_digest = blake3::hash(&mark_page).to_hex().to_string();

    let put_mark = client
        .put(format!("{base_url}/v2/gc/plans/{plan_id}/marks/0"))
        .bearer_auth(gc_auth)
        .header("content-type", "application/octet-stream")
        .body(mark_page)
        .send()
        .await
        .unwrap();
    assert_eq!(put_mark.status(), 201);

    // Seal plan.
    let sealed = client
        .post(format!("{base_url}/v2/gc/plans/{plan_id}/seal"))
        .bearer_auth(gc_auth)
        .json(&json!({
            "pages": 1,
            "ids": 2,
            "digest": mark_digest
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(sealed.status(), 200);
    let seal_etag = sealed
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let seal_body: Value = sealed.json().await.unwrap();
    assert_eq!(seal_body["sweepable"], true);
    assert_eq!(seal_body["candidate_ids"], 2);
    assert_eq!(
        seal_body["candidate_bytes"],
        (drop_micro.len() + drop_loose.len()) as u64
    );

    // Execute physical sweep!
    let swept = client
        .post(format!("{base_url}/v2/gc/plans/{plan_id}/sweep"))
        .bearer_auth(gc_auth)
        .header("if-match", &seal_etag)
        .json(&json!({
            "manifest_digest": seal_body["manifest_digest"],
            "request_id": "2".repeat(32)
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(swept.status(), 200);
    let swept_body: Value = swept.json().await.unwrap();
    assert_eq!(swept_body["state"], "done");
    assert_eq!(swept_body["reclaimed_ids"], 2);
    assert_eq!(
        swept_body["reclaimed_bytes"],
        (drop_micro.len() + drop_loose.len()) as u64
    );

    // Dropped loose + packed blobs return 404; retained loose + packed blobs return 200 exact bytes.
    for dropped in [id_drop_micro, id_drop_loose] {
        let r = client
            .get(format!("{base_url}/v1/blobs/{}", hex::encode(dropped)))
            .bearer_auth(user_auth)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404);
    }
    for (kept, expected) in [(id_keep_micro, &keep_micro), (id_keep_loose, &keep_loose)] {
        let r = client
            .get(format!("{base_url}/v1/blobs/{}", hex::encode(kept)))
            .bearer_auth(user_auth)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(r.bytes().await.unwrap().as_ref(), expected.as_slice());
    }

    let stats: Value = client
        .get(format!("{base_url}/v1/stats"))
        .bearer_auth(user_auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stats["blob_count"], 2);
    assert_eq!(
        stats["blob_bytes"],
        (keep_micro.len() + keep_loose.len()) as u64
    );

    let _ = tx.send(());
    task.await.unwrap().unwrap();

    // Offline verify passes with 0 problems after physical loose + pack reclamation!
    assert!(ssync_server::verify_with_options(dir.path(), true));
}
