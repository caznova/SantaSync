//! Exactly one `request_end` per authenticated request (Q2 review finding
//! S2). A refusal decided between authentication and the handler — limits
//! admission, framing and header validation, a disabled extension, the role
//! decision — is recorded with the reply's status and nothing from the
//! request itself. The production routers run in-process: a real store in a
//! tempdir, an injected audit recorder and limiter, and no listener.

use std::{
    io::Write,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::Request,
    http::{HeaderMap, HeaderValue, Method},
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};

use super::{App, ManagedApp, managed_router, router};
use crate::{Ops, StorageConfig, audit::Audit, auth::Policy, limits};

const ALICE: &str = "ALICE-unit-audit-named-bearer-0123456789_abcdefghij";
const BOB: &str = "BOB-unit-audit-named-bearer-9876543210_hgfedcba-xyz";
const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// Named credentials, so every event names a configured alias and role.
fn named(temp: &Path) -> Policy {
    let file = temp.join("tokens");
    std::fs::write(
        &file,
        format!("ssync-named-tokens 1\nrevision 1\nalice rw {ALICE}\nbob ro {BOB}\n"),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&file).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o600);
    std::fs::set_permissions(&file, permissions).unwrap();
    Policy::Named(crate::auth::NamedPolicy::load(&file).unwrap())
}

/// In-memory audit sink. The sink thread drops it after draining the closed
/// channel, so a test can wait for a complete stream instead of sleeping.
struct Sink {
    lines: Arc<Mutex<Vec<String>>>,
    drained: Arc<AtomicBool>,
}

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.lines
            .lock()
            .unwrap()
            .push(String::from_utf8_lossy(buf).into_owned());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        self.drained.store(true, Ordering::SeqCst);
    }
}

struct Stream {
    lines: Arc<Mutex<Vec<String>>>,
    drained: Arc<AtomicBool>,
}

