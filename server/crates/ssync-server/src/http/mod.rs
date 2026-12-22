mod batch;
mod blob;
mod checkpoint;
mod devices;
mod gc;
mod log;
mod managed;
mod read_body;

#[cfg(test)]
mod audit_tests;
#[cfg(test)]
mod revocation_tests;

pub(crate) use managed::{ManagedApp, managed_router};

use crate::spool::Spool;

use axum::{
    Extension, Json, Router,
    body::{Body, Bytes},
    extract::{MatchedPath, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use serde_json::{Value, json};

use crate::{
    App,
    db::MAX_VAULT,
    error::{Error, Result},
    limits,
};

use http_body::Body as _;

/// The in-flight upload permit acquired by `authorize` when limits are on.
/// Upload handlers must extract this and keep the binding alive for the whole
/// handler (including the awaited storage work) so the slot releases only
/// when the request's mutation decision has finished.
pub(crate) type UploadPermit = Option<Extension<std::sync::Arc<limits::Permit>>>;

/// The route as spelled at the root: strips the `/vaults/{id}` mount prefix.
pub(crate) fn vault_route(matched: &str) -> &str {
    matched
        .strip_prefix("/vaults/")
        .and_then(|rest| rest.find('/').map(|i| &rest[i..]))
        .unwrap_or(matched)
}

pub(super) fn router(app: App) -> Router {
    // Unregistered when off, so the paths stay ordinary unknown routes.
    let devices = if app.devices.is_some() {
        Router::new()
            .route("/v1/devices", get(devices::list))
            .route("/v1/devices/pairings", post(devices::pair))
            .route("/v1/devices/pairings/claim", post(devices::claim))
            .route("/v1/devices/{id}", delete(devices::revoke))
    } else {
        Router::new()
    };
    Router::new()
        .merge(devices)
        .route("/v1/health", get(health))
        .route("/v1/stats", get(stats))
        .route("/v1/blobs/{id}", get(blob::get).put(blob::put))
        .route(
            "/v1/blobs/missing",
            post(blob::missing).get(blob::get).put(blob::put),
        )
        .route("/v1/blobs/batch", post(batch::put))
        .route("/v1/blobs/fetch-batch", post(batch::fetch))
        .route("/v1/vault", get(get_vault).put(put_vault))
        .route("/v1/log", get(log::page).post(log::append))
        .route("/v1/log/head", get(log::head))
        .route("/v1/log/wait", get(log::wait))
        .route("/v1/storage/features", get(storage_features))
        .route("/v1/checkpoint", get(checkpoint::get).put(checkpoint::put))
        .route(
            "/v1/replication/manifest",
            get(crate::replication::manifest),
        )
        .route("/v1/replication/journal", get(crate::replication::journal))
        .route("/v2/gc/plans", post(gc::create_plan))
        .route("/v2/gc/plans/{p}/marks/{i}", put(gc::put_marks))
        .route("/v2/gc/plans/{p}/seal", post(gc::seal_plan))
        .route("/v2/gc/plans/{p}", get(gc::get_plan))
        .route("/v2/gc/plans/{p}/candidates", get(gc::get_candidates))
        .route("/v2/gc/plans/{p}/sweep", post(gc::sweep_plan))
        .fallback(not_found)
        .method_not_allowed_fallback(not_found)
        .layer(middleware::from_fn_with_state(app.clone(), authorize))
        .layer(middleware::from_fn(log_fault))
        .with_state(app)
}

#[derive(Default)]
struct StorageFaults(std::collections::HashMap<String, (std::time::Instant, u64)>);

impl StorageFaults {
    // Keys are server-defined 507 causes, never request paths or client input.
    fn report(&mut self, cause: &str, now: std::time::Instant) -> Option<u64> {
        use std::collections::hash_map::Entry;
        match self.0.entry(cause.to_owned()) {
            Entry::Vacant(e) => {
                e.insert((now, 0));
                Some(1)
            }
            Entry::Occupied(mut e) => {
                let (last, pending) = e.get_mut();
                *pending = pending.saturating_add(1);
                if now.duration_since(*last).as_secs() < 60 {
                    None
                } else {
                    *last = now;
                    Some(std::mem::take(pending))
                }
            }
        }
    }
}

#[test]
fn repeated_507s_are_counted_per_cause_per_minute() {
    let mut faults = StorageFaults::default();
    let t = std::time::Instant::now();
    assert_eq!(faults.report("floor", t), Some(1));
    for _ in 0..20 {
        assert_eq!(faults.report("floor", t), None);
    }
    assert_eq!(faults.report("quota", t), Some(1));
    assert_eq!(
        faults.report("floor", t + std::time::Duration::from_secs(60)),
        Some(21)
    );
}

async fn log_fault(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    // The route path (not the raw URI) cannot contain a secret in the query
    // or an attacker-controlled path component.
    let path = req.extensions().get::<MatchedPath>().cloned();
    let res = next.run(req).await;
    if res.status().is_server_error() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let cause = res
            .extensions()
            .get::<crate::error::FaultCause>()
            .map_or("handler failure", |c| c.0.as_str());
        let count = if res.status() == StatusCode::INSUFFICIENT_STORAGE
            || res
                .extensions()
                .get::<crate::error::RateLimitFault>()
                .is_some()
        {
            static FAULTS: std::sync::LazyLock<std::sync::Mutex<StorageFaults>> =
                std::sync::LazyLock::new(Default::default);
            let mut faults = FAULTS.lock().unwrap();
            let Some(n) = faults.report(cause, std::time::Instant::now()) else {
                return res;
            };
            format!(" count={n}")
        } else {
            String::new()
        };
        diagnostic!(
            "time={}.{:03} method={method} path={} status={} cause={cause}{count}",
            now.as_secs(),
            now.subsec_millis(),
            path.as_ref().map_or("<unmatched>", MatchedPath::as_str),
            res.status().as_u16()
        );
    }
    res
}

pub(super) async fn not_found() -> Error {
    Error::NotFound
}

/// The audit facts of one response, known when the handler returns. For a
/// data-carrying success response the `request_end` event is deferred until
/// `TrackedBody` observes end-of-stream (`completed`), the stream errors
/// (`aborted`), or the body is dropped before end-of-stream is observed
/// (`aborted`, which can occur even after full handoff and is not proof of
/// delivery failure); a handler result is never equated with bytes received by
/// the client.
struct Emission {
    audit: Option<std::sync::Arc<crate::audit::Audit>>,
    request: u64,
    route: crate::audit::Route,
    alias: Option<String>,
    legacy: bool,
    role: String,
    status: u16,
    started: std::time::Instant,
    done: bool,
}

/// Build the per-request emission report for a handler result. Shared by
/// the v1 and managed authorization middlewares so both record the same
/// audit facts.
pub(in crate::http) fn emission_report(
    ops: &crate::Ops,
    request: u64,
    route: crate::audit::Route,
    alias: Option<String>,
    role: &str,
    status: u16,
    started: std::time::Instant,
) -> Emission {
    Emission {
        audit: ops.audit.clone(),
        request,
        route,
        legacy: alias.is_none(),
        alias,
        role: role.to_owned(),
        status,
        started,
        done: false,
    }
}

impl Emission {
    fn status_is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// Fire the event at most once, with the outcome the serving path
    /// actually observed.
    fn finish(&mut self, outcome: crate::audit::Outcome) {
        if self.done {
            return;
        }
        self.done = true;
        let Some(a) = self.audit.take() else {
            return;
        };
        let principal = match (&self.alias, self.legacy) {
            (Some(alias), _) => crate::audit::Principal::Alias(alias.as_str()),
            (None, true) => crate::audit::Principal::Legacy,
            (None, false) => crate::audit::Principal::Anonymous,
        };
        a.request_end(
            self.request,
            self.route,
            principal,
            &self.role,
            Some(self.status),
            outcome,
            self.started.elapsed().as_millis().min(u64::MAX as u128) as u64,
        );
    }
}

/// The audit obligation of an authenticated request, from authentication
/// until its handler takes over. `refuse` records the refusal as the
/// request's single `request_end` — the authenticated principal and the
/// status its reply carries — and a guard dropped without a record (an exit
/// that forgot) still emits, status-less: no authenticated request leaves an
/// unrecorded id in the stream. Shared by the v1 and managed authorization
/// middlewares.
pub(in crate::http) struct Obligation {
    audit: Option<std::sync::Arc<crate::audit::Audit>>,
    request: u64,
    route: crate::audit::Route,
    alias: Option<String>,
    role: &'static str,
    started: std::time::Instant,
    done: bool,
}

impl Obligation {
    fn new(
        ops: &crate::Ops,
        request: u64,
        route: crate::audit::Route,
        identity: &crate::auth::Identity,
        started: std::time::Instant,
    ) -> Self {
        Self {
            audit: ops.audit.clone(),
            request,
            route,
            alias: identity.alias(),
            role: audit_role(identity),
            started,
            done: false,
        }
    }

    /// Refuse the request: the reply is the error's unchanged mapping, and
    /// the refusal is the request's single `request_end`.
    fn refuse(mut self, err: Error) -> Response {
        let response = err.into_response();
        self.end(Some(response.status().as_u16()));
        response
    }

    /// The handler takes over: its reply is recorded by `Emission` instead.
    fn hand_over(mut self) {
        self.done = true;
    }

    fn end(&mut self, status: Option<u16>) {
        if self.done {
            return;
        }
        self.done = true;
        if let Some(a) = &self.audit {
            a.request_end(
                self.request,
                self.route,
                self.alias.as_deref().map_or(
                    crate::audit::Principal::Legacy,
                    crate::audit::Principal::Alias,
                ),
                self.role,
                status,
                crate::audit::Outcome::PreEntryDenied,
                self.started.elapsed().as_millis().min(u64::MAX as u128) as u64,
            );
        }
    }
}

impl Drop for Obligation {
    fn drop(&mut self) {
        // An exit that did not record its refusal still owes the event.
        self.end(None);
    }
}

/// Response body wrapper that reports the observed body outcome exactly once:
/// `poll_frame` returning `None` is `completed`; a stream error or drop before
/// that observation is `aborted`. Neither outcome proves peer delivery or its
/// failure; a drop can occur even after all data has been handed off.
struct TrackedBody<B> {
    inner: B,
    report: Option<Emission>,
    done: bool,
}

fn finished(report: &mut Option<Emission>, outcome: crate::audit::Outcome) {
    if let Some(mut report) = report.take() {
        report.finish(outcome);
    }
}

impl<B> http_body::Body for TrackedBody<B>
where
    B: http_body::Body<Data = Bytes> + Unpin,
{
    type Data = Bytes;
    type Error = B::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<std::result::Result<http_body::Frame<Self::Data>, Self::Error>>>
    {
        // TrackedBody<B> is Unpin whenever B is, so the projection is sound.
        let this = self.get_mut();
        let frame = std::task::ready!(std::pin::Pin::new(&mut this.inner).poll_frame(cx));
        match &frame {
            None => {
                this.done = true;
                finished(&mut this.report, crate::audit::Outcome::Completed)
            }
            Some(Err(_)) => {
                this.done = true;
                finished(&mut this.report, crate::audit::Outcome::Aborted)
            }
            Some(Ok(_)) => {}
        }
        std::task::Poll::Ready(frame)
    }

    fn size_hint(&self) -> http_body::SizeHint {
        http_body::Body::size_hint(&self.inner)
    }
}

impl<B> Drop for TrackedBody<B> {
    fn drop(&mut self) {
        // Dropped before `poll_frame` observed end-of-stream (`None`) or an
        // error: record `aborted` once. Because `done` is only set when
        // `None`/`Err` is polled, `aborted` can also occur after full handoff
        // and is not proof of delivery failure.
        if !self.done {
            finished(&mut self.report, crate::audit::Outcome::Aborted);
        }
    }
}

/// Either emit `immediate` now or defer the event until the wrapper observes
/// end-of-stream, an error or a drop. Only data-carrying **success** bodies are
/// deferred: the handler result must never be equated with bytes received by
/// the client. Every error reply is immediate with its decision-level outcome
/// (`indeterminate` for 5xx, `pre_entry_denied` for the denial statuses),
/// and so are bodyless HEAD replies and empty success acknowledgments.
fn emission_tracked(
    response: axum::response::Response,
    method: &Method,
    mut report: Emission,
    immediate: crate::audit::Outcome,
) -> axum::response::Response {
    let defer = report.status_is_success()
        && method != Method::HEAD
        && response.body().size_hint().exact() != Some(0);
    if !defer {
        report.finish(immediate);
        return response;
    }
    let (parts, body) = response.into_parts();
    let body = Body::new(TrackedBody {
        inner: body,
        report: Some(report),
        done: false,
    });
    axum::response::Response::from_parts(parts, body)
}

#[tokio::test]
async fn emission_is_deferred_only_for_data_carrying_success_bodies() {
    let (audit, sink) = crate::audit::testing::collect();
    let report = |status: u16| Emission {
        audit: Some(audit.clone()),
        request: 1,
        route: crate::audit::Route::BlobGet,
        alias: Some("reader-01".to_owned()),
        legacy: false,
        role: "ro".to_owned(),
        status,
        started: std::time::Instant::now(),
        done: false,
    };
    // An empty success acknowledgment is completed at once.
    let empty = axum::response::Response::new(Body::empty());
    let res = emission_tracked(
        empty,
        &Method::GET,
        report(200),
        crate::audit::Outcome::Completed,
    );
    assert_eq!(res.status(), 200);
    // A HEAD reply is never tracked even when a body is present.
    let head = axum::response::Response::new(Body::from("ignored"));
    let _ = emission_tracked(
        head,
        &Method::HEAD,
        report(200),
        crate::audit::Outcome::Completed,
    );
    // An error reply is immediate; the mapping already decided the outcome,
    // even though a small JSON body is attached.
    let err = axum::response::Response::builder()
        .status(507)
        .body(Body::from("x"))
        .unwrap();
    let _ = emission_tracked(
        err,
        &Method::GET,
        report(507),
        crate::audit::Outcome::Indeterminate,
    );
    // A data-carrying success body that completes is `completed`.
    let ok = axum::response::Response::new(Body::from("payload"));
    let res = emission_tracked(
        ok,
        &Method::GET,
        report(200),
        crate::audit::Outcome::Completed,
    );
    drop(res); // poll-free drop of an un-emitted response is aborted, not completed
    let ok = axum::response::Response::new(Body::from("payload"));
    let res = emission_tracked(
        ok,
        &Method::GET,
        report(200),
        crate::audit::Outcome::Completed,
    );
    let _ = axum::body::to_bytes(res.into_body(), 8).await.unwrap();
    // A data-carrying body whose stream fails is aborted.
    let failing =
        axum::response::Response::new(Body::from_stream(futures_util::stream::once(async {
            Err::<Bytes, _>(std::io::Error::other("storage fault"))
        })));
    let res = emission_tracked(
        failing,
        &Method::GET,
        report(200),
        crate::audit::Outcome::Completed,
    );
    let _ = axum::body::to_bytes(res.into_body(), 8).await;
    drop(audit);
    crate::audit::testing::settle();
    let joined = sink.lock().unwrap().join("");
    assert!(
        joined.contains("\"status\":507,\"outcome\":\"indeterminate\""),
        "{joined}"
    );
    assert!(
        joined.contains("\"status\":200,\"outcome\":\"aborted\""),
        "{joined}"
    );
    assert!(
        joined.contains("\"status\":200,\"outcome\":\"completed\""),
        "{joined}"
    );
    // Completed: the empty acknowledgment, the HEAD reply and the drained
    // body. Aborted: the un-emitted drop and the failing stream.
    assert_eq!(joined.matches("\"outcome\":\"completed\"").count(), 3);
    assert_eq!(joined.matches("\"outcome\":\"aborted\"").count(), 2);
}

/// Charge a failed credential to the denial budget: 401 within it, a generic
/// 429 with connection close beyond it.
fn denial(app: &App) -> Error {
    let refused = app.ops.limiter.as_ref().is_some_and(|l| {
        matches!(
            l.admit(0, limits::Class::Denial),
            limits::Admission::Refused { .. }
        )
    });
    let (err, reason) = if refused {
        (
            Error::RateLimited {
                retry_after: 1,
                close: true,
            },
            crate::audit::Reason::RateLimited,
        )
    } else {
        (Error::Unauthorized, crate::audit::Reason::Unauthorized)
    };
    if let Some(a) = &app.ops.audit {
        a.denied(reason);
    }
    err
}

async fn authorize(State(app): State<App>, mut req: Request, next: Next) -> Result<Response> {
    let started = std::time::Instant::now();
    let method = req.method().clone();
    let matched: Option<String> = req
        .extensions()
        .get::<MatchedPath>()
        .map(|m| vault_route(m.as_str()).to_owned());
    let route = crate::audit::route_of(&method, matched.as_deref());
    let request_id = app
        .ops
        .audit
        .as_ref()
        .map(|a| a.next_request())
        .unwrap_or(0);
    // Handlers (e.g. an aborted blob read) refine the request outcome.
    req.extensions_mut().insert(request_id);
    let method = req.method().clone();
    let health = method == Method::GET
        && (req.uri().path() == "/v1/health" || matched.as_deref() == Some("/v1/health"));
    let claim = app.devices.is_some()
        && method == Method::POST
        && matched.as_deref() == Some("/v1/devices/pairings/claim");
    if !health && !claim {
        let value = single(req.headers(), "authorization")
            .ok()
            .flatten()
            .and_then(|v| v.split_once(' '));
        let token = value
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, token)| token);
        let authenticated = token.and_then(|t| app.authenticate(t.as_bytes()));
        // Failed bearer validation: within the denial budget a plain 401;
        // exhausted, a generic 429 with connection close and no per-caller
        // detail. Both aggregate into the audit denial buckets.
        let Some(identity) = authenticated else {
            let err = denial(&app);
            audited(
                &app,
                request_id,
                route,
                started,
                crate::audit::Principal::Anonymous,
                "",
                None,
                crate::audit::Outcome::PreEntryDenied,
            );
            return Err(err);
        };
        // A lease retired by a reload between authentication and use is
        // already invalid: the caller sees 401 before any role decision.
        if !identity.valid() {
            audited(
                &app,
                request_id,
                route,
                started,
                crate::audit::Principal::Anonymous,
                "",
                None,
                crate::audit::Outcome::PreEntryDenied,
            );
            return Err(Error::Unauthorized);
        }
        // Authenticated: until the handler takes over, `obligation` owes this
        // request exactly one `request_end`. Every refusal below records
        // itself through it and answers with the error's unchanged reply.
        let obligation = Obligation::new(&app.ops, request_id, route, &identity, started);
        // Role checks precede every request validation, body consumption,
        // retry lookup and resource probe of the target.
        let write = matched
            .as_deref()
            .is_some_and(|m| requires_write(&method, m));
        let disabled_extension = (matched.as_deref() == Some("/v1/checkpoint")
            && !app.config.enable_checkpoint)
            || (matched.as_deref().is_some_and(|m| m.starts_with("/v2/gc/")) && !app.gc.enabled());
        // The upload cap covers PUT blobs/{id}, PUT /v1/vault, POST /v1/log,
        // POST /v1/blobs/batch, and enabled storage writes (checkpoint PUT, GC
        // plan/marks/seal/sweep). Disabled extensions are not uploads.
        // The patterns are the router's MatchedPath spellings, not raw URIs.
        let upload = write
            && !disabled_extension
            && identity.can_write()
            && matches!(
                (&method, matched.as_deref()),
                (&Method::PUT, Some("/v1/blobs/{id}"))
                    | (&Method::PUT, Some("/v1/vault"))
                    | (&Method::POST, Some("/v1/log"))
                    | (&Method::POST, Some("/v1/blobs/batch"))
                    | (&Method::PUT, Some("/v1/checkpoint"))
                    | (&Method::POST, Some("/v2/gc/plans"))
                    | (&Method::PUT, Some("/v2/gc/plans/{p}/marks/{i}"))
                    | (&Method::POST, Some("/v2/gc/plans/{p}/seal"))
                    | (&Method::POST, Some("/v2/gc/plans/{p}/sweep"))
            );
        // Authenticated limits apply after authentication (including
        // valid-but-forbidden calls) and before body extraction. Upload
        // admission also charges the request buckets once.
        if app.ops.limiter.is_some() && upload {
            let Some(cl) = req.headers().get(header::CONTENT_LENGTH) else {
                return Ok(obligation.refuse(Error::LengthRequired));
            };
            let Ok(cl_str) = cl.to_str() else {
                return Ok(obligation.refuse(Error::Bad("Invalid Content-Length")));
            };
            if cl_str.trim().parse::<u64>().is_err() {
                return Ok(obligation.refuse(Error::Bad("Invalid Content-Length")));
            }
        }
        if upload {
            app.ops.observe_disk();
        }
        if let Some(limiter) = &app.ops.limiter {
            let class = if upload {
                limits::Class::Upload
            } else {
                limits::Class::Request
            };
            match limiter.admit(identity.slot(), class) {
                limits::Admission::Allowed(permit) => {
                    req.extensions_mut().insert(std::sync::Arc::new(permit));
                }
                refusal => {
                    let busy = matches!(refusal, limits::Admission::UploadBusy);
                    let err = match refusal {
                        limits::Admission::UploadBusy => Error::UploadBusy,
                        limits::Admission::Refused { retry_after } => Error::RateLimited {
                            retry_after,
                            close: false,
                        },
                        limits::Admission::Allowed(_) => unreachable!(),
                    };
                    if let Some(a) = &app.ops.audit {
                        a.denied(if busy {
                            crate::audit::Reason::UploadBusy
                        } else {
                            crate::audit::Reason::RateLimited
                        });
                    }
                    return Ok(obligation.refuse(err));
                }
            }
        }
        // A disabled storage extension is a 404 after authentication and
        // request-rate admission, and before any role, header, or body
        // decision, matched on the router's MatchedPath (checkpoint lives on
        // /v1/checkpoint; GC control lives under /v2/gc/).
        if disabled_extension {
            return Ok(obligation.refuse(Error::NotFound));
        }
        if write && !identity.can_write() {
            return Ok(obligation.refuse(Error::Forbidden));
        }
        if let Err(err) = header_checks(&req) {
            return Ok(obligation.refuse(err));
        }
        // The handler takes over: its reply is recorded by `Emission`.
        obligation.hand_over();
        let alias = identity.alias();
        let role = audit_role(&identity);
        if let Some(devices) = &app.devices
            && matches!(
                matched.as_deref(),
                Some(
                    "/v1/log"
                        | "/v1/log/head"
                        | "/v1/log/wait"
                        | "/v1/stats"
                        | "/v1/vault"
                        | "/v1/checkpoint"
                )
            )
        {
            devices.touch(&identity, single(req.headers(), "x-ssync-device")?);
        }
        req.extensions_mut().insert(identity);
        let response = next.run(req).await;
        let status = response.status();
        let outcome = if status.is_server_error() {
            crate::audit::Outcome::Indeterminate
        } else if matches!(status.as_u16(), 401 | 403 | 408 | 429) {
            crate::audit::Outcome::PreEntryDenied
        } else {
            crate::audit::Outcome::Completed
        };
        // A data-carrying success response is not `completed` when the
        // handler returns: the event waits for observed end-of-stream
        // (completed), a stream error or drop before that observation (aborted).
        let report = emission_report(
            &app.ops,
            request_id,
            route,
            alias.clone(),
            role,
            status.as_u16(),
            started,
        );
        return Ok(emission_tracked(response, &method, report, outcome));
    }
    // Health and pairing claims are unauthenticated; avoid emitting anonymous
    // 200 OK request items for health.
    header_checks(&req)?;
    let response = next.run(req).await;
    if claim || response.status() != StatusCode::OK {
        let outcome = if response.status().is_success() {
            crate::audit::Outcome::Completed
        } else if claim && response.status().is_server_error() {
            crate::audit::Outcome::Indeterminate
        } else {
            crate::audit::Outcome::PreEntryDenied
        };
        audited(
            &app,
            request_id,
            route,
            started,
            crate::audit::Principal::Anonymous,
            "",
            Some(response.status().as_u16()),
            outcome,
        );
    }
    Ok(response)
}

