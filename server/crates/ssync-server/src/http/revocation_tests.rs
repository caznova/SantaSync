//! Reproductions and protections for the Q2-three auth-fence findings:
//! M2 (managed mutations fence their lease at the mutation point), M3 (a
//! wait never answers a retired lease), S1 (GC fencing and bounded body
//! receives) and S4 (bulk replies are materialized against the reply
//! budget). The protections pin the revocation semantics and bounded-work
//! behaviour the fixes must not regress.
//!
//! Everything runs in-process over a real store: the production routers are
//! called directly, no socket ever listens, and slow or stalled request
//! bodies are real `axum::body::Body` streams gated on oneshot channels, so
//! a lease is revoked exactly while its body is in flight.

use std::{path::Path, sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    extract::{Extension, Query, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, header},
    response::Response,
};
use hyper::service::Service;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::{ManagedApp, managed_router, router};
use crate::{
    Ops, StorageConfig,
    auth::{Identity, NamedPolicy, Policy, ReloadOutcome, Tokens},
    error::Error,
};

/// The named bearer secrets of the fixture registry: alice is read-write
/// (every request below), bob is read-only (the grant the revoked revision
/// keeps, so the reload is a real revoke and not a registry shutdown).
const ALICE: &str = "ALICE-auth-fences-named-bearer-0123456789_abcdefghij";
const BOB: &str = "BOB-auth-fences-named-bearer-9876543210_hgfedcba-xyzw";
/// A 16-byte log record id (32 lowercase hex characters) and a 32-byte GC
/// plan id (64 lowercase hex characters).
const RECORD: &str = "01010101010101010101010101010101";
const PLAN: &str = "0202020202020202020202020202020202020202020202020202020202020202";
/// The staged and retained content of the S4 fixture.
const BYTES: &[u8] = &[0x5a; 24];

/// The fixture tokens file: alice (read-write) and bob (read-only), owner
/// readable only, as the loader requires.
fn registry(dir: &Path) -> (std::path::PathBuf, Arc<NamedPolicy>) {
    let file = dir.join("tokens");
    std::fs::write(
        &file,
        format!("ssync-named-tokens 1\nrevision 1\nalice rw {ALICE}\nbob ro {BOB}\n"),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&file).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o600);
    std::fs::set_permissions(&file, permissions).unwrap();
    let policy = NamedPolicy::load(&file).unwrap();
    (file, policy)
}

/// Revokes alice mid-flight: the next registry revision carries bob only,
/// so the reload retires alice's credential and wakes its lease waiters.
fn revoke_alice(file: &Path, policy: &NamedPolicy) {
    std::fs::write(
        file,
        format!("ssync-named-tokens 1\nrevision 2\nbob ro {BOB}\n"),
    )
    .unwrap();
    let outcome = policy.reload().unwrap();
    assert!(
        matches!(outcome, ReloadOutcome::Applied { revision: 2, .. }),
        "the reload did not apply the revoking revision"
    );
}

/// A body whose bytes arrive only when `release` fires. `started` fires the
/// moment the handler polls the body for data: from then on the request is
/// provably inside its body receive.
fn gated(payload: Vec<u8>) -> (Body, oneshot::Receiver<()>, oneshot::Sender<()>) {
    let (release, released) = oneshot::channel();
    let (started, start) = oneshot::channel();
    let stream = futures_util::stream::once(async move {
        let _ = started.send(());
        let _ = released.await;
        Ok::<_, std::io::Error>(axum::body::Bytes::from(payload))
    });
    (Body::from_stream(stream), start, release)
}

/// A body that never yields a byte: the request parks in its receive until
/// the receive window retires it.
fn stalled() -> Body {
    Body::from_stream(futures_util::stream::pending::<
        Result<axum::body::Bytes, std::io::Error>,
    >())
}

/// Drives one request through a router and returns its undrained reply.
async fn call(router: &Router, req: Request<Body>) -> Response {
    hyper_util::service::TowerToHyperService::new(router.clone())
        .call(req)
        .await
        .unwrap()
}