impl Stream {
    fn start() -> (Arc<Audit>, Self) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let drained = Arc::new(AtomicBool::new(false));
        let audit = Arc::new(Audit::start(Box::new(Sink {
            lines: lines.clone(),
            drained: drained.clone(),
        })));
        (audit, Self { lines, drained })
    }

    /// Waits until the sink thread has drained the closed channel and
    /// returns every line it wrote, in order. A handle left alive fails the
    /// test instead of hanging it.
    async fn lines(self) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(20);
        tokio::task::spawn_blocking(move || {
            while !self.drained.load(Ordering::SeqCst) {
                assert!(
                    Instant::now() < deadline,
                    "the audit sink never drained: an audit handle is still alive"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            self.lines
                .lock()
                .unwrap()
                .iter()
                .flat_map(|line| line.split('\n'))
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .await
        .expect("the audit drain task panicked")
    }
}

fn recorder(audit: bool) -> (Option<Arc<Audit>>, Option<Stream>) {
    if !audit {
        return (None, None);
    }
    let (audit, stream) = Stream::start();
    (Some(audit), Some(stream))
}

/// One in-process server: the production router over a real store, with the
/// audit recorder and the limiter injected directly. Nothing listens.
struct Server {
    router: Router,
    audit: Option<Arc<Audit>>,
    stream: Option<Stream>,
    /// The journal worker's close signal; a managed store has none.
    journal: Vec<crate::db::Closed>,
    temp: tempfile::TempDir,
    _released: Option<tokio::sync::watch::Sender<()>>,
}

impl Server {
    /// Closes the store and the audit stream — router first, so no handle
    /// outlives them — and returns every audit line in emission order.
    async fn close(self) -> Vec<String> {
        let Self {
            router,
            audit,
            stream,
            journal,
            temp,
            _released,
        } = self;
        drop(router);
        drop(audit);
        for closed in journal {
            tokio::time::timeout(Duration::from_secs(20), closed)
                .await
                .expect("the journal worker never closed")
                .unwrap();
        }
        drop(temp);
        drop(_released);
        match stream {
            Some(stream) => stream.lines().await,
            None => Vec::new(),
        }
    }
}

/// A v1 vault with caller-chosen storage extension flags.
fn v1_with_config(
    config: StorageConfig,
    limiter: Option<Arc<limits::Limiter>>,
    audit: bool,
) -> Server {
    let temp = tempfile::tempdir().unwrap();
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
    let (audit, stream) = recorder(audit);
    let ops = Arc::new(Ops {
        limiter,
        audit: audit.clone(),
        stats_extended: false,
        watermark: None,
        scrub: Arc::new(crate::scrub::Scrub::new(false, 0).with_packs(blobs.packs())),
    });
    let app = App::new(
        named(temp.path()),
        config,
        checkpoint,
        gc,
        Arc::new(crate::gc::ActiveUploads::default()),
        blobs,
        db,
        ops,
    );
    Server {
        router: router(app),
        audit,
        stream,
        journal: vec![closed],
        temp,
        _released: Some(released),
    }
}

/// A v1 vault with every storage extension disabled (checkpoint and GC are
/// off, which two refusals below depend on).
fn v1(limiter: Option<Arc<limits::Limiter>>, audit: bool) -> Server {
    v1_with_config(StorageConfig::default(), limiter, audit)
}

/// A new managed-format store.
fn managed(limiter: Option<Arc<limits::Limiter>>, audit: bool) -> Server {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("managed-store");
    crate::managed::init(&root).unwrap();
    let (audit, stream) = recorder(audit);
    let ops = Arc::new(Ops {
        limiter,
        audit: audit.clone(),
        stats_extended: false,
        watermark: None,
        scrub: Arc::new(crate::scrub::Scrub::new(false, 0)),
    });
    let app = ManagedApp {
        policy: named(temp.path()),
        ops,
        vault: crate::vault::Vault::open(&root).unwrap(),
        replies: crate::reply::Budget::default(),
    };
    Server {
        router: managed_router(app),
        audit,
        stream,
        journal: Vec::new(),
        temp,
        _released: None,
    }
}

fn default_limits() -> Arc<limits::Limiter> {
    limits::Limiter::new(crate::opsconfig::Limits::default())
}

#[derive(Debug, PartialEq)]
struct Reply {
    status: u16,
    headers: HeaderMap,
    body: Bytes,
}

/// Drives one request through the router in-process (no socket) and drains
/// the reply, which is also what completes a deferred `request_end`.
async fn send(router: &Router, request: Request<Body>) -> Reply {
    use hyper::service::Service;
    // The same glue the listener wraps around the router; it drives the
    // router's readiness itself, so no transport is involved.
    let service = hyper_util::service::TowerToHyperService::new(router.clone());
    let response = service.call(request).await.unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        headers,
        body,
    }
}

fn request(
    method: Method,
    uri: &str,
    token: &str,
    headers: &[(&'static str, String)],
) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    for (name, value) in headers {
        builder = builder.header(*name, value.as_str());
    }
    builder.body(Body::empty()).unwrap()
}

fn parse(lines: &[String]) -> Vec<Value> {
    lines
        .iter()
        .map(|line| serde_json::from_str(line).expect("audit lines are JSON"))
        .collect()
}

/// The `request_end` events, in emission order.
fn ends(events: &[Value]) -> Vec<&Value> {
    events
        .iter()
        .filter(|event| event["event"] == "request_end")
        .collect()
}

/// The documented shape of one `request_end`: the request id, route, alias,
/// role, status, outcome and elapsed time — and nothing else.
fn assert_end(
    event: &Value,
    request: u64,
    route: &str,
    principal: &str,
    role: &str,
    status: u16,
    outcome: &str,
) {
    assert!(event["elapsed_ms"].is_u64(), "{event}");
    let mut event = event.clone();
    event.as_object_mut().unwrap().remove("elapsed_ms");
    assert_eq!(
        event,
        json!({
            "schema": "ssync.audit.v1",
            "event": "request_end",
            "request": request,
            "route": route,
            "principal": principal,
            "role": role,
            "status": status,
            "outcome": outcome,
        })
    );
}

/// One refusal an authenticated request can meet before its handler runs:
/// how to build it, and what the reply and the request's single
/// `request_end` must say.
struct Case {
    name: &'static str,
    limits: bool,
    request: fn() -> Request<Body>,
    status: u16,
    route: &'static str,
    principal: &'static str,
    role: &'static str,
}

fn v1_refusals() -> Vec<Case> {
    vec![
        Case {
            name: "upload without Content-Length, limits on",
            limits: true,
            request: || request(Method::PUT, "/v1/vault", ALICE, &[]),
            status: 411,
            route: "vault_put",
            principal: "alice",
            role: "rw",
        },
        Case {
            name: "upload with a non-numeric Content-Length, limits on",
            limits: true,
            request: || {
                request(
                    Method::PUT,
                    &format!("/v1/blobs/{ID}"),
                    ALICE,
                    &[("content-length", "abc".to_owned())],
                )
            },
            status: 400,
            route: "blob_put",
            principal: "alice",
            role: "rw",
        },
        Case {
            name: "upload with an undecodable Content-Length, limits on",
            limits: true,
            request: || {
                Request::builder()
                    .method(Method::PUT)
                    .uri("/v1/vault")
                    .header("authorization", format!("Bearer {ALICE}"))
                    .header("content-length", HeaderValue::from_bytes(&[0xff]).unwrap())
                    .body(Body::empty())
                    .unwrap()
            },
            status: 400,
            route: "vault_put",
            principal: "alice",
            role: "rw",
        },
        Case {
            name: "write to the disabled checkpoint route",
            limits: false,
            request: || request(Method::PUT, "/v1/checkpoint", ALICE, &[]),
            status: 404,
            route: "checkpoint_put",
            principal: "alice",
            role: "rw",
        },
        Case {
            name: "write to a disabled GC route",
            limits: false,
            request: || request(Method::POST, "/v2/gc/plans", ALICE, &[]),
            status: 404,
            route: "gc_plan",
            principal: "alice",
            role: "rw",
        },
        Case {
            name: "chunked request",
            limits: false,
            request: || {
                request(
                    Method::GET,
                    "/v1/log/head",
                    ALICE,
                    &[("transfer-encoding", "chunked".to_owned())],
                )
            },
            status: 411,
            route: "log_head",
            principal: "alice",
            role: "rw",
        },
        Case {
            name: "compressed request",
            limits: false,
            request: || {
                request(
                    Method::GET,
                    "/v1/log/head",
                    ALICE,
                    &[("content-encoding", "gzip".to_owned())],
                )
            },
            status: 400,
            route: "log_head",
            principal: "alice",
            role: "rw",
        },
        Case {
            name: "invalid device label",
            limits: false,
            request: || {
                request(
                    Method::GET,
                    "/v1/log/head",
                    ALICE,
                    &[("x-ssync-device", "has spaces!".to_owned())],
                )
            },
            status: 400,
            route: "log_head",
            principal: "alice",
            role: "rw",
        },
        Case {
            name: "repeated request header",
            limits: false,
            request: || {
                request(
                    Method::GET,
                    "/v1/log/head",
                    ALICE,
                    &[
                        ("x-ssync-device", "one".to_owned()),
                        ("x-ssync-device", "two".to_owned()),
                    ],
                )
            },
            status: 400,
            route: "log_head",
            principal: "alice",
            role: "rw",
        },
        Case {
            name: "read-only credential on a write route",
            limits: false,
            request: || request(Method::PUT, "/v1/vault", BOB, &[]),
            status: 403,
            route: "vault_put",
            principal: "bob",
            role: "ro",
        },
    ]
}

/// Every case is sent to two otherwise identical servers, audit off and
/// audit on: the reply must be the same bytes, and the audit-on server must
/// record the request exactly once.
async fn assert_every_refusal_is_recorded_once(
    server: impl Fn(Option<Arc<limits::Limiter>>, bool) -> Server,
    cases: Vec<Case>,
) {
    let mut failures = Vec::new();
    for case in cases {
        let plain = server(case.limits.then(default_limits), false);
        let control = send(&plain.router, (case.request)()).await;
        plain.close().await;
        let audited = server(case.limits.then(default_limits), true);
        let reply = send(&audited.router, (case.request)()).await;
        let lines = audited.close().await;
        if reply != control || reply.status != case.status {
            failures.push(format!(
                "{}: reply {:?}, control {:?}",
                case.name, reply, control
            ));
            continue;
        }
        let events = parse(&lines);
        let ends = ends(&events);
        if ends.len() != 1 {
            failures.push(format!(
                "{}: status {} but {} request_end events in {lines:?}",
                case.name,
                reply.status,
                ends.len()
            ));
            continue;
        }
        let mut expected = json!({
            "schema": "ssync.audit.v1",
            "event": "request_end",
            "request": 0,
            "route": case.route,
            "principal": case.principal,
            "role": case.role,
            "status": case.status,
            "outcome": "pre_entry_denied",
        });
        expected["elapsed_ms"] = ends[0]["elapsed_ms"].clone();
        if !ends[0]["elapsed_ms"].is_u64() || ends[0] != &expected {
            failures.push(format!(
                "{}: expected {expected}, got {}",
                case.name, ends[0]
            ));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

#[tokio::test]
async fn every_authenticated_v1_refusal_emits_exactly_one_request_end() {
    assert_every_refusal_is_recorded_once(v1, v1_refusals()).await;
}

fn managed_refusals() -> Vec<Case> {
    vec![
        Case {
            name: "reservation without Content-Length, limits on",
            limits: true,
            request: || request(Method::POST, "/v2/managed/reservations", ALICE, &[]),
            status: 411,
            route: "managed_reserve",
            principal: "alice",
            role: "rw",
        },
        Case {
            name: "stage with a non-numeric Content-Length, limits on",
            limits: true,
            request: || {
                request(
                    Method::PUT,
                    "/v2/managed/reservations/1/stage",
                    ALICE,
                    &[("content-length", "abc".to_owned())],
                )
            },
            status: 400,
            route: "managed_stage",
            principal: "alice",
            role: "rw",
        },
        Case {
            name: "invalid device label",
            limits: false,
            request: || {
                request(
                    Method::GET,
                    "/v2/managed/log/head",
                    ALICE,
                    &[("x-ssync-device", "has spaces!".to_owned())],
                )
            },
            status: 400,
            route: "managed_log_head",
            principal: "alice",
            role: "rw",
        },
        Case {
            name: "read-only credential on a write route",
            limits: false,
            request: || request(Method::POST, "/v2/managed/log", BOB, &[]),
            status: 403,
            route: "managed_append",
            principal: "bob",
            role: "ro",
        },
    ]
}

#[tokio::test]
async fn every_authenticated_managed_refusal_emits_exactly_one_request_end() {
    assert_every_refusal_is_recorded_once(managed, managed_refusals()).await;
}

/// Served and refused requests alternate on one server: every consumed
/// request id ends in exactly one event, in order, with no gap and no
/// repeat.
async fn assert_ids_run_unbroken(server: Server, requests: [fn() -> Request<Body>; 8]) {
    let mut statuses = Vec::new();
    for make in &requests {
        statuses.push(send(&server.router, make()).await.status);
    }
    let lines = server.close().await;
    let events = parse(&lines);
    let ends = ends(&events);
    let ids: Vec<u64> = ends
        .iter()
        .map(|event| event["request"].as_u64().unwrap())
        .collect();
    assert_eq!(
        ids,
        (0..requests.len() as u64).collect::<Vec<_>>(),
        "{lines:?}"
    );
    assert_eq!(statuses, [200, 411, 400, 200, 404, 403, 411, 200]);
}

#[tokio::test]
async fn v1_request_ids_run_through_refusals_without_gaps_or_repeats() {
    let server = v1(Some(default_limits()), true);
    assert_ids_run_unbroken(
        server,
        [
            || request(Method::GET, "/v1/log/head", ALICE, &[]),
            || request(Method::PUT, "/v1/vault", ALICE, &[]),
            || {
                request(
                    Method::GET,
                    "/v1/log/head",
                    BOB,
                    &[("x-ssync-device", "has spaces!".to_owned())],
                )
            },
            || request(Method::GET, "/v1/log/head", BOB, &[]),
            || {
                request(
                    Method::PUT,
                    "/v1/checkpoint",
                    ALICE,
                    &[("content-length", "0".to_owned())],
                )
            },
            || request(Method::PUT, "/v1/vault", BOB, &[]),
            || {
                request(
                    Method::GET,
                    "/v1/log/head",
                    ALICE,
                    &[("transfer-encoding", "chunked".to_owned())],
                )
            },
            || request(Method::GET, "/v1/log/head", ALICE, &[]),
        ],
    )
    .await;
}

#[tokio::test]
async fn managed_request_ids_run_through_refusals_without_gaps_or_repeats() {
    let server = managed(Some(default_limits()), true);
    assert_ids_run_unbroken(
        server,
        [
            || request(Method::GET, "/v2/managed/log/head", ALICE, &[]),
            || request(Method::POST, "/v2/managed/reservations", ALICE, &[]),
            || {
                request(
                    Method::GET,
                    "/v2/managed/log/head",
                    ALICE,
                    &[("x-ssync-device", "has spaces!".to_owned())],
                )
            },
            || request(Method::GET, "/v2/managed/log/head", BOB, &[]),
            || request(Method::GET, "/v2/managed/log/entries/9", ALICE, &[]),
            || request(Method::POST, "/v2/managed/log", BOB, &[]),
            || {
                request(
                    Method::GET,
                    "/v2/managed/log/head",
                    ALICE,
                    &[("transfer-encoding", "chunked".to_owned())],
                )
            },
            || request(Method::GET, "/v2/managed/log/head", ALICE, &[]),
        ],
    )
    .await;
}

/// A refusal caused by request material records the decision, never the
/// material: no bearer, no header value, no path segment and no query.
#[tokio::test]
async fn refusal_events_carry_no_request_material() {
    const MARKER: &str = "s3cret-marker";
    let server = v1(None, true);
    let mut statuses = Vec::new();
    let requests: [fn() -> Request<Body>; 2] = [
        || {
            request(
                Method::GET,
                &format!("/v1/log/head?{MARKER}=1"),
                ALICE,
                &[("x-ssync-device", format!("{MARKER} label!"))],
            )
        },
        || {
            request(
                Method::PUT,
                &format!("/v1/blobs/{MARKER}?{MARKER}=2"),
                ALICE,
                &[("content-encoding", MARKER.to_owned())],
            )
        },
    ];
    for make in &requests {
        statuses.push(send(&server.router, make()).await.status);
    }
    let lines = server.close().await;
    assert_eq!(statuses, [400, 400]);
    let text = lines.join("");
    assert!(!text.contains(MARKER), "{text}");
    assert!(!text.contains(ALICE), "{text}");
    let events = parse(&lines);
    let ends = ends(&events);
    assert_eq!(ends.len(), 2, "{lines:?}");
    assert_end(
        ends[0],
        0,
        "log_head",
        "alice",
        "rw",
        400,
        "pre_entry_denied",
    );
    assert_end(
        ends[1],
        1,
        "blob_put",
        "alice",
        "rw",
        400,
        "pre_entry_denied",
    );
}

/// A clock that never advances: a bucket of one admits the first request
/// and refuses the second, whatever the test's timing.
struct Frozen(Instant);

impl limits::Clock for Frozen {
    fn now(&self) -> Instant {
        self.0
    }
}

/// The limiter refusal was recorded before but without a status, unlike the
/// role refusal beside it.
#[tokio::test]
async fn a_limiter_refusal_emits_exactly_one_request_end_with_its_status() {
    let limiter = limits::Limiter::with_clock(
        crate::opsconfig::Limits {
            request_burst: 1,
            ..crate::opsconfig::Limits::default()
        },
        Arc::new(Frozen(Instant::now())),
    );
    let server = v1(Some(limiter), true);
    let first = send(
        &server.router,
        request(Method::GET, "/v1/log/head", ALICE, &[]),
    )
    .await;
    let second = send(
        &server.router,
        request(Method::GET, "/v1/log/head", ALICE, &[]),
    )
    .await;
    assert_eq!((first.status, second.status), (200, 429));
    // A served request is recorded once too: the hand-over to the handler
    // adds no second event.
    let lines = server.close().await;
    let events = parse(&lines);
    let ends = ends(&events);
    assert_eq!(ends.len(), 2, "{lines:?}");
    assert_end(ends[0], 0, "log_head", "alice", "rw", 200, "completed");
    assert_end(
        ends[1],
        1,
        "log_head",
        "alice",
        "rw",
        429,
        "pre_entry_denied",
    );
}

const PLAN: &str = "0123456789abcdef0123456789abcdef";

fn hold_upload_permit(limiter: &limits::Limiter) -> limits::Permit {
    match limiter.admit(999, limits::Class::Upload) {
        limits::Admission::Allowed(permit) => permit,
        limits::Admission::UploadBusy => panic!("expected upload permit, got UploadBusy"),
        limits::Admission::Refused { retry_after } => {
            panic!("expected upload permit, got Refused(retry_after={retry_after})")
        }
    }
}

fn unauthenticated(method: Method, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .unwrap()
}

/// Q2 S3: Disabled checkpoint and GC write routes are not uploads.
/// With limits on, missing/invalid Content-Length and upload-concurrency
/// saturation still return 404 (matching limits-off and unknown routes),
/// never 411/400/429 upload_busy, and each emits exactly one `request_end`.
#[tokio::test]
async fn disabled_extension_writes_ignore_upload_prechecks_and_upload_cap() {
    let routes: [(Method, String, &'static str); 5] = [
        (Method::PUT, "/v1/checkpoint".to_owned(), "checkpoint_put"),
        (Method::POST, "/v2/gc/plans".to_owned(), "gc_plan"),
        (
            Method::PUT,
            format!("/v2/gc/plans/{PLAN}/marks/0"),
            "gc_mark",
        ),
        (Method::POST, format!("/v2/gc/plans/{PLAN}/seal"), "gc_seal"),
        (
            Method::POST,
            format!("/v2/gc/plans/{PLAN}/sweep"),
            "gc_sweep",
        ),
    ];

    // 1. Limits-off vs limits-on parity without Content-Length and with
    //    invalid Content-Length, plus unknown-route parity.
    for (method, uri, route_name) in &routes {
        for headers in [vec![], vec![("content-length", "abc".to_owned())]] {
            let plain = v1(None, false);
            let control = send(&plain.router, request(method.clone(), uri, ALICE, &headers)).await;
            plain.close().await;

            let limiter = limits::Limiter::with_clock(
                crate::opsconfig::Limits {
                    request_burst: 4,
                    uploads_per_credential: 1,
                    uploads_global: 1,
                    ..crate::opsconfig::Limits::default()
                },
                Arc::new(Frozen(Instant::now())),
            );
            // Saturate the global upload cap on an unrelated slot so Alice's
            // request bucket is untouched while zero upload slots remain.
            let _held = hold_upload_permit(&limiter);
            assert_eq!(limiter.active_uploads(), 1);

            let server = v1(Some(limiter.clone()), true);
            let reply = send(
                &server.router,
                request(method.clone(), uri, ALICE, &headers),
            )
            .await;
            assert_eq!(reply, control, "{method} {uri} {headers:?}");
            assert_eq!(reply.status, 404, "{method} {uri} {headers:?}");
            assert_eq!(limiter.upload_rejections_total(), 0);
            assert_eq!(limiter.rate_rejections_total(), 0);
            assert_eq!(limiter.active_uploads(), 1);

            let lines = server.close().await;
            let events = parse(&lines);
            let ends = ends(&events);
            assert_eq!(ends.len(), 1, "{lines:?}");
            assert_end(
                ends[0],
                0,
                route_name,
                "alice",
                "rw",
                404,
                "pre_entry_denied",
            );
        }
    }

    // 2. Unauthenticated requests to disabled checkpoint/GC routes still
    //    authenticate first (401, or 429 on denial-budget exhaustion).
    let limiter = limits::Limiter::with_clock(
        crate::opsconfig::Limits {
            auth_denial_burst: 1,
            ..crate::opsconfig::Limits::default()
        },
        Arc::new(Frozen(Instant::now())),
    );
    let server = v1(Some(limiter.clone()), true);
    let r1 = send(
        &server.router,
        unauthenticated(Method::PUT, "/v1/checkpoint"),
    )
    .await;
    let r2 = send(
        &server.router,
        unauthenticated(Method::POST, "/v2/gc/plans"),
    )
    .await;
    assert_eq!(r1.status, 401);
    assert_eq!(r2.status, 429);
    assert_eq!(
        r2.headers.get("connection").and_then(|v| v.to_str().ok()),
        Some("close")
    );
    assert_eq!(limiter.rate_rejections_total(), 1);
    assert_eq!(limiter.upload_rejections_total(), 0);
    server.close().await;
}

/// Q2 S3: Disabled checkpoint/GC routes still participate in authenticated
/// `Class::Request` rate limiting (matching unknown routes): they spend one
/// request token on admission, return 429 rate_limited when the request
/// bucket is exhausted, precede RO 403, and emit exactly one `request_end`.
#[tokio::test]
async fn disabled_extension_routes_spend_request_tokens_and_honor_rate_limits() {
    let limiter = limits::Limiter::with_clock(
        crate::opsconfig::Limits {
            request_burst: 2,
            uploads_per_credential: 1,
            uploads_global: 1,
            ..crate::opsconfig::Limits::default()
        },
        Arc::new(Frozen(Instant::now())),
    );
    // Saturate upload slots so any accidental Class::Upload classification
    // would surface as 429 upload_busy.
    let _held = hold_upload_permit(&limiter);
    let server = v1(Some(limiter.clone()), true);

    // Alice (rw): two disabled writes spend 2 request tokens -> 404, 404;
    // third request (even GET /v1/log/head or disabled GC) -> 429 rate_limited.
    let a1 = send(
        &server.router,
        request(Method::PUT, "/v1/checkpoint", ALICE, &[]),
    )
    .await;
    let a2 = send(
        &server.router,
        request(Method::POST, "/v2/gc/plans", ALICE, &[]),
    )
    .await;
    let a3 = send(
        &server.router,
        request(Method::POST, "/v2/gc/plans", ALICE, &[]),
    )
    .await;
    let a4 = send(
        &server.router,
        request(Method::GET, "/v1/log/head", ALICE, &[]),
    )
    .await;
    // Bob (ro): disabled checkpoint/GC write is 404 before RO 403, and
    // spends 1 request token per call; 3rd call hits 429 rate_limited.
    let b1 = send(
        &server.router,
        request(Method::PUT, "/v1/checkpoint", BOB, &[]),
    )
    .await;
    let b2 = send(
        &server.router,
        request(Method::POST, "/v2/gc/plans", BOB, &[]),
    )
    .await;
    let b3 = send(
        &server.router,
        request(Method::GET, "/v1/checkpoint", BOB, &[]),
    )
    .await;

    assert_eq!(a1.status, 404);
    assert_eq!(a2.status, 404);
    assert_eq!(a3.status, 429);
    assert_eq!(a4.status, 429);
    assert_eq!(b1.status, 404);
    assert_eq!(b2.status, 404);
    assert_eq!(b3.status, 429);
    for r in [&a3, &a4, &b3] {
        let body: Value = serde_json::from_slice(&r.body).unwrap();
        assert_eq!(body["error"]["code"], json!("rate_limited"));
    }
    assert_eq!(limiter.upload_rejections_total(), 0);
    assert_eq!(limiter.rate_rejections_total(), 3);

    let lines = server.close().await;
    let events = parse(&lines);
    let ends = ends(&events);
    assert_eq!(ends.len(), 7, "{lines:?}");
    assert_end(
        ends[0],
        0,
        "checkpoint_put",
        "alice",
        "rw",
        404,
        "pre_entry_denied",
    );
    assert_end(
        ends[1],
        1,
        "gc_plan",
        "alice",
        "rw",
        404,
        "pre_entry_denied",
    );
    assert_end(
        ends[2],
        2,
        "gc_plan",
        "alice",
        "rw",
        429,
        "pre_entry_denied",
    );
    assert_end(
        ends[3],
        3,
        "log_head",
        "alice",
        "rw",
        429,
        "pre_entry_denied",
    );
    assert_end(
        ends[4],
        4,
        "checkpoint_put",
        "bob",
        "ro",
        404,
        "pre_entry_denied",
    );
    assert_end(ends[5], 5, "gc_plan", "bob", "ro", 404, "pre_entry_denied");
    assert_end(
        ends[6],
        6,
        "checkpoint_get",
        "bob",
        "ro",
        429,
        "pre_entry_denied",
    );
}

/// Q2 S3 enabled-route controls: when checkpoint and GC are enabled, their
/// write routes remain `Class::Upload` for `rw` credentials (411 without
/// Content-Length, 429 upload_busy on saturation with zero request-token
/// debit, handler 404 for non-publisher/non-operator once admitted), while
/// `ro` credentials still receive 403 forbidden without hitting upload checks.
#[tokio::test]
async fn enabled_extension_writes_retain_upload_admission_and_role_controls() {
    let config = StorageConfig {
        enable_checkpoint: true,
        checkpoint_publishers: Some(
            crate::auth::Tokens::new(["PUBLISHER-only-token-0123456789abcdef"]).unwrap(),
        ),
        enable_gc: true,
        gc_operators: Some(
            crate::auth::Tokens::new(["GC-OPERATOR-only-token-0123456789abcd"]).unwrap(),
        ),
        ..StorageConfig::default()
    };

    for (method, uri, route_name) in [
        (Method::PUT, "/v1/checkpoint", "checkpoint_put"),
        (Method::POST, "/v2/gc/plans", "gc_plan"),
    ] {
        let limiter = limits::Limiter::with_clock(
            crate::opsconfig::Limits {
                request_burst: 1,
                uploads_per_credential: 1,
                uploads_global: 1,
                ..crate::opsconfig::Limits::default()
            },
            Arc::new(Frozen(Instant::now())),
        );
        let held = hold_upload_permit(&limiter);
        let server = v1_with_config(config.clone(), Some(limiter.clone()), true);

        // 1. Missing Content-Length -> 411, spends 0 request tokens.
        let r_len = send(&server.router, request(method.clone(), uri, ALICE, &[])).await;
        assert_eq!(r_len.status, 411, "{method} {uri}");
        assert_eq!(limiter.upload_rejections_total(), 0);
        assert_eq!(limiter.rate_rejections_total(), 0);

        // 2. With Content-Length while upload cap is saturated -> 429 upload_busy,
        //    spends 0 request tokens (S1 invariant).
        let r_busy = send(
            &server.router,
            request(
                method.clone(),
                uri,
                ALICE,
                &[("content-length", "0".to_owned())],
            ),
        )
        .await;
        assert_eq!(r_busy.status, 429, "{method} {uri}");
        let busy_body: Value = serde_json::from_slice(&r_busy.body).unwrap();
        assert_eq!(busy_body["error"]["code"], json!("upload_busy"));
        assert_eq!(limiter.upload_rejections_total(), 1);
        assert_eq!(limiter.rate_rejections_total(), 0);

        // 3. Release upload cap: Alice still has her 1 request token, enters
        //    handler, and as a non-publisher/non-operator gets handler 404.
        drop(held);
        let r_admitted = send(
            &server.router,
            request(
                method.clone(),
                uri,
                ALICE,
                &[("content-length", "0".to_owned())],
            ),
        )
        .await;
        assert_eq!(r_admitted.status, 404, "{method} {uri}");
        // Alice's single request token is now spent: next request is 429 rate_limited.
        let r_after = send(
            &server.router,
            request(Method::GET, "/v1/log/head", ALICE, &[]),
        )
        .await;
        assert_eq!(r_after.status, 429, "{method} {uri}");
        assert_eq!(limiter.rate_rejections_total(), 1);

        // 4. Bob (ro) on enabled write route without Content-Length -> 403
        //    forbidden (not 411 or 429 upload_busy).
        let r_ro = send(&server.router, request(method.clone(), uri, BOB, &[])).await;
        assert_eq!(r_ro.status, 403, "{method} {uri}");

        let lines = server.close().await;
        let events = parse(&lines);
        let ends = ends(&events);
        assert_eq!(ends.len(), 5, "{lines:?}");
        assert_end(
            ends[0],
            0,
            route_name,
            "alice",
            "rw",
            411,
            "pre_entry_denied",
        );
        assert_end(
            ends[1],
            1,
            route_name,
            "alice",
            "rw",
            429,
            "pre_entry_denied",
        );
        assert_end(ends[2], 2, route_name, "alice", "rw", 404, "completed");
        assert_end(
            ends[3],
            3,
            "log_head",
            "alice",
            "rw",
            429,
            "pre_entry_denied",
        );
        assert_end(ends[4], 4, route_name, "bob", "ro", 403, "pre_entry_denied");
    }
}