#[allow(clippy::too_many_arguments)] // flat event fields keep call sites readable
fn audited(
    app: &App,
    request_id: u64,
    route: crate::audit::Route,
    started: std::time::Instant,
    principal: crate::audit::Principal<'_>,
    role: &str,
    status: Option<u16>,
    outcome: crate::audit::Outcome,
) {
    if let Some(a) = &app.ops.audit {
        a.request_end(
            request_id,
            route,
            principal,
            role,
            status,
            outcome,
            started.elapsed().as_millis().min(u64::MAX as u128) as u64,
        );
    }
}

fn audit_role(identity: &crate::auth::Identity) -> &'static str {
    if identity.can_write() { "rw" } else { "ro" }
}

/// Header checks that apply to every request after authorization: framing,
/// encoding and device-label validation.
fn header_checks(req: &Request) -> Result<()> {
    if req.headers().contains_key(header::TRANSFER_ENCODING) {
        return Err(Error::LengthRequired);
    }
    if single(req.headers(), "content-encoding")?
        .is_some_and(|s| !s.eq_ignore_ascii_case("identity"))
    {
        return Err(Error::Bad("Unsupported content encoding"));
    }
    if let Some(v) = single(req.headers(), "x-ssync-device")?
        && !valid_label(v)
    {
        return Err(Error::Bad("Invalid device label"));
    }
    Ok(())
}