/// A real-time watchdog: fires no matter what the paused virtual clock
/// believes, so a request that never completes fails instead of hanging.
fn watchdog() -> oneshot::Receiver<()> {
    let (done, fired) = oneshot::channel();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(3));
        let _ = done.send(());
    });
    fired
}

/// An alice-authenticated request: the wire shape of a call, with the
/// `Content-Length` a connection would have stated.
fn request(
    method: Method,
    uri: &str,
    content_type: &str,
    length: usize,
    extra: &[(&'static str, String)],
    body: Body,
) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {ALICE}"))
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, length.to_string());
    for (name, value) in extra {
        builder = builder.header(*name, value.as_str());
    }
    builder.body(body).unwrap()
}

/// A JSON control write from alice.
fn control(method: Method, uri: &str, body: Value) -> Request<Body> {
    let body = body.to_string();
    let length = body.len();
    request(
        method,
        uri,
        "application/json",
        length,
        &[],
        Body::from(body),
    )
}

/// A bodyless read from alice.
fn read(uri: &str) -> Request<Body> {
    Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {ALICE}"))
        .body(Body::empty())
        .unwrap()
}

/// The status and the parsed JSON body of a reply.
async fn json_of(res: Response) -> (u16, Value) {
    let status = res.status().as_u16();
    let body = http_body_util::BodyExt::collect(res.into_body())
        .await
        .unwrap()
        .to_bytes();
    (status, serde_json::from_slice(&body).unwrap())
}

/// One in-process v1 server: the production router over a real store with
/// the named registry and the limits on (so every body receive carries its
/// window), no audit recorder, nothing listening. The registry file stays
/// on disk so a reload can revoke a live lease mid-request.
struct V1 {
    router: Router,
    app: crate::App,
    policy: Arc<NamedPolicy>,
    tokens: std::path::PathBuf,
    /// The journal worker's close signal, held so the worker outlives the
    /// router.
    _journal: Vec<crate::db::Closed>,
    _released: tokio::sync::watch::Sender<()>,
    _temp: tempfile::TempDir,
}

impl V1 {
    fn start(config: StorageConfig) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let (tokens, policy) = registry(temp.path());
        let root = temp.path().join("vault");
        let epoch = Arc::new(crate::gc::Epoch::default());
        let writers = Arc::new(crate::gc::Writers::default());
        let (dir, released) = crate::directory::Directory::open(&root).unwrap();
        let (index, journal) = crate::store::start(&dir).unwrap();
        let (db, closed) = crate::db::Db::open(dir.clone(), journal, epoch.clone()).unwrap();
        let blobs = crate::blobs::Blobs::new(dir, db.clone(), index, writers.clone()).unwrap();
        let gc = Arc::new(
            crate::gc::Gc::open(
                config.enable_gc,
                config.enable_gc_sweep,
                config.managed_store,
                epoch,
                writers,
                config.enable_gc.then(|| root.join("gc")),
            )
            .unwrap(),
        );
        let checkpoint = if config.enable_checkpoint {
            Arc::new(crate::checkpoint::CheckpointStore::open(root.join("checkpoints")).unwrap())
        } else {
            Arc::new(crate::checkpoint::CheckpointStore::disabled())
        };
        let ops = Arc::new(Ops {
            limiter: Some(crate::limits::Limiter::new(
                crate::opsconfig::Limits::default(),
            )),
            audit: None,
            stats_extended: false,
            watermark: None,
            scrub: Arc::new(crate::scrub::Scrub::new(false, 0).with_packs(blobs.packs())),
        });
        let app = crate::App::new(
            Policy::Named(policy.clone()),
            config,
            checkpoint,
            gc,
            Arc::new(crate::gc::ActiveUploads::default()),
            blobs,
            db,
            ops,
        );
        Self {
            router: router(app.clone()),
            app,
            policy,
            tokens,
            _journal: vec![closed],
            _released: released,
            _temp: temp,
        }
    }
}