fn valid_label(v: &str) -> bool {
    (1..=64).contains(&v.len())
        && v.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

pub(super) fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    single(headers, "authorization")
        .ok()
        .flatten()
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, token)| token)
}

/// Existing single-vault write routes that a named `ro` credential may not
/// call. New routes declare their authorization explicitly in their handlers;
/// the role is never inferred from the HTTP verb alone.
fn requires_write(method: &Method, route: &str) -> bool {
    match route {
        "/v1/blobs/{id}" | "/v1/blobs/missing" | "/v1/vault" | "/v1/checkpoint" => {
            *method == Method::PUT
        }
        "/v1/log" | "/v1/blobs/batch" => *method == Method::POST,
        "/v1/devices/pairings" => *method == Method::POST,
        "/v1/devices/{id}" => *method == Method::DELETE,
        "/v2/gc/plans" => *method == Method::POST,
        "/v2/gc/plans/{p}/marks/{i}" => *method == Method::PUT,
        "/v2/gc/plans/{p}/seal" | "/v2/gc/plans/{p}/sweep" => *method == Method::POST,
        _ => false,
    }
}

fn single<'a>(headers: &'a HeaderMap, name: &'static str) -> Result<Option<&'a str>> {
    let mut values = headers.get_all(name).iter();
    let first = values.next();
    if values.next().is_some() {
        return Err(Error::Bad("Repeated request header"));
    }
    first
        .map(|v| v.to_str().map_err(|_| Error::Bad("Invalid header text")))
        .transpose()
}