/// One in-process managed-format server: the production managed router over
/// a real managed store, with the registry file kept for revocation.
struct Managed {
    router: Router,
    app: ManagedApp,
    vault: crate::vault::Vault,
    policy: Arc<NamedPolicy>,
    tokens: std::path::PathBuf,
    _temp: tempfile::TempDir,
}

impl Managed {
    fn start() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let (tokens, policy) = registry(temp.path());
        let root = temp.path().join("managed-store");
        crate::managed::init(&root).unwrap();
        let vault = crate::vault::Vault::open(&root).unwrap();
        let ops = Arc::new(Ops {
            limiter: Some(crate::limits::Limiter::new(
                crate::opsconfig::Limits::default(),
            )),
            audit: None,
            stats_extended: false,
            watermark: None,
            scrub: Arc::new(crate::scrub::Scrub::new(false, 0)),
        });
        let app = ManagedApp {
            policy: Policy::Named(policy.clone()),
            ops,
            vault: vault.clone(),
            replies: crate::reply::Budget::default(),
        };
        Self {
            router: managed_router(app.clone()),
            app,
            vault,
            policy,
            tokens,
            _temp: temp,
        }
    }
}

/// M2: a managed mutation whose body finishes only after its lease was
/// revoked must answer 401 and leave nothing behind. The body is gated
/// mid-receive and alice's credential is revoked (a higher registry
/// revision) before the gate opens, so the handler's mutation point sits
/// strictly after the revocation.
#[tokio::test]
async fn m2_mutation_body_finishing_after_revocation_is_unauthorized() {
    let served = Managed::start();
    let target = *blake3::hash(BYTES).as_bytes();
    let payload = json!({"target": hex::encode(target), "length": BYTES.len()}).to_string();
    let length = payload.len();
    let (body, started, release) = gated(payload.into_bytes());
    let req = request(
        Method::POST,
        "/v2/managed/reservations",
        "application/json",
        length,
        &[],
        body,
    );
    let fut = call(&served.router, req);
    tokio::pin!(fut);
    tokio::select! {
        res = &mut fut => panic!(
            "the handler finished before the body gate opened: {}",
            res.status()
        ),
        _ = started => {}
    }
    revoke_alice(&served.tokens, &served.policy);
    let _ = release.send(());
    let res = fut.await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    assert!(
        served
            .vault
            .reservations()
            .live_for_target(&target)
            .unwrap()
            .is_none(),
        "the revoked mutation created a reservation"
    );
}

/// M3: a wait against a lease retired before the handler parks must answer
/// 401, never a head. The fence closes the window between authentication
/// and the wait's wake source being armed: a lease retired in it must not
/// reach a reply.
#[tokio::test]
async fn m3_wait_on_a_retired_lease_is_unauthorized() {
    let served = V1::start(StorageConfig::default());
    let identity = Identity::retired_for_test();
    let res = super::log::wait(
        State(served.app.clone()),
        Extension(identity),
        Ok(Query(super::log::Wait::probe(0, Some(0)))),
    )
    .await;
    assert!(
        matches!(res, Err(Error::Unauthorized)),
        "a retired lease answered a wait"
    );
}

/// M3 protection: a parked long poll is woken by its own lease's
/// revocation signal and answers 401; the wake is the lease's, never a
/// fake head change, and a head computed after the revocation is never
/// sent.
#[tokio::test]
async fn m3_parked_long_poll_wakes_to_unauthorized_on_revocation() {
    let served = V1::start(StorageConfig::default());
    let identity = Identity::named(served.policy.authenticate(ALICE.as_bytes()).unwrap());
    let fut = super::log::wait(
        State(served.app.clone()),
        Extension(identity),
        Ok(Query(super::log::Wait::probe(0, Some(30)))),
    );
    tokio::pin!(fut);
    loop {
        tokio::select! {
            biased;
            res = &mut fut => panic!(
                "the long poll returned before its lease was revoked: {}",
                res.is_ok()
            ),
            _ = tokio::time::sleep(Duration::from_millis(5)) => {
                if served.app.db.waiting_polls() > 0 {
                    break;
                }
            }
        }
    }
    revoke_alice(&served.tokens, &served.policy);
    let res = fut.await;
    assert!(
        matches!(res, Err(Error::Unauthorized)),
        "a revoked long poll answered with a head"
    );
}