fn decimal(s: &str) -> Result<u64> {
    if !s.bytes().all(|c| c.is_ascii_digit()) {
        return Err(Error::Bad("Expected an unsigned integer"));
    }
    s.parse()
        .map_err(|_| Error::Bad("Invalid unsigned integer"))
}

fn declared_length(headers: &HeaderMap) -> Result<u64> {
    decimal(single(headers, "content-length")?.ok_or(Error::LengthRequired)?)
}

async fn limited(app: &App, length: u64, body: Body, max: usize) -> Result<Spool> {
    if length > max as u64 {
        return Err(Error::TooLarge);
    }
    // With limits enabled, mutation-body receive is capped at 120 s from
    // permit acquisition. A clean pre-entry overrun replies 408; the
    // connection is closed because the body is incomplete. This is not a
    // timeout for a commit already entered.
    let receive = Spool::receive(body, app.blobs.directory(), max);
    let bytes = if app.ops.limiter.is_some() {
        tokio::time::timeout(std::time::Duration::from_secs(120), receive)
            .await
            .map_err(|_| Error::RequestTimeout)?
    } else {
        receive.await
    }?;
    if bytes.len() == 0 {
        // PROTOCOL.md section 3: a body below the one-byte minimum is out of range.
        Err(Error::TooLarge)
    } else {
        Ok(bytes)
    }
}

fn capabilities(app: &App) -> Vec<&'static str> {
    // The listener always supports prior-knowledge HTTP/2 alongside HTTP/1.1.
    let mut caps = vec![
        "batch_blobs",
        "fetch_batch",
        "blob_16m_framed",
        "packfile",
        "h2",
    ];
    if app.config.enable_checkpoint {
        caps.push("checkpoint");
    }
    if app.gc.enabled() {
        caps.push("gc");
        if app.gc.sweep_capable() {
            caps.push("gc_sweep");
        }
    }
    if app.quota.limit().is_some() {
        caps.push("quota");
    }
    if app.devices.is_some() {
        caps.push("devices");
    }
    if app.multivault {
        caps.push("multivault");
    }
    if app.config.enable_replication {
        caps.push("replication");
    }
    caps
}

async fn health(State(app): State<App>) -> Response {
    let mut body = json!({"status":"ok", "protocol":1, "protocol_revision":3, "capabilities":capabilities(&app)});
    if app.ops.stats_extended {
        body["live"] = json!(true);
    }
    let mut response = Json(body).into_response();
    if app.ops.stats_extended {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, "no-store".parse().expect("static"));
    }
    response
}

/// The managed-only health body: a
/// constant-time liveness reply. With --ops-stats one static `live` field
/// is added and marked no-store; the default body remains exact. Low disk,
/// limit pressure, audit loss or a scrub finding never change status 200.
pub(super) fn health_response(stats_extended: bool) -> Response {
    let mut body = json!({"status":"ok","protocol":1});
    if stats_extended {
        body["live"] = json!(true);
    }
    let mut response = Json(body).into_response();
    if stats_extended {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, "no-store".parse().expect("static"));
    }
    response
}