/// S1: a GC mark write whose body finishes after its lease was revoked
/// must answer 401 and never reach the plan store.
#[tokio::test]
async fn s1_gc_mark_body_finishing_after_revocation_is_unauthorized() {
    let served = V1::start(StorageConfig {
        enable_gc: true,
        gc_operators: Some(Tokens::new(Some(ALICE)).unwrap()),
        ..Default::default()
    });
    let (body, started, release) = gated(vec![0x2au8; 32]);
    let req = request(
        Method::PUT,
        &format!("/v2/gc/plans/{PLAN}/marks/0"),
        "application/octet-stream",
        32,
        &[],
        body,
    );
    let fut = call(&served.router, req);
    tokio::pin!(fut);
    tokio::select! {
        res = &mut fut => panic!(
            "the handler finished before the body gate opened: {}",
            res.status()
        ),
        _ = started => {}
    }
    revoke_alice(&served.tokens, &served.policy);
    let _ = release.send(());
    let res = fut.await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

/// S1: the checkpoint body receive is bounded by the 120 s window. A body
/// that never completes retires the request with 408 instead of parking a
/// staging reservation and a request slot forever. The clock is paused
/// only after setup; the watchdog fires in real time no matter what the
/// virtual clock believes.
#[tokio::test]
async fn s1_checkpoint_put_receive_is_bounded_by_the_window() {
    let served = V1::start(StorageConfig {
        enable_checkpoint: true,
        checkpoint_publishers: Some(Tokens::new(Some(ALICE)).unwrap()),
        ..Default::default()
    });
    // Initialize the vault and advance the log so the checkpoint
    // precondition chain reaches the body receive.
    let vault = call(
        &served.router,
        request(
            Method::PUT,
            "/v1/vault",
            "application/octet-stream",
            5,
            &[("if-none-match", "*".to_owned())],
            Body::from(b"vault".to_vec()),
        ),
    )
    .await;
    let etag = vault
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim_matches('"').to_owned());
    assert_eq!(vault.status(), StatusCode::CREATED);
    let etag = etag.unwrap();
    let appended = call(
        &served.router,
        request(
            Method::POST,
            "/v1/log",
            "application/octet-stream",
            1,
            &[("x-ssync-record-id", RECORD.to_owned())],
            Body::from(b"r".to_vec()),
        ),
    )
    .await;
    assert_eq!(appended.status(), StatusCode::CREATED);
    let prefix = hex::encode(served.app.db.checkpoint_prefix(1).await.unwrap());
    let req = request(
        Method::PUT,
        "/v1/checkpoint",
        "application/octet-stream",
        1,
        &[
            ("x-ssync-checkpoint-seq", "1".to_owned()),
            ("x-ssync-vault-etag", format!("\"{etag}\"")),
            ("x-ssync-prefix", prefix),
            ("if-none-match", "*".to_owned()),
        ],
        stalled(),
    );
    tokio::time::pause();
    let fut = call(&served.router, req);
    tokio::pin!(fut);
    let res = tokio::select! {
        res = &mut fut => res,
        _ = watchdog() => panic!("the checkpoint receive was never retired"),
    };
    assert_eq!(res.status(), StatusCode::REQUEST_TIMEOUT);
}