async fn storage_features(State(app): State<App>, headers: HeaderMap) -> Result<Json<Value>> {
    let gc_authorized = app.gc.enabled()
        && bearer_token(&headers).is_some_and(|t| {
            app.config
                .gc_operators
                .as_ref()
                .is_some_and(|ops| ops.accepts(t.as_bytes()))
        });
    if !app.config.enable_checkpoint && !gc_authorized {
        return Err(Error::NotFound);
    }
    let mut map = serde_json::Map::new();
    if app.config.enable_checkpoint {
        map.insert("checkpoint".to_owned(), json!(1));
        map.insert(
            "max_checkpoint_bytes".to_owned(),
            json!(crate::checkpoint::MAX),
        );
    }
    if gc_authorized {
        let mode = if app.gc.sweep_capable() {
            "sweep"
        } else {
            "plan"
        };
        map.insert("gc".to_owned(), json!(mode));
    }
    Ok(Json(Value::Object(map)))
}

async fn stats(State(app): State<App>) -> Result<Response> {
    let (initialized, head, log_bytes) = app.db.stats().await?;
    let blobs = app.blobs.clone();
    let (count, blob_bytes) = tokio::task::spawn_blocking(move || blobs.stats())
        .await
        .map_err(|_| Error::Internal)??;
    let mut body = json!({"protocol":1,"server_version":env!("CARGO_PKG_VERSION"),"vault_initialized":initialized,"blob_count":count,"blob_bytes":blob_bytes,"log_head":head,"log_bytes":log_bytes,"waiting_polls":app.db.waiting_polls()});
    body["protocol_revision"] = json!(3);
    body["capabilities"] = json!(capabilities(&app));
    if let Some(quota) = app.quota.limit() {
        body["quota_bytes"] = json!(quota);
        body["used_bytes"] = json!(blob_bytes + log_bytes);
    }
    // Extended stats are strictly additive: with --ops-stats the original
    // fields keep units and meaning and one `ops` snapshot object is added
    // (same status and auth for RO/RW/legacy); without it the body is exact.
    if app.ops.stats_extended {
        let (disk_state, disk_available, disk_age, disk_threshold) = match app.ops.observe_disk() {
            Some(snap) => (
                snap.state.name(),
                snap.available,
                snap.age_s,
                snap.threshold,
            ),
            None => ("disabled", None, None, 0),
        };
        let limiter = app.ops.limiter.as_ref();
        body["ops"] = json!({
            "schema": 1,
            "active_uploads": limiter.map_or(0, |l| l.active_uploads()),
            "upload_limit": limiter.map(|l| l.upload_limit()),
            "rate_rejections_total": limiter.map_or(0, |l| l.rate_rejections_total()),
            "upload_rejections_total": limiter.map_or(0, |l| l.upload_rejections_total()),
            "audit_dropped_total": app.ops.audit.as_ref().map_or(0, |a| a.dropped_total()),
            "disk_state": disk_state,
            "disk_available_bytes": disk_available,
            "disk_warning_bytes": disk_threshold,
            "disk_sample_age_s": disk_age,
            "scrub_enabled": app.ops.scrub.enabled(),
        });
    }
    let mut response = Json(body).into_response();
    if app.ops.stats_extended {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, "no-store".parse().expect("static"));
    }
    Ok(response)
}