/// S1: the GC mark body receive is bounded by the same window.
#[tokio::test]
async fn s1_gc_mark_receive_is_bounded_by_the_window() {
    let served = V1::start(StorageConfig {
        enable_gc: true,
        gc_operators: Some(Tokens::new(Some(ALICE)).unwrap()),
        ..Default::default()
    });
    let req = request(
        Method::PUT,
        &format!("/v2/gc/plans/{PLAN}/marks/0"),
        "application/octet-stream",
        32,
        &[],
        stalled(),
    );
    tokio::time::pause();
    let fut = call(&served.router, req);
    tokio::pin!(fut);
    let res = tokio::select! {
        res = &mut fut => res,
        _ = watchdog() => panic!("the GC receive was never retired"),
    };
    assert_eq!(res.status(), StatusCode::REQUEST_TIMEOUT);
}

/// S4: a log page is materialized only against reserved reply budget. With
/// the budget drained the request waits instead of building the page; the
/// released budget completes it with the page.
#[tokio::test]
async fn s4_log_page_waits_for_the_reply_budget() {
    let served = Managed::start();
    let drain = served.app.replies.reserve(usize::MAX).await;
    let fut = call(&served.router, read("/v2/managed/log/page/0"));
    tokio::pin!(fut);
    let blocked = tokio::time::timeout(Duration::from_secs(2), &mut fut).await;
    assert!(
        blocked.is_err(),
        "the log page answered while the reply budget was drained"
    );
    drop(drain);
    let res = fut.await;
    assert_eq!(res.status(), StatusCode::OK);
}

/// S4: retained bytes are materialized only against reserved reply budget.
/// The content is reserved, staged and admitted through the production
/// routes, so the read answers the committed entry the route serves.
#[tokio::test]
async fn s4_retained_get_waits_for_the_reply_budget() {
    let served = Managed::start();
    let target = hex::encode(blake3::hash(BYTES).as_bytes());
    let (status, created) = json_of(
        call(
            &served.router,
            control(
                Method::POST,
                "/v2/managed/reservations",
                json!({"target": target, "length": BYTES.len()}),
            ),
        )
        .await,
    )
    .await;
    assert_eq!(status, 201, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();
    let reserved_generation = created["generation"].as_u64().unwrap();
    let (status, staged) = json_of(
        call(
            &served.router,
            request(
                Method::PUT,
                &format!("/v2/managed/reservations/{id}/stage"),
                "application/octet-stream",
                BYTES.len(),
                &[("x-ssync-generation", reserved_generation.to_string())],
                Body::from(BYTES.to_vec()),
            ),
        )
        .await,
    )
    .await;
    assert_eq!(status, 201, "{staged}");
    let staged_generation = staged["generation"].as_u64().unwrap();
    let (status, admitted) = json_of(
        call(
            &served.router,
            control(
                Method::POST,
                &format!("/v2/managed/reservations/{id}/admit"),
                json!({"generation": staged_generation}),
            ),
        )
        .await,
    )
    .await;
    assert!(status == 201 || status == 200, "{admitted}");
    let drain = served.app.replies.reserve(usize::MAX).await;
    let fut = call(
        &served.router,
        read(&format!("/v2/managed/retained/{target}")),
    );
    tokio::pin!(fut);
    let blocked = tokio::time::timeout(Duration::from_secs(2), &mut fut).await;
    assert!(
        blocked.is_err(),
        "the retained read answered while the reply budget was drained"
    );
    drop(drain);
    let res = fut.await;
    assert_eq!(res.status(), StatusCode::OK);
    let body = http_body_util::BodyExt::collect(res.into_body())
        .await
        .unwrap()
        .to_bytes();
    assert_eq!(body.as_ref(), BYTES);
}

// ---- post-fix fence pins ----
//
// The tests above pin the wire behaviour of the findings. These call the
// handlers directly with a lease a reload has already retired: every
// managed read answers 401 at entry, and every managed and GC mutation
// refuses before its write, whatever valid request the caller assembled.

fn refused(r: crate::error::Result<Response>, what: &str) {
    assert!(
        matches!(r, Err(Error::Unauthorized)),
        "{what} must answer a retired lease 401"
    );
}

fn retired() -> Extension<Identity> {
    Extension(Identity::retired_for_test())
}

fn headers(content_type: &str, length: usize, extra: &[(&'static str, String)]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(content_type).unwrap(),
    );
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&length.to_string()).unwrap(),
    );
    for (name, value) in extra {
        headers.insert(
            HeaderName::from_static(name),
            HeaderValue::from_str(value).unwrap(),
        );
    }
    headers
}

#[tokio::test]
async fn managed_reads_fence_a_retired_lease() {
    let served = Managed::start();
    let app = State(served.app.clone());
    refused(
        super::managed::status(
            app.clone(),
            retired(),
            axum::extract::Path(PLAN.to_string()),
        )
        .await,
        "status",
    );
    refused(
        super::managed::log_head(app.clone(), retired()).await,
        "log_head",
    );
    refused(
        super::managed::log_entry(app.clone(), retired(), axum::extract::Path("1".to_string()))
            .await,
        "log_entry",
    );
    refused(
        super::managed::log_request(
            app.clone(),
            retired(),
            axum::extract::Path(PLAN.to_string()),
        )
        .await,
        "log_request",
    );
    refused(
        super::managed::log_page(app.clone(), retired(), axum::extract::Path("0".to_string()))
            .await,
        "log_page",
    );
    refused(
        super::managed::retained_get(
            app.clone(),
            retired(),
            axum::extract::Path(PLAN.to_string()),
        )
        .await,
        "retained_get",
    );
    refused(
        super::managed::pin_get(
            app.clone(),
            retired(),
            axum::extract::Path("keep".to_string()),
        )
        .await,
        "pin_get",
    );
    refused(
        super::managed::pin_list(app.clone(), retired()).await,
        "pin_list",
    );
    refused(
        super::managed::restore_get(
            app.clone(),
            retired(),
            axum::extract::Path(PLAN.to_string()),
        )
        .await,
        "restore_get",
    );
}