async fn get_vault(State(app): State<App>) -> Result<Response> {
    let lease = app.replies.reserve(MAX_VAULT).await;
    let (etag, body) = app.db.get_vault().await?;
    Ok(([(header::ETAG, format!("\"{etag}\""))], lease.attach(body)).into_response())
}

async fn put_vault(
    State(app): State<App>,
    Extension(identity): Extension<crate::auth::Identity>,
    // Held until the awaited vault write completes; see http::UploadPermit.
    _permit: UploadPermit,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    let length = declared_length(&headers)?;
    let expected = match (
        single(&headers, "if-match")?,
        single(&headers, "if-none-match")?,
    ) {
        (None, Some("*")) => None,
        (Some(v), None) => {
            let id = v
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .ok_or(Error::Bad("Expected a quoted vault ETag"))?;
            if !id.bytes().all(|b| b == b'!' || (b'#'..=b'~').contains(&b)) {
                return Err(Error::Bad("Invalid quoted vault ETag"));
            }
            Some(id.to_owned())
        }
        _ => return Err(Error::Bad("Exactly one valid vault precondition required")),
    };
    let status = if expected.is_none() {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    if !(1..=MAX_VAULT as u64).contains(&length) {
        return Err(Error::TooLarge);
    }
    let dir = app.blobs.directory();
    app.db.admit_write().await?;
    // Track this body as active staging from admission through publication.
    let _active = app.active.enter();
    let _hold = app.quota.reserve(&app, length).await?;
    let _reservation = dir.reserve_write(length).await?;
    // Reject a stale precondition before receiving a large upload. The
    // transaction still checks it again to linearize concurrent writers.
    if !app.db.vault_matches(&identity, expected.clone()).await? {
        return Err(Error::Precondition);
    }
    let payload = limited(&app, length, body, MAX_VAULT).await?;
    let etag = app.db.put_vault(&identity, expected, payload).await?;
    Ok((
        status,
        [(header::ETAG, format!("\"{etag}\""))],
        Bytes::new(),
    )
        .into_response())
}