#[tokio::test]
async fn managed_mutations_fence_a_retired_lease() {
    let served = Managed::start();
    let app = || State(served.app.clone());
    let json = |body: String| {
        let h = headers("application/json", body.len(), &[]);
        (h, Body::from(body))
    };
    // reserve
    let (h, b) = json(format!(r#"{{"target":"{PLAN}","length":1}}"#));
    refused(
        super::managed::reserve(app(), retired(), None, h, b).await,
        "reserve",
    );
    // stage
    refused(
        super::managed::stage(
            app(),
            retired(),
            None,
            axum::extract::Path(PLAN.to_string()),
            headers(
                "application/octet-stream",
                1,
                &[("x-ssync-generation", "1".to_string())],
            ),
            Body::from(vec![0u8; 1]),
        )
        .await,
        "stage",
    );
    // renew and admit
    let (h, b) = json(r#"{"generation":1}"#.to_string());
    refused(
        super::managed::renew(
            app(),
            retired(),
            None,
            axum::extract::Path(PLAN.to_string()),
            h,
            b,
        )
        .await,
        "renew",
    );
    let (h, b) = json(r#"{"generation":1}"#.to_string());
    refused(
        super::managed::admit(
            app(),
            retired(),
            None,
            axum::extract::Path(PLAN.to_string()),
            h,
            b,
        )
        .await,
        "admit",
    );
    // seal
    let (h, b) = json("{}".to_string());
    refused(
        super::managed::seal(app(), retired(), None, h, b).await,
        "seal",
    );
    // reclaim
    let (h, b) = json(format!(r#"{{"request_id":"{PLAN}"}}"#));
    refused(
        super::managed::reclaim(
            app(),
            retired(),
            None,
            axum::extract::Path(PLAN.to_string()),
            h,
            b,
        )
        .await,
        "reclaim",
    );
    // abort
    let (h, b) = json(r#"{"generation":1}"#.to_string());
    refused(
        super::managed::abort(
            app(),
            retired(),
            None,
            axum::extract::Path(PLAN.to_string()),
            h,
            b,
        )
        .await,
        "abort",
    );
    // append
    refused(
        super::managed::append(
            app(),
            retired(),
            None,
            headers(
                "application/octet-stream",
                1,
                &[
                    ("x-ssync-request", PLAN.to_string()),
                    ("x-ssync-reservation", PLAN.to_string()),
                    ("x-ssync-generation", "1".to_string()),
                ],
            ),
            Body::from(vec![0u8; 1]),
        )
        .await,
        "append",
    );
    // pin_set and pin_delete
    let (h, b) = json(format!(r#"{{"target":"{PLAN}"}}"#));
    refused(
        super::managed::pin_set(
            app(),
            retired(),
            None,
            axum::extract::Path("keep".to_string()),
            h,
            b,
        )
        .await,
        "pin_set",
    );
    refused(
        super::managed::pin_delete(
            app(),
            retired(),
            None,
            axum::extract::Path("keep".to_string()),
        )
        .await,
        "pin_delete",
    );
    // restore_register and restore_complete
    let (h, b) = json(format!(r#"{{"request_id":"{PLAN}","targets":["{PLAN}"]}}"#));
    refused(
        super::managed::restore_register(app(), retired(), None, h, b).await,
        "restore_register",
    );
    let (h, b) = json("{}".to_string());
    refused(
        super::managed::restore_complete(
            app(),
            retired(),
            None,
            axum::extract::Path(PLAN.to_string()),
            h,
            b,
        )
        .await,
        "restore_complete",
    );
}

#[tokio::test]
async fn gc_mutations_fence_a_retired_lease() {
    let served = V1::start(StorageConfig {
        enable_gc: true,
        gc_operators: Some(Tokens::new(Some(ALICE)).unwrap()),
        ..Default::default()
    });
    let auth = [("authorization", format!("Bearer {ALICE}"))];
    // create_plan refuses at its lease check before any body is read.
    refused(
        super::gc::create_plan(
            State(served.app.clone()),
            retired(),
            None,
            headers("application/json", 0, &auth),
            Body::empty(),
        )
        .await,
        "create_plan",
    );
    refused(
        super::gc::put_marks(
            State(served.app.clone()),
            retired(),
            None,
            axum::extract::Path((PLAN.to_string(), "0".to_string())),
            headers("application/octet-stream", 32, &auth),
            Body::from(vec![0u8; 32]),
        )
        .await,
        "put_marks",
    );
    let body = format!(r#"{{"pages":0,"ids":0,"digest":"{PLAN}"}}"#);
    let h = headers("application/json", body.len(), &auth);
    refused(
        super::gc::seal_plan(
            State(served.app.clone()),
            retired(),
            None,
            axum::extract::Path(PLAN.to_string()),
            h,
            Body::from(body),
        )
        .await,
        "seal_plan",
    );
    let body = format!(r#"{{"manifest_digest":"{PLAN}","request_id":"{PLAN}"}}"#);
    let mut h = headers("application/json", body.len(), &auth);
    h.insert(
        header::IF_MATCH,
        HeaderValue::from_str(&format!("\"{PLAN}\"")).unwrap(),
    );
    refused(
        super::gc::sweep_plan(
            State(served.app.clone()),
            retired(),
            None,
            axum::extract::Path(PLAN.to_string()),
            h,
            Body::from(body),
        )
        .await,
        "sweep_plan",
    );
}

#[tokio::test]
async fn checkpoint_reads_fence_a_retired_lease() {
    let served = V1::start(StorageConfig {
        enable_checkpoint: true,
        checkpoint_publishers: Some(Tokens::new(Some(ALICE)).unwrap()),
        ..Default::default()
    });
    refused(
        super::checkpoint::get(State(served.app.clone()), retired()).await,
        "checkpoint get",
    );
}
