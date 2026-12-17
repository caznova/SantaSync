//! Opt-in managed-only HTTP routes: staging reservations, the sync vault
//! append/read surface, the durable pin and restore roots and the sealed
//! sweep on a managed-format store.
//!
//! These routes exist only on a server bound with [`Server::bind_managed`]
//! (the `--enable-managed` startup): the router below is mounted on a
//! managed store and never on a version 1 vault, whose data layout and
//! routes are untouched. A v1 directory cannot even hold the managed
//! `format` marker, and the vault refuses any non-managed directory at
//! bind time, so nothing here can leak into, or out of, the legacy
//! namespace.
//!
//! The routes drive the reservations, vault and roots modules directly;
//! every durability, fencing, lease/grace, reconciliation and cap decision
//! is the module's own (checked records and entries, atomic renames,
//! receipt-before-completion semantics, request-id replays). The wire
//! layer adds only framing: strict JSON or octet-stream bodies, bearer
//! authorization with the same 401/403/404 semantics as the v1 and GC
//! surfaces, and typed error envelopes.
//!
//! Wire contract (see `docs/PROTOCOL.md` §11):
//!
//! - `POST   /v2/managed/reservations`                      reserve
//! - `GET    /v2/managed/reservations/{id}`                 status
//! - `PUT    /v2/managed/reservations/{id}/stage`           stage bytes
//! - `POST   /v2/managed/reservations/{id}/renew`           renew lease
//! - `POST   /v2/managed/reservations/{id}/admit`           admit (promote)
//! - `POST   /v2/managed/reservations/{id}/abort`           explicit abort
//! - `POST   /v2/managed/log`                               append (frame body)
//! - `GET    /v2/managed/log/head`                          committed head
//! - `GET    /v2/managed/log/entries/{seq}`                 entry read (frame)
//! - `GET    /v2/managed/log/page/{after}`                  paginated replay
//! - `GET    /v2/managed/log/requests/{request}`            lost-reply lookup
//! - `GET    /v2/managed/retained/{target}`                 retained-byte read
//! - `PUT    /v2/managed/pins/{label}`                      pin a content id
//! - `GET    /v2/managed/pins/{label}`                      read one pin
//! - `GET    /v2/managed/pins`                              list pins
//! - `DELETE /v2/managed/pins/{label}`                      remove a pin
//! - `POST   /v2/managed/restores`                          register restore
//! - `GET    /v2/managed/restores/{request}`                read one restore
//! - `POST   /v2/managed/restores/{request}/complete`       complete restore
//! - `POST   /v2/managed/sweeps`                            seal plan
//! - `POST   /v2/managed/sweeps/{manifest}/reclaim`         sweep receipt
#![forbid(unsafe_code)]

use std::time::Duration;

use axum::{
    Json, Router,
    extract::{MatchedPath, Path, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    Obligation, UploadPermit, declared_length, emission_report, emission_tracked, header_checks,
    single,
};
use crate::audit::{Outcome, Principal, Route};
use crate::reservations::{self, Admission, Lease, Summary};
use crate::roots::{self, PinRoot, RestoreRoot};
use crate::vault::{LOG_DIR, LogHeader, MAX_FRAME};
use crate::{
    error::{Error, Result},
    limits,
};

/// Control bodies are strict JSON objects at most this size, like the GC
/// control surface.
const MAX_CONTROL_BODY: usize = 4096;
/// Largest staged content: the reservations module's own bound (the v1
/// blob cap).
const MAX_CONTENT: u64 = reservations::MAX_CONTENT;
/// Mutation-body receive window with limits enabled (same as the v1
/// upload path).
const RECEIVE_WINDOW: Duration = Duration::from_secs(120);
/// Worst-case wire size of one page reply, reserved against the reply
/// budget before the page is read: every frame hex-encoded (the page's
/// frame bytes, plus the always-included first entry which may exceed the
/// page bound) and 1 KiB of entry metadata per entry.
const MAX_PAGE_REPLY: usize = (2 * (MAX_FRAME + crate::vault::MAX_PAGE_FRAME_BYTES)
    + crate::vault::MAX_PAGE_ENTRIES * 1024) as usize;

/// Server state for a managed store: authorization, opt-in operations and
/// the one sync vault (reservation ledger, append-only history log and
/// registered roots) the store is served with.
#[derive(Clone)]
pub(crate) struct ManagedApp {
    pub(crate) policy: crate::auth::Policy,
    pub(crate) ops: std::sync::Arc<crate::Ops>,
    pub(crate) vault: crate::vault::Vault,
    /// Reply-memory accounting: bulk reply bytes are reserved before they
    /// are materialized, exactly like the v1 `blob::get` and
    /// `checkpoint::get` paths.
    pub(crate) replies: crate::reply::Budget,
}

pub(crate) fn managed_router(app: ManagedApp) -> Router {
    Router::new()
        .route("/v1/health", get(health))
        .route("/v2/managed/reservations", post(reserve))
        .route("/v2/managed/reservations/{id}", get(status))
        .route("/v2/managed/reservations/{id}/stage", put(stage))
        .route("/v2/managed/reservations/{id}/renew", post(renew))
        .route("/v2/managed/reservations/{id}/admit", post(admit))
        .route("/v2/managed/reservations/{id}/abort", post(abort))
        .route("/v2/managed/log", post(append))
        .route("/v2/managed/log/head", get(log_head))
        .route("/v2/managed/log/entries/{seq}", get(log_entry))
        .route("/v2/managed/log/page/{after}", get(log_page))
        .route("/v2/managed/log/requests/{request}", get(log_request))
        .route("/v2/managed/retained/{target}", get(retained_get))
        .route(
            "/v2/managed/pins/{label}",
            put(pin_set).get(pin_get).delete(pin_delete),
        )
        .route("/v2/managed/pins", get(pin_list))
        .route("/v2/managed/restores", post(restore_register))
        .route(
            "/v2/managed/restores/{request}/complete",
            post(restore_complete),
        )
        .route("/v2/managed/restores/{request}", get(restore_get))
        .route("/v2/managed/sweeps", post(seal))
        .route("/v2/managed/sweeps/{manifest}/reclaim", post(reclaim))
        .fallback(not_found)
        .method_not_allowed_fallback(not_found)
        .layer(middleware::from_fn_with_state(app.clone(), authorize))
        .layer(middleware::from_fn(super::log_fault))
        .with_state(app)
}

async fn not_found() -> Error {
    Error::NotFound
}

async fn health(State(app): State<ManagedApp>) -> Response {
    super::health_response(app.ops.stats_extended)
}

/// Managed write routes: every one of them carries a body, so all of them
/// are upload-class when limits are on (the GC write routes behave the
/// same on the v1 server).
fn requires_write(method: &Method, route: &str) -> bool {
    match route {
        "/v2/managed/reservations" => *method == Method::POST,
        "/v2/managed/reservations/{id}/stage" => *method == Method::PUT,
        "/v2/managed/reservations/{id}/renew"
        | "/v2/managed/reservations/{id}/admit"
        | "/v2/managed/reservations/{id}/abort"
        | "/v2/managed/log"
        | "/v2/managed/restores"
        | "/v2/managed/restores/{request}/complete"
        | "/v2/managed/sweeps"
        | "/v2/managed/sweeps/{manifest}/reclaim" => *method == Method::POST,
        "/v2/managed/pins/{label}" => matches!(*method, Method::PUT | Method::DELETE),
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn audited(
    ops: &crate::Ops,
    request_id: u64,
    route: Route,
    started: std::time::Instant,
    principal: Principal<'_>,
    role: &str,
    status: Option<u16>,
    outcome: Outcome,
) {
    if let Some(a) = &ops.audit {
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

/// Bearer authentication, role decision and limits admission for the
/// managed router. The decision order is the v1 server's: deny unauthenticated
/// callers first (with the shared denial budget), never let a read-only
/// credential reach a body, charge upload admission before body extraction,
/// and audit every denial.
async fn authorize(
    State(app): State<ManagedApp>,
    mut req: Request,
    next: Next,
) -> Result<Response> {
    let started = std::time::Instant::now();
    let method = req.method().clone();
    let matched: Option<String> = req
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_owned());
    let route = crate::audit::route_of(&method, matched.as_deref());
    let request_id = app
        .ops
        .audit
        .as_ref()
        .map(|a| a.next_request())
        .unwrap_or(0);
    req.extensions_mut().insert(request_id);
    let health = method == Method::GET && req.uri().path() == "/v1/health";
    if !health {
        let value = single(req.headers(), "authorization")
            .ok()
            .flatten()
            .and_then(|v| v.split_once(' '));
        let token = value
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, token)| token);
        let authenticated = token.and_then(|t| app.policy.authenticate(t.as_bytes()));
        // Failed bearer validation: within the denial budget a plain 401;
        // exhausted, a generic 429 with connection close and no per-caller
        // detail. Identical to the v1 middleware.
        let mut denial: Option<Error> = None;
        if authenticated.is_none() {
            let mut overloaded = false;
            if let Some(limiter) = &app.ops.limiter
                && let limits::Admission::Refused { .. } = limiter.admit(0, limits::Class::Denial)
            {
                overloaded = true;
            }
            denial = Some(if overloaded {
                Error::RateLimited {
                    retry_after: 1,
                    close: true,
                }
            } else {
                Error::Unauthorized
            });
        }
        if let Some(err) = denial {
            if let Some(a) = &app.ops.audit {
                a.denied(if matches!(err, Error::RateLimited { .. }) {
                    crate::audit::Reason::RateLimited
                } else {
                    crate::audit::Reason::Unauthorized
                });
            }
            audited(
                &app.ops,
                request_id,
                route,
                started,
                Principal::Anonymous,
                "",
                None,
                Outcome::PreEntryDenied,
            );
            return Err(err);
        }
        let identity = authenticated.ok_or(Error::Unauthorized)?;
        // A lease retired by a reload between authentication and use is
        // already invalid: 401 before any role decision.
        if !identity.valid() {
            audited(
                &app.ops,
                request_id,
                route,
                started,
                Principal::Anonymous,
                "",
                None,
                Outcome::PreEntryDenied,
            );
            return Err(Error::Unauthorized);
        }
        // Authenticated: until the handler takes over, `obligation` owes this
        // request exactly one `request_end`. Every refusal below records
        // itself through it and answers with the error's unchanged reply.
        let obligation = Obligation::new(&app.ops, request_id, route, &identity, started);
        let write = matched
            .as_deref()
            .is_some_and(|m| requires_write(&method, m));
        // Every managed write route except DELETE carries a body; DELETE
        // (pin removal) is admission-classed as a plain request.
        let upload = write && identity.can_write() && method != Method::DELETE;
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
        if write && !identity.can_write() {
            return Ok(obligation.refuse(Error::Forbidden));
        }
        if let Err(err) = header_checks(&req) {
            return Ok(obligation.refuse(err));
        }
        // The managed routes define no query parameters (strict grammar, like
        // the GC control surface): reject any query string after auth/limits/role
        // so unauthenticated callers still hit 401/denial-budget and authenticated
        // callers emit exactly one audited request_end.
        if req.uri().path().starts_with("/v2/managed/") && req.uri().query().is_some() {
            return Ok(obligation.refuse(Error::Bad("Unknown query parameter")));
        }
        // The handler takes over: its reply is recorded by `Emission`.
        obligation.hand_over();
        let alias = identity.alias();
        let role = if identity.can_write() { "rw" } else { "ro" };
        req.extensions_mut().insert(identity);
        let response = next.run(req).await;
        let status = response.status();
        let outcome = if status.is_server_error() {
            Outcome::Indeterminate
        } else if matches!(status.as_u16(), 401 | 403 | 408 | 429) {
            Outcome::PreEntryDenied
        } else {
            Outcome::Completed
        };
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
    header_checks(&req)?;
    let response = next.run(req).await;
    if response.status() != StatusCode::OK {
        audited(
            &app.ops,
            request_id,
            route,
            started,
            Principal::Anonymous,
            "",
            Some(response.status().as_u16()),
            Outcome::PreEntryDenied,
        );
    }
    Ok(response)
}

// ---- request/reply helpers ----

fn require_json_content_type(headers: &HeaderMap) -> Result<()> {
    let ct = single(headers, "content-type")?
        .ok_or(Error::Bad("Content-Type: application/json required"))?;
    if !ct
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("application/json")
    {
        return Err(Error::Bad("Content-Type must be application/json"));
    }
    Ok(())
}

fn require_octet_stream(headers: &HeaderMap) -> Result<()> {
    let ct = single(headers, "content-type")?.ok_or(Error::Bad(
        "Content-Type: application/octet-stream required",
    ))?;
    if !ct
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("application/octet-stream")
    {
        return Err(Error::Bad("Content-Type must be application/octet-stream"));
    }
    Ok(())
}

/// Receive a bounded body into memory (the managed stage cap is the
/// reservations module's 16 MiB content bound, so no disk spill is
/// needed). With limits enabled the receive runs under the same 120 s
/// window as every v1 mutation body.
async fn received(
    app: &ManagedApp,
    length: u64,
    body: axum::body::Body,
    max: u64,
) -> Result<Vec<u8>> {
    if length > max {
        return Err(Error::TooLarge);
    }
    let receive = super::read_body::ReadBody::receive(body, length as usize);
    let received = if app.ops.limiter.is_some() {
        tokio::time::timeout(RECEIVE_WINDOW, receive)
            .await
            .map_err(|_| Error::RequestTimeout)?
    } else {
        receive.await
    }?;
    received.into_bytes()
}

/// The ten-percent share for a data-carrying managed write: refuse with
/// 507 while the store root, or `data_dir` when it already exists, sits on
/// a volume that has strictly less than a tenth of its blocks available.
/// Like the v1 upload admission this is a gate, not a reservation: nothing
/// is charged for it. It is asked only of a request that will write: a
/// replay keeps its recorded answer, and control writes stay ungated so a
/// low store can still renew, abort and reclaim.
async fn refuse_low_volume(app: &ManagedApp, data_dir: &str) -> Result<()> {
    let root = app.vault.reservations().root().to_owned();
    let data_dir = data_dir.to_owned();
    crate::storage_job(move || {
        let data = root.join(data_dir);
        crate::space::refuse_low_volume([root.as_path(), data.as_path()]).map_err(Into::into)
    })
    .await
    .map_err(|_| Error::Internal)?
}

async fn read_json<T: serde::de::DeserializeOwned>(
    app: &ManagedApp,
    headers: &HeaderMap,
    body: axum::body::Body,
) -> Result<T> {
    require_json_content_type(headers)?;
    let length = declared_length(headers)?;
    let bytes = received(app, length, body, MAX_CONTROL_BODY as u64).await?;
    serde_json::from_slice(&bytes).map_err(|_| Error::Bad("Invalid JSON body"))
}

/// The reply fence of a managed read: a lease retired by a reload is a
/// 401 at entry and again before the reply is emitted, so a body computed
/// after the revocation is never sent.
fn reply_valid(identity: &crate::auth::Identity) -> Result<()> {
    if identity.valid() {
        Ok(())
    } else {
        Err(Error::Unauthorized)
    }
}

/// A path reservation id: exactly 64 lowercase hex characters; anything
/// else is `400 bad_request` (a malformed id is a client error, like a
/// malformed blob id on the v1 routes).
fn reservation_id(raw: &str) -> Result<reservations::Id> {
    crate::parse_id(raw)
}

/// A manifest id from a path, and a request id from a strict JSON body:
/// exactly 64 lowercase hex characters each.
fn parse_hex32(value: &str) -> Result<reservations::Id> {
    crate::parse_id(value)
}

/// A malformed manifest path id is the unknown-sweep envelope (the GC
/// plan routes treat a malformed plan id the same way: the caller is
/// asking about a plan that cannot exist).
fn manifest_id(raw: &str) -> Result<reservations::Id> {
    parse_hex32(raw).map_err(|_| {
        Error::Envelope(
            StatusCode::NOT_FOUND,
            "unknown_sweep",
            "No sealed sweep manifest under this id",
        )
    })
}

fn lease_json(lease: Lease) -> Value {
    match lease {
        Lease::Active { remaining } => {
            json!({"state": "active", "remaining_s": remaining.as_secs()})
        }
        Lease::InGrace { remaining } => {
            json!({"state": "grace", "remaining_s": remaining.as_secs()})
        }
        Lease::Abandoned => json!({"state": "abandoned"}),
    }
}

fn summary_json(s: &Summary) -> Value {
    json!({
        "id": hex::encode(s.id),
        "seq": s.seq,
        "target": hex::encode(s.target),
        "length": s.length,
        "generation": s.generation,
        "state": s.state.as_str(),
        "lease": lease_json(s.lease),
        "lease_term_s": s.lease_term.as_secs(),
        "grace_term_s": s.grace_term.as_secs(),
    })
}

fn admission_json(a: &Admission) -> Value {
    json!({
        "id": hex::encode(a.id),
        "target": hex::encode(a.target),
        "length": a.length,
        "generation": a.generation,
    })
}

fn manifest_json(m: &reservations::SweepManifest) -> Value {
    json!({
        "manifest": hex::encode(m.manifest),
        "sealed_at": m.sealed_unix_micros,
        "entries": m.entries.iter().map(|e| json!({
            "id": hex::encode(e.id),
            "generation": e.generation,
            "state": e.state.as_str(),
            "length": e.length,
        })).collect::<Vec<_>>(),
    })
}

fn receipt_json(r: &reservations::SweepReceipt) -> Value {
    json!({
        "manifest": hex::encode(r.manifest),
        "request": hex::encode(r.request),
        "reclaimed_at": r.reclaimed_unix_micros,
        "entries": r.entries.iter().map(|e| json!({
            "id": hex::encode(e.id),
            "target": hex::encode(e.target),
            "length": e.length,
            "generation": e.generation,
        })).collect::<Vec<_>>(),
    })
}

/// One committed history entry's header. The frame bytes travel
/// separately (the entry read's octet-stream body).
fn entry_json(h: &LogHeader) -> Value {
    json!({
        "seq": h.seq,
        "request": hex::encode(h.request),
        "reservation": hex::encode(h.reservation),
        "target": hex::encode(h.target),
        "length": h.length,
        "generation": h.generation,
        "frame_len": h.frame_len,
        "unix_micros": h.unix_micros,
    })
}

fn pin_json(p: &PinRoot) -> Value {
    json!({
        "label": p.label,
        "target": hex::encode(p.target),
        "unix_micros": p.unix_micros,
    })
}

fn restore_json(r: &RestoreRoot) -> Value {
    json!({
        "request": hex::encode(r.request),
        "state": r.state.as_str(),
        "targets": r.targets.iter().map(hex::encode).collect::<Vec<_>>(),
        "unix_micros": r.unix_micros,
        "completed_unix_micros": r.completed_unix_micros,
    })
}

/// A path sequence number: 1..=20 ASCII digits. A malformed or unknown
/// sequence is the unknown-entry envelope (the caller is asking about an
/// entry that cannot exist, like the malformed-manifest rule).
fn entry_seq(raw: &str) -> Result<u64> {
    let ok =
        !raw.is_empty() && raw.len() <= 20 && raw.bytes().all(|b| b.is_ascii_digit()) && raw != "0";
    if !ok {
        return Err(Error::Envelope(
            StatusCode::NOT_FOUND,
            "unknown_entry",
            "No committed history entry under this sequence number",
        ));
    }
    // Shape is checked above; the parse cannot fail or overflow.
    Ok(raw.parse::<u64>().unwrap_or(u64::MAX))
}

/// Typed reservations outcomes map onto the managed wire vocabulary; the
/// codes below are the only codes these routes ever answer with (besides
/// the generic §2/§3 auth and framing errors).
fn map_reservation_err(e: reservations::Error) -> Error {
    use reservations::Error as E;
    match e {
        E::NotFound(_) => Error::Envelope(
            StatusCode::NOT_FOUND,
            "unknown_reservation",
            "No reservation under this id",
        ),
        E::GenerationMismatch { .. } => Error::Envelope(
            StatusCode::CONFLICT,
            "generation_stale",
            "The reservation moved since the caller last saw it; re-read it",
        ),
        E::WrongState { .. } => Error::Envelope(
            StatusCode::CONFLICT,
            "wrong_state",
            "The operation does not apply in the reservation's current state",
        ),
        E::TargetTaken(_) => Error::Envelope(
            StatusCode::CONFLICT,
            "target_taken",
            "The content id is already retained or reserved",
        ),
        E::LengthMismatch { .. } => Error::Envelope(
            StatusCode::CONFLICT,
            "length_mismatch",
            "Staged length does not match the reservation",
        ),
        E::HashMismatch { .. } => Error::HashMismatch,
        E::TooLarge { .. } => Error::TooLarge,
        E::Invalid(what) => Error::Bad(what),
        E::RetainedConflict => Error::Envelope(
            StatusCode::CONFLICT,
            "retained_conflict",
            "A retained entry exists that does not verify to this content id; it was left untouched",
        ),
        E::LedgerFull(_) => Error::Envelope(
            StatusCode::INSUFFICIENT_STORAGE,
            "insufficient_storage",
            "The reservation ledger is full",
        ),
        E::UnknownSweep => Error::Envelope(
            StatusCode::NOT_FOUND,
            "unknown_sweep",
            "No sealed sweep manifest under this id",
        ),
        E::SweepConflict => Error::Envelope(
            StatusCode::CONFLICT,
            "sweep_conflict",
            "A committed receipt or a live seal governs this manifest",
        ),
        E::SweepDrift { .. } => Error::Envelope(
            StatusCode::CONFLICT,
            "sweep_drift",
            "A bound reservation moved after the seal; the seal was retired unexecuted",
        ),
        E::NotAbandoned { .. } => Error::Envelope(
            StatusCode::CONFLICT,
            "grace_pending",
            "A sealed reservation is still protected by its lease or grace",
        ),
        E::SweepExpired => Error::Envelope(
            StatusCode::CONFLICT,
            "sweep_expired",
            "The sealed sweep manifest passed its lifetime and was retired; seal a fresh one",
        ),
        E::SweepFull(_) => Error::Envelope(
            StatusCode::INSUFFICIENT_STORAGE,
            "sweep_full",
            "Too many sealed sweep manifests are retained",
        ),
        E::RequestConflict => Error::Envelope(
            StatusCode::CONFLICT,
            "request_conflict",
            "The append request id is already committed with different bytes or a different reservation",
        ),
        E::LogFull(_) => Error::Envelope(
            StatusCode::INSUFFICIENT_STORAGE,
            "log_full",
            "The bounded vault log is at its entry cap; history is preserved",
        ),
        // Fail closed: a managed server cannot see NotManaged (it is bound
        // to a validated managed store), and on-disk corruption never
        // becomes a 4xx.
        E::NotManaged(_) | E::Corrupt(_) => Error::Internal,
        E::Io(kind) => Error::Io(kind),
    }
}

/// Typed roots outcomes map onto the same wire vocabulary.
fn map_roots_err(e: crate::roots::Error) -> Error {
    use crate::roots::Error as E;
    match e {
        E::UnknownPin => Error::Envelope(
            StatusCode::NOT_FOUND,
            "unknown_pin",
            "No pin root under this label",
        ),
        E::UnknownRestore => Error::Envelope(
            StatusCode::NOT_FOUND,
            "unknown_restore",
            "No restore root under this request id",
        ),
        E::UnknownObject => Error::Envelope(
            StatusCode::NOT_FOUND,
            "unknown_object",
            "A named target is not in the retained namespace",
        ),
        E::PinConflict => Error::Envelope(
            StatusCode::CONFLICT,
            "pin_conflict",
            "The label is pinned to a different target; delete it explicitly to change it",
        ),
        E::RequestConflict => Error::Envelope(
            StatusCode::CONFLICT,
            "request_conflict",
            "The request id is registered with different targets",
        ),
        E::PinFull(_) => Error::Envelope(
            StatusCode::INSUFFICIENT_STORAGE,
            "pin_full",
            "The bounded pin registry is full",
        ),
        E::RestoreFull(_) => Error::Envelope(
            StatusCode::INSUFFICIENT_STORAGE,
            "restore_full",
            "The bounded restore registry is full",
        ),
        E::TooLarge { .. } => Error::TooLarge,
        E::Invalid(what) => Error::Bad(what),
        // Fail closed: corruption never becomes a 4xx.
        E::Corrupt(_) => Error::Internal,
        E::Io(kind) => Error::Io(kind),
    }
}

// ---- handlers ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReserveBody {
    target: String,
    length: u64,
}

pub(super) async fn reserve(
    State(app): State<ManagedApp>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
    // Held until the awaited reserve completes; see http::UploadPermit.
    _permit: UploadPermit,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Result<Response> {
    let req: ReserveBody = read_json(&app, &headers, body).await?;
    // Final entry gate before any mutation-capable work: a lease retired
    // by a reload never enters the reservation decision. The guard is
    // held through the write, so reload drain observes completion.
    let _entered = identity.try_enter().ok_or(Error::Unauthorized)?;
    let target = parse_hex32(&req.target)?;
    if !(1..=MAX_CONTENT).contains(&req.length) {
        return Err(Error::TooLarge);
    }
    let reservations = app.vault.reservations().clone();
    let outcome = crate::storage_job(move || reservations.create(target, req.length))
        .await
        .map_err(|_| Error::Internal)?;
    match outcome {
        Ok(summary) => Ok((StatusCode::CREATED, Json(summary_json(&summary))).into_response()),
        Err(err @ reservations::Error::TargetTaken(_)) => {
            // Lost-reply replay: reserving the same content id with the same
            // length while the reservation it created is still live answers
            // that reservation, like a v1 blob PUT answers 200 for an
            // existing blob. Any other taken state is the conflict.
            if let Ok(Some(live)) = app.vault.reservations().live_for_target(&target)
                && live.length == req.length
            {
                return Ok((StatusCode::OK, Json(summary_json(&live))).into_response());
            }
            Err(map_reservation_err(err))
        }
        Err(e) => Err(map_reservation_err(e)),
    }
}

pub(super) async fn status(
    State(app): State<ManagedApp>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
    Path(id_raw): Path<String>,
) -> Result<Response> {
    reply_valid(&identity)?;
    let id = reservation_id(&id_raw)?;
    let summary = app
        .vault
        .reservations()
        .get(&id)
        .map_err(map_reservation_err)?;
    reply_valid(&identity)?;
    Ok(Json(summary_json(&summary)).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GenerationBody {
    generation: u64,
}

pub(super) async fn stage(
    State(app): State<ManagedApp>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
    // Held until the awaited staging decision completes.
    _permit: UploadPermit,
    Path(id_raw): Path<String>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Result<Response> {
    let id = reservation_id(&id_raw)?;
    let generation = single(&headers, "x-ssync-generation")?
        .ok_or(Error::Bad("X-SSync-Generation required"))
        .and_then(super::decimal)?;
    require_octet_stream(&headers)?;
    let length = declared_length(&headers)?;
    if !(1..=MAX_CONTENT).contains(&length) {
        return Err(Error::TooLarge);
    }
    // Only a first stage writes. Against a reservation that is no longer
    // `reserved` the module refuses without touching the disk, so a replay
    // keeps its recorded answer.
    if app
        .vault
        .reservations()
        .get(&id)
        .is_ok_and(|summary| summary.state == reservations::State::Reserved)
    {
        refuse_low_volume(&app, reservations::STAGING_DIR).await?;
    }
    let bytes = received(&app, length, body, MAX_CONTENT).await?;
    // Final entry gate before any mutation-capable work: a lease retired
    // by a reload never enters the staging decision. The guard is held
    // through the write, so reload drain observes completion.
    let _entered = identity.try_enter().ok_or(Error::Unauthorized)?;
    let (outcome, digest) = {
        let reservations = app.vault.reservations().clone();
        crate::storage_job(move || {
            let outcome = reservations.stage(&id, generation, &bytes);
            // The lost-reply replay below compares the staged content's
            // digest; hashing is blocking-scale work and stays on the
            // worker.
            let digest = match &outcome {
                Err(
                    reservations::Error::WrongState { .. }
                    | reservations::Error::GenerationMismatch { .. },
                ) => Some(*blake3::hash(&bytes).as_bytes()),
                _ => None,
            };
            (outcome, digest)
        })
        .await
        .map_err(|_| Error::Internal)?
    };
    match outcome {
        Ok(summary) => Ok((StatusCode::CREATED, Json(summary_json(&summary))).into_response()),
        Err(
            err @ (reservations::Error::WrongState { .. }
            | reservations::Error::GenerationMismatch { .. }),
        ) => {
            // A replayed stage after a lost reply arrives with a stale
            // generation or against an already-staged reservation. The same
            // bytes are content-addressed idempotent, like a v1 blob PUT:
            // answer the durable summary with 200 and stage nothing again.
            let summary = app
                .vault
                .reservations()
                .get(&id)
                .map_err(map_reservation_err)?;
            if digest == Some(summary.target)
                && matches!(
                    summary.state,
                    reservations::State::Staged | reservations::State::Admitted
                )
            {
                return Ok((StatusCode::OK, Json(summary_json(&summary))).into_response());
            }
            Err(map_reservation_err(err))
        }
        Err(e) => Err(map_reservation_err(e)),
    }
}

pub(super) async fn renew(
    State(app): State<ManagedApp>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
    // Held until the awaited renewal completes.
    _permit: UploadPermit,
    Path(id_raw): Path<String>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Result<Response> {
    let id = reservation_id(&id_raw)?;
    let req: GenerationBody = read_json(&app, &headers, body).await?;
    // Final entry gate before any mutation-capable work: a lease retired
    // by a reload never enters the renewal decision. The guard is held
    // through the write, so reload drain observes completion.
    let _entered = identity.try_enter().ok_or(Error::Unauthorized)?;
    let generation = req.generation;
    let reservations = app.vault.reservations().clone();
    let summary = crate::storage_job(move || reservations.renew(&id, generation))
        .await
        .map_err(|_| Error::Internal)?
        .map_err(map_reservation_err)?;
    Ok(Json(summary_json(&summary)).into_response())
}

pub(super) async fn admit(
    State(app): State<ManagedApp>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
    // Held until the awaited admission completes.
    _permit: UploadPermit,
    Path(id_raw): Path<String>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Result<Response> {
    let id = reservation_id(&id_raw)?;
    let req: GenerationBody = read_json(&app, &headers, body).await?;
    // Final entry gate before any mutation-capable work: a lease retired
    // by a reload never enters the admission decision. The guard is held
    // through the write, so reload drain observes completion.
    let _entered = identity.try_enter().ok_or(Error::Unauthorized)?;
    // An already-admitted reservation replays its recorded outcome
    // regardless of the caller's generation (the module's own rule): a
    // lost admit reply retries safely. An open reservation is fenced by
    // the generation in the body.
    let current = app
        .vault
        .reservations()
        .get(&id)
        .map_err(map_reservation_err)?;
    let (status, generation) = if current.state == reservations::State::Admitted {
        (StatusCode::OK, 0)
    } else {
        (StatusCode::CREATED, req.generation)
    };
    let reservations = app.vault.reservations().clone();
    let admission = crate::storage_job(move || reservations.promote(&id, generation))
        .await
        .map_err(|_| Error::Internal)?
        .map_err(map_reservation_err)?;
    Ok((status, Json(admission_json(&admission))).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SealBody {}

pub(super) async fn seal(
    State(app): State<ManagedApp>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
    // Held until the awaited seal completes.
    _permit: UploadPermit,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Result<Response> {
    // The body is exactly `{}`: the eligible set is the server's decision,
    // never the caller's. Strict parsing keeps the surface closed.
    let _req: SealBody = read_json(&app, &headers, body).await?;
    // Final entry gate before any mutation-capable work: a lease retired
    // by a reload never enters the seal decision. The guard is held
    // through the write, so reload drain observes completion.
    let _entered = identity.try_enter().ok_or(Error::Unauthorized)?;
    let reservations = app.vault.reservations().clone();
    let manifest = crate::storage_job(move || reservations.sweep_seal())
        .await
        .map_err(|_| Error::Internal)?
        .map_err(map_reservation_err)?;
    // Always 200: sealing the same eligible set again is byte-exact
    // idempotent and answers the same manifest.
    Ok(Json(manifest_json(&manifest)).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReclaimBody {
    request_id: String,
}

pub(super) async fn reclaim(
    State(app): State<ManagedApp>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
    // Held until the awaited reclaim completes.
    _permit: UploadPermit,
    Path(manifest_raw): Path<String>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Result<Response> {
    let manifest = manifest_id(&manifest_raw)?;
    let req: ReclaimBody = read_json(&app, &headers, body).await?;
    let request = parse_hex32(&req.request_id)?;
    // Final entry gate before any mutation-capable work: a lease retired
    // by a reload never enters the reclaim decision. The guard is held
    // through the write, so reload drain observes completion.
    let _entered = identity.try_enter().ok_or(Error::Unauthorized)?;
    // A committed receipt is the durable completion proof: the first
    // execution answers 201, its exact replay — including after a
    // restart — answers 200 with the identical receipt, and a different
    // request id is the module's sweep conflict. The probe and the
    // reclaim run in order on one storage worker, so a failed probe never
    // reclaims.
    let reservations = app.vault.reservations().clone();
    let (created, receipt) = crate::storage_job(move || {
        let created = reservations.sweep_receipt(&manifest)?.is_none();
        let receipt = reservations.sweep_reclaim(&manifest, &request)?;
        Ok::<_, reservations::Error>((created, receipt))
    })
    .await
    .map_err(|_| Error::Internal)?
    .map_err(map_reservation_err)?;
    Ok((
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(receipt_json(&receipt)),
    )
        .into_response())
}

pub(super) async fn abort(
    State(app): State<ManagedApp>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
    // Held until the awaited abort completes.
    _permit: UploadPermit,
    Path(id_raw): Path<String>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Result<Response> {
    let id = reservation_id(&id_raw)?;
    let req: GenerationBody = read_json(&app, &headers, body).await?;
    // Final entry gate before any mutation-capable work: a lease retired
    // by a reload never enters the abort decision. The guard is held
    // through the write, so reload drain observes completion.
    let _entered = identity.try_enter().ok_or(Error::Unauthorized)?;
    // The module's own replay rule already covers a lost abort reply: a
    // reservation aborted in a prior execution answers its recorded
    // summary at any generation, while a live reservation is fenced by
    // the generation in the body.
    let generation = req.generation;
    let reservations = app.vault.reservations().clone();
    let summary = crate::storage_job(move || reservations.abort(&id, generation))
        .await
        .map_err(|_| Error::Internal)?
        .map_err(map_reservation_err)?;
    Ok(Json(summary_json(&summary)).into_response())
}

/// A path request id (append lookup): exactly 64 lowercase hex
/// characters; anything else is the unknown envelope — the caller is
/// asking about a request that cannot exist.
fn request_id(raw: &str) -> Result<reservations::Id> {
    parse_hex32(raw).map_err(|_| {
        Error::Envelope(
            StatusCode::NOT_FOUND,
            "unknown_request",
            "No committed request under this id",
        )
    })
}

/// The same rule on the restore routes, with the route's own envelope.
fn restore_request_id(raw: &str) -> Result<reservations::Id> {
    parse_hex32(raw).map_err(|_| {
        Error::Envelope(
            StatusCode::NOT_FOUND,
            "unknown_restore",
            "No restore root under this request id",
        )
    })
}

pub(super) async fn append(
    State(app): State<ManagedApp>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
    // Held until the awaited append decision completes.
    _permit: UploadPermit,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Result<Response> {
    let request = single(&headers, "x-ssync-request")?
        .ok_or(Error::Bad("X-SSync-Request required"))
        .and_then(parse_hex32)?;
    let reservation = single(&headers, "x-ssync-reservation")?
        .ok_or(Error::Bad("X-SSync-Reservation required"))
        .and_then(parse_hex32)?;
    let generation = single(&headers, "x-ssync-generation")?
        .ok_or(Error::Bad("X-SSync-Generation required"))
        .and_then(super::decimal)?;
    require_octet_stream(&headers)?;
    let length = declared_length(&headers)?;
    if length == 0 {
        return Err(Error::Bad("Empty append frame"));
    }
    if length > MAX_FRAME {
        return Err(Error::TooLarge);
    }
    // Only a first execution writes. A committed request id answers its
    // recorded outcome and appends nothing, so it is never refused here.
    if app
        .vault
        .log()
        .header_for_request(&request)
        .map_err(map_reservation_err)?
        .is_none()
    {
        refuse_low_volume(&app, LOG_DIR).await?;
    }
    let frame = received(&app, length, body, MAX_FRAME).await?;
    // Final entry gate before any mutation-capable work: a lease retired
    // by a reload never enters the append decision. The guard is held
    // through the write, so reload drain observes completion.
    let _entered = identity.try_enter().ok_or(Error::Unauthorized)?;
    // The module decides everything: a committed request id replays its
    // recorded outcome (200, nothing appended); the first execution
    // admits the staged bytes and commits the history entry (201).
    let (created, header) = {
        let reservations = app.vault.reservations().clone();
        let log = app.vault.log().clone();
        crate::storage_job(move || {
            reservations.append_to(&log, &request, &reservation, generation, &frame)
        })
        .await
        .map_err(|_| Error::Internal)?
        .map_err(map_reservation_err)?
    };
    let admission = Admission {
        id: header.reservation,
        target: header.target,
        length: header.length,
        generation: header.generation,
    };
    Ok((
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(json!({
            "created": created,
            "entry": entry_json(&header),
            "admission": admission_json(&admission),
        })),
    )
        .into_response())
}

pub(super) async fn log_head(
    State(app): State<ManagedApp>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
) -> Result<Response> {
    reply_valid(&identity)?;
    let head = app.vault.log().head();
    reply_valid(&identity)?;
    Ok(Json(json!({ "head": head })).into_response())
}

/// The reply headers of one committed history entry read: the entry
/// header travels as `x-ssync-*` metadata and the exact frame bytes are
/// the octet-stream body.
fn entry_headers(h: &LogHeader) -> [(header::HeaderName, String); 9] {
    use axum::http::HeaderName;
    [
        (header::CONTENT_TYPE, "application/octet-stream".to_string()),
        (header::CONTENT_LENGTH, h.frame_len.to_string()),
        (HeaderName::from_static("x-ssync-seq"), h.seq.to_string()),
        (
            HeaderName::from_static("x-ssync-request"),
            hex::encode(h.request),
        ),
        (
            HeaderName::from_static("x-ssync-reservation"),
            hex::encode(h.reservation),
        ),
        (
            HeaderName::from_static("x-ssync-target"),
            hex::encode(h.target),
        ),
        (
            HeaderName::from_static("x-ssync-length"),
            h.length.to_string(),
        ),
        (
            HeaderName::from_static("x-ssync-generation"),
            h.generation.to_string(),
        ),
        (
            HeaderName::from_static("x-ssync-unix-micros"),
            h.unix_micros.to_string(),
        ),
    ]
}

pub(super) async fn log_entry(
    State(app): State<ManagedApp>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
    Path(seq_raw): Path<String>,
) -> Result<Response> {
    reply_valid(&identity)?;
    let seq = entry_seq(&seq_raw)?;
    let head = app.vault.log().head();
    if seq > head {
        return Err(Error::Envelope(
            StatusCode::NOT_FOUND,
            "unknown_entry",
            "No committed history entry under this sequence number",
        ));
    }
    // The frame is materialized against the reply budget before it is
    // read, so an entry reply waits its turn like every bulk reply.
    let lease = app.replies.reserve(MAX_FRAME as usize).await;
    let frame = {
        let log = app.vault.log().clone();
        crate::storage_job(move || log.frame_of(seq))
            .await
            .map_err(|_| Error::Internal)?
            .map_err(map_reservation_err)?
    };
    let h = app
        .vault
        .log()
        .header_of(seq)
        .map_err(map_reservation_err)?;
    reply_valid(&identity)?;
    Ok((StatusCode::OK, entry_headers(&h), lease.attach(frame)).into_response())
}

pub(super) async fn log_request(
    State(app): State<ManagedApp>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
    Path(request_raw): Path<String>,
) -> Result<Response> {
    reply_valid(&identity)?;
    let request = request_id(&request_raw)?;
    let header = app
        .vault
        .log()
        .header_for_request(&request)
        .map_err(map_reservation_err)?
        .ok_or(Error::Envelope(
            StatusCode::NOT_FOUND,
            "unknown_request",
            "No committed request under this id",
        ))?;
    reply_valid(&identity)?;
    Ok(Json(entry_json(&header)).into_response())
}

/// A path page cursor: 0 to 20 ASCII digits (`0` replays from the first
/// committed entry). Anything else is a 400 — a malformed cursor is a
/// client error, like a malformed id. A cursor at or past the head is not
/// an error: the page is simply empty (the caller is caught up).
fn page_cursor(raw: &str) -> Result<u64> {
    let ok = !raw.is_empty() && raw.len() <= 20 && raw.bytes().all(|b| b.is_ascii_digit());
    if !ok {
        return Err(Error::Bad("Invalid page cursor"));
    }
    // Shape is checked above; the parse cannot fail or overflow.
    Ok(raw.parse::<u64>().unwrap_or(u64::MAX))
}

/// The paginated history replay: every committed entry with
/// `seq > after`, in ascending order, bounded by the vault module's page
/// rules (at most [`MAX_PAGE_ENTRIES`] entries and at most
/// [`MAX_PAGE_FRAME_BYTES`] frame bytes per page, the first available
/// entry always included). Each entry object carries the exact frame
/// bytes hex-encoded; every frame is read from disk and re-verified, so
/// damaged history is a 500, never a wrong byte. Only committed history
/// is replayable: staged, aborted and reclaimed work never appears in
/// any page.
pub(super) async fn log_page(
    State(app): State<ManagedApp>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
    Path(after_raw): Path<String>,
) -> Result<Response> {
    reply_valid(&identity)?;
    let after = page_cursor(&after_raw)?;
    // A page reply is the largest managed reply: reserve its worst-case
    // wire size before the page is materialized, so page reads wait their
    // turn in the shared reply budget instead of piling frames into
    // memory.
    let lease = app.replies.reserve(MAX_PAGE_REPLY).await;
    let (head, page) = {
        let log = app.vault.log().clone();
        crate::storage_job(move || log.page(after))
            .await
            .map_err(|_| Error::Internal)?
            .map_err(map_reservation_err)?
    };
    let entries = page
        .iter()
        .map(|(h, frame)| {
            let mut v = entry_json(h);
            v["frame"] = json!(hex::encode(frame));
            v
        })
        .collect::<Vec<_>>();
    let payload = serde_json::to_vec(&json!({ "head": head, "entries": entries }))
        .map_err(|_| Error::Internal)?;
    reply_valid(&identity)?;
    Ok((
        [(header::CONTENT_TYPE, "application/json")],
        lease.attach(payload),
    )
        .into_response())
}

/// The authenticated retained-byte read: only an entry that exists in the
/// permanently retained namespace is served, verified in full before any
/// byte is sent (exact length and BLAKE3 digest equal to the content id).
/// The staging area — reserved, staged, aborted or reclaimed bytes — is
/// never addressable by this route: the only bytes it can ever answer
/// are committed bytes admitted through admit or append.
pub(super) async fn retained_get(
    State(app): State<ManagedApp>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
    Path(target_raw): Path<String>,
) -> Result<Response> {
    reply_valid(&identity)?;
    let target = parse_hex32(&target_raw)?;
    let retained = {
        let reservations = app.vault.reservations().clone();
        crate::storage_job(move || reservations.is_retained(&target))
            .await
            .map_err(|_| Error::Internal)?
    };
    if !retained {
        return Err(Error::Envelope(
            StatusCode::NOT_FOUND,
            "unknown_object",
            "A named target is not in the retained namespace",
        ));
    }
    // The bytes are materialized against the reply budget before they are
    // read, so a retained read waits its turn like every bulk reply.
    let lease = app.replies.reserve(MAX_CONTENT as usize).await;
    let bytes = {
        let reservations = app.vault.reservations().clone();
        crate::storage_job(move || reservations.retained_bytes(&target))
            .await
            .map_err(|_| Error::Internal)?
            .map_err(map_reservation_err)?
    };
    reply_valid(&identity)?;
    let length = bytes.len().to_string();
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (header::CONTENT_LENGTH, length),
            (header::ETAG, format!("\"{}\"", hex::encode(target))),
        ],
        lease.attach(bytes),
    )
        .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PinBody {
    target: String,
}

fn pin_label(raw: &str) -> Result<String> {
    if roots::valid_label(raw) {
        Ok(raw.to_string())
    } else {
        Err(Error::Bad("Invalid pin label"))
    }
}

pub(super) async fn pin_set(
    State(app): State<ManagedApp>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
    // Held until the awaited pin decision completes.
    _permit: UploadPermit,
    Path(label_raw): Path<String>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Result<Response> {
    let label = pin_label(&label_raw)?;
    let req: PinBody = read_json(&app, &headers, body).await?;
    let target = parse_hex32(&req.target)?;
    // Final entry gate before any mutation-capable work: a lease retired
    // by a reload never enters the pin decision. The guard is held
    // through the write, so reload drain observes completion.
    let _entered = identity.try_enter().ok_or(Error::Unauthorized)?;
    let (created, pin) = {
        let pins = app.vault.pins().clone();
        let reservations = app.vault.reservations().clone();
        crate::storage_job(move || pins.set(&reservations, &label, &target))
            .await
            .map_err(|_| Error::Internal)?
            .map_err(map_roots_err)?
    };
    Ok((
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(pin_json(&pin)),
    )
        .into_response())
}

pub(super) async fn pin_get(
    State(app): State<ManagedApp>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
    Path(label_raw): Path<String>,
) -> Result<Response> {
    reply_valid(&identity)?;
    let label = pin_label(&label_raw)?;
    let pin = app.vault.pins().get(&label).map_err(map_roots_err)?;
    reply_valid(&identity)?;
    Ok(Json(pin_json(&pin)).into_response())
}

pub(super) async fn pin_list(
    State(app): State<ManagedApp>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
) -> Result<Response> {
    reply_valid(&identity)?;
    let pins = app.vault.pins().list().map_err(map_roots_err)?;
    reply_valid(&identity)?;
    Ok(Json(json!({
        "pins": pins.iter().map(pin_json).collect::<Vec<_>>(),
    }))
    .into_response())
}

pub(super) async fn pin_delete(
    State(app): State<ManagedApp>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
    // Held until the awaited removal completes.
    _permit: UploadPermit,
    Path(label_raw): Path<String>,
) -> Result<Response> {
    let label = pin_label(&label_raw)?;
    // Final entry gate before any mutation-capable work: a lease retired
    // by a reload never enters the removal decision. The guard is held
    // through the write, so reload drain observes completion.
    let _entered = identity.try_enter().ok_or(Error::Unauthorized)?;
    let pins = app.vault.pins().clone();
    let removed = label.clone();
    crate::storage_job(move || pins.delete(&removed))
        .await
        .map_err(|_| Error::Internal)?
        .map_err(map_roots_err)?;
    Ok(Json(json!({ "deleted": label })).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RestoreBody {
    request_id: String,
    targets: Vec<String>,
}

pub(super) async fn restore_register(
    State(app): State<ManagedApp>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
    // Held until the awaited registration completes.
    _permit: UploadPermit,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Result<Response> {
    let req: RestoreBody = read_json(&app, &headers, body).await?;
    let request = parse_hex32(&req.request_id)?;
    let mut targets = Vec::with_capacity(req.targets.len());
    for raw in &req.targets {
        targets.push(parse_hex32(raw)?);
    }
    // Final entry gate before any mutation-capable work: a lease retired
    // by a reload never enters the registration decision. The guard is
    // held through the write, so reload drain observes completion.
    let _entered = identity.try_enter().ok_or(Error::Unauthorized)?;
    let (created, root) = {
        let restores = app.vault.restores().clone();
        let reservations = app.vault.reservations().clone();
        crate::storage_job(move || restores.register(&reservations, &request, &targets))
            .await
            .map_err(|_| Error::Internal)?
            .map_err(map_roots_err)?
    };
    Ok((
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(restore_json(&root)),
    )
        .into_response())
}

pub(super) async fn restore_get(
    State(app): State<ManagedApp>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
    Path(request_raw): Path<String>,
) -> Result<Response> {
    reply_valid(&identity)?;
    let request = restore_request_id(&request_raw)?;
    let root = app.vault.restores().get(&request).map_err(map_roots_err)?;
    reply_valid(&identity)?;
    Ok(Json(restore_json(&root)).into_response())
}

pub(super) async fn restore_complete(
    State(app): State<ManagedApp>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
    // Held until the awaited completion completes.
    _permit: UploadPermit,
    Path(request_raw): Path<String>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Result<Response> {
    // The body is exactly `{}`: completion carries no caller state.
    let _: SealBody = read_json(&app, &headers, body).await?;
    let request = restore_request_id(&request_raw)?;
    // Final entry gate before any mutation-capable work: a lease retired
    // by a reload never enters the completion decision. The guard is
    // held through the write, so reload drain observes completion.
    let _entered = identity.try_enter().ok_or(Error::Unauthorized)?;
    let root = {
        let restores = app.vault.restores().clone();
        crate::storage_job(move || restores.complete(&request))
            .await
            .map_err(|_| Error::Internal)?
            .map_err(map_roots_err)?
    };
    Ok(Json(restore_json(&root)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use hyper::service::Service;
    use std::sync::Arc;

    async fn call(router: &Router, req: Request<Body>) -> Response {
        hyper_util::service::TowerToHyperService::new(router.clone())
            .call(req)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn managed_query_string_authenticates_first_and_audits_once() {
        let dir = tempfile::tempdir().unwrap();
        let policy = crate::auth::Policy::from(
            crate::auth::Tokens::new(Some("rw_secret_token_for_managed_query_test_0001")).unwrap(),
        );
        let (audit, buf) = crate::audit::testing::collect();
        let lim_cfg = crate::opsconfig::Limits {
            auth_denials_per_second: 1,
            auth_denial_burst: 1,
            ..Default::default()
        };
        let limiter = crate::limits::Limiter::new(lim_cfg);
        let root = dir.path().join("managed-store");
        crate::managed::init(&root).unwrap();
        let vault = crate::vault::Vault::open(&root).unwrap();
        let scrub = Arc::new(crate::scrub::Scrub::new(false, 0));
        let ops = Arc::new(crate::Ops {
            limiter: Some(limiter),
            audit: Some(audit),
            stats_extended: false,
            watermark: None,
            scrub,
        });
        let router = managed_router(ManagedApp {
            policy,
            ops: ops.clone(),
            vault,
            replies: crate::reply::Budget::default(),
        });

        // 1. Unauthenticated query-string request: 401 before 400 query rejection.
        let req1 = Request::builder()
            .method(Method::GET)
            .uri("/v2/managed/log/head?probe=secret_query_1")
            .body(Body::empty())
            .unwrap();
        let res1 = call(&router, req1).await;
        assert_eq!(res1.status(), StatusCode::UNAUTHORIZED);

        // 2. Second unauthenticated query-string request: 429 + Connection: close (denial budget).
        let req2 = Request::builder()
            .method(Method::GET)
            .uri("/v2/managed/log/head?probe=secret_query_2")
            .body(Body::empty())
            .unwrap();
        let res2 = call(&router, req2).await;
        assert_eq!(res2.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            res2.headers()
                .get(header::CONNECTION)
                .and_then(|v| v.to_str().ok()),
            Some("close")
        );

        // 3. Authenticated query-string request: 400 Bad Request, audited exactly once.
        let req3 = Request::builder()
            .method(Method::GET)
            .uri("/v2/managed/log/head?probe=secret_query_3")
            .header(
                header::AUTHORIZATION,
                "Bearer rw_secret_token_for_managed_query_test_0001",
            )
            .body(Body::empty())
            .unwrap();
        let res3 = call(&router, req3).await;
        assert_eq!(res3.status(), StatusCode::BAD_REQUEST);

        // 4. Authenticated valid request without query: 200 OK.
        let req4 = Request::builder()
            .method(Method::GET)
            .uri("/v2/managed/log/head")
            .header(
                header::AUTHORIZATION,
                "Bearer rw_secret_token_for_managed_query_test_0001",
            )
            .body(Body::empty())
            .unwrap();
        let res4 = call(&router, req4).await;
        assert_eq!(res4.status(), StatusCode::OK);
        let _ = http_body_util::BodyExt::collect(res4.into_body())
            .await
            .unwrap();

        // Flush audit sink and verify: 4 requests, 4 contiguous request_end events, no leaks.
        drop((res1, res2, res3));
        drop(ops);
        crate::audit::testing::settle();
        let raw_lines = buf.lock().unwrap().clone();
        let raw = raw_lines.join("\n");
        assert!(!raw.contains("secret_query_"), "query string leaked: {raw}");
        assert!(
            !raw.contains("rw_secret_token_for_managed_query_test_0001"),
            "bearer token leaked: {raw}"
        );
        let lines: Vec<serde_json::Value> = raw_lines
            .iter()
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 4, "expected 4 request_end events, got: {raw}");
        let ids: Vec<u64> = lines
            .iter()
            .map(|v| v["request"].as_u64().unwrap())
            .collect();
        assert_eq!(ids, vec![0, 1, 2, 3], "request_id gap in audit: {ids:?}");
        assert_eq!(lines[0]["outcome"], "pre_entry_denied");
        assert_eq!(lines[1]["outcome"], "pre_entry_denied");
        assert_eq!(lines[2]["outcome"], "pre_entry_denied");
        assert_eq!(lines[2]["status"], 400);
        assert_eq!(lines[3]["outcome"], "completed");
        assert_eq!(lines[3]["status"], 200);
    }

    // ---- Explicit abort after an interrupted append (PROTOCOL.md §11.1) ----
    //
    // The decisions are the reservations and vault modules' own, pinned in
    // their tests; `vault::tests::precommit_append_resumes_unless_explicitly_aborted`
    // is the module twin of the cases below. What only the routes add is the
    // wire: the status, the content type and the body of each outcome. Every
    // request is driven through the production router in-process, over a real
    // store with the default limiter and an audit recorder. Nothing listens.

    /// A read-write credential of the in-process managed server.
    const TOKEN: &str = "_in-process-managed-abort-test-token_0123456789_-abcdefghij";
    /// The staged content, and the frame its appends carry.
    const BYTES: &[u8] = &[0x5a; 24];
    const FRAME: &[u8] = b"application frame of an interrupted append";
    /// Producer idempotence keys: 64 lowercase hex characters.
    const REQUEST: &str = "0505050505050505050505050505050505050505050505050505050505050505";
    const OTHER_REQUEST: &str = "0606060606060606060606060606060606060606060606060606060606060606";

    const JSON: &str = "application/json";
    const OCTET_STREAM: &str = "application/octet-stream";

    /// One drained reply: the status, the content type and the body bytes.
    #[derive(Debug)]
    struct Reply(u16, Option<String>, axum::body::Bytes);

    impl Reply {
        fn status(&self) -> u16 {
            self.0
        }

        fn content_type(&self) -> Option<&str> {
            self.1.as_deref()
        }

        fn body(&self) -> &[u8] {
            &self.2
        }

        fn json(&self) -> Value {
            assert_eq!(self.content_type(), Some(JSON), "{self:?}");
            serde_json::from_slice(self.body()).expect("the reply body is JSON")
        }

        /// A typed refusal: the status, and nothing on the wire but the
        /// envelope with its code and a message.
        fn error(&self, status: u16, code: &str) {
            assert_eq!(self.status(), status, "{self:?}");
            let body = self.json();
            assert_eq!(body.as_object().expect("an object").len(), 1, "{body}");
            assert_eq!(body["error"]["code"], json!(code), "{body}");
            let envelope = body["error"].as_object().expect("an envelope");
            assert_eq!(envelope.len(), 2, "{body}");
            assert!(
                body["error"]["message"]
                    .as_str()
                    .is_some_and(|m| !m.is_empty()),
                "{body}"
            );
        }
    }

    /// Drives one request through the router and drains its reply.
    async fn wire(router: &Router, req: Request<Body>) -> Reply {
        let response = call(router, req).await;
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let body = http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap()
            .to_bytes();
        Reply(status, content_type, body)
    }

    /// An authenticated request carrying exactly `body` under `content_type`.
    /// No connection is involved, so the request states the `Content-Length`
    /// a Hyper connection would have set from the wire.
    fn carrying(
        method: Method,
        uri: String,
        content_type: &'static str,
        body: Body,
        length: usize,
        extra: &[(&'static str, String)],
    ) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CONTENT_LENGTH, length.to_string());
        for (name, value) in extra {
            builder = builder.header(*name, value.as_str());
        }
        builder.body(body).unwrap()
    }

    /// An authenticated bodyless request.
    fn bare(method: Method, uri: String) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .body(Body::empty())
            .unwrap()
    }

    /// A control write: a strict JSON body of the generation the route fences by.
    fn control(method: Method, uri: String, body: Value) -> Request<Body> {
        let body = body.to_string();
        let length = body.len();
        carrying(method, uri, JSON, Body::from(body), length, &[])
    }

    /// One in-process managed server: the production router over a real
    /// store, with the default limiter and an audit recorder. Nothing listens.
    struct Served {
        router: Router,
        root: std::path::PathBuf,
        _dir: tempfile::TempDir,
    }

    fn served() -> Served {
        let dir = tempfile::tempdir().unwrap();
        let policy = crate::auth::Policy::from(crate::auth::Tokens::new(Some(TOKEN)).unwrap());
        let (audit, _lines) = crate::audit::testing::collect();
        let root = dir.path().join("managed-store");
        crate::managed::init(&root).unwrap();
        let ops = Arc::new(crate::Ops {
            limiter: Some(crate::limits::Limiter::new(
                crate::opsconfig::Limits::default(),
            )),
            audit: Some(audit),
            stats_extended: false,
            watermark: None,
            scrub: Arc::new(crate::scrub::Scrub::new(false, 0)),
        });
        Served {
            router: managed_router(ManagedApp {
                policy,
                ops,
                vault: crate::vault::Vault::open(&root).unwrap(),
                replies: crate::reply::Budget::default(),
            }),
            root,
            _dir: dir,
        }
    }

    /// A content reserved and staged through the routes.
    struct Staged {
        id: String,
        target: String,
        /// The generation of the `reserved` record: what the producer saw
        /// before staging, and a stale generation ever since.
        reserved_generation: u64,
        /// The generation of the `staged` record: the one an append carries.
        staged_generation: u64,
    }

    /// `POST /v2/managed/reservations` for the staged content at `length`.
    async fn reserve(router: &Router, target: &str, length: usize) -> Reply {
        let body = json!({"target": target, "length": length});
        wire(
            router,
            control(Method::POST, "/v2/managed/reservations".to_owned(), body),
        )
        .await
    }

    /// Reserves and stages the content; both writes answer `201`.
    async fn staged_content(router: &Router) -> Staged {
        let target = hex::encode(blake3::hash(BYTES).as_bytes());
        let created = reserve(router, &target, BYTES.len()).await;
        assert_eq!(created.status(), 201, "{created:?}");
        let body = created.json();
        assert_eq!(body["state"], json!("reserved"));
        assert_eq!(body["target"], json!(target));
        assert_eq!(body["length"], json!(BYTES.len()));
        let id = body["id"].as_str().unwrap().to_owned();
        let reserved_generation = body["generation"].as_u64().unwrap();

        let staged = wire(
            router,
            carrying(
                Method::PUT,
                format!("/v2/managed/reservations/{id}/stage"),
                OCTET_STREAM,
                Body::from(BYTES.to_vec()),
                BYTES.len(),
                &[("x-ssync-generation", reserved_generation.to_string())],
            ),
        )
        .await;
        assert_eq!(staged.status(), 201, "{staged:?}");
        let body = staged.json();
        assert_eq!(body["id"], json!(id));
        assert_eq!(body["state"], json!("staged"));
        let staged_generation = body["generation"].as_u64().unwrap();
        assert_eq!(staged_generation, reserved_generation + 1);
        Staged {
            id,
            target,
            reserved_generation,
            staged_generation,
        }
    }

    /// The append of `request` on the staged reservation. The frame is the
    /// declared length; `body` is what the peer delivers of it.
    fn append_request(
        staged: &Staged,
        request: &str,
        generation: u64,
        body: Body,
    ) -> Request<Body> {
        carrying(
            Method::POST,
            "/v2/managed/log".to_owned(),
            OCTET_STREAM,
            body,
            FRAME.len(),
            &[
                ("x-ssync-request", request.to_owned()),
                ("x-ssync-reservation", staged.id.clone()),
                ("x-ssync-generation", generation.to_string()),
            ],
        )
    }

    async fn send_append(
        router: &Router,
        staged: &Staged,
        request: &str,
        generation: u64,
    ) -> Reply {
        wire(
            router,
            append_request(staged, request, generation, Body::from(FRAME.to_vec())),
        )
        .await
    }

    /// `POST /v2/managed/reservations/{id}/{route}` with a generation body.
    async fn send_control(router: &Router, route: &str, id: &str, generation: u64) -> Reply {
        wire(
            router,
            control(
                Method::POST,
                format!("/v2/managed/reservations/{id}/{route}"),
                json!({"generation": generation}),
            ),
        )
        .await
    }

    async fn send_abort(router: &Router, staged: &Staged, generation: u64) -> Reply {
        send_control(router, "abort", &staged.id, generation).await
    }

    async fn send_admit(router: &Router, staged: &Staged, generation: u64) -> Reply {
        send_control(router, "admit", &staged.id, generation).await
    }

    /// `GET /v2/managed/reservations/{id}`: the summary object.
    async fn summary(router: &Router, id: &str) -> Value {
        let reply = wire(
            router,
            bare(Method::GET, format!("/v2/managed/reservations/{id}")),
        )
        .await;
        assert_eq!(reply.status(), 200, "{reply:?}");
        reply.json()
    }

    /// `GET /v2/managed/log/head`.
    async fn head(router: &Router) -> Value {
        let reply = wire(router, bare(Method::GET, "/v2/managed/log/head".to_owned())).await;
        assert_eq!(reply.status(), 200, "{reply:?}");
        reply.json()
    }

    /// `GET /v2/managed/log/requests/{request}`: the lost-reply lookup.
    async fn lookup(router: &Router, request: &str) -> Reply {
        wire(
            router,
            bare(Method::GET, format!("/v2/managed/log/requests/{request}")),
        )
        .await
    }

    /// `GET /v2/managed/retained/{target}`.
    async fn retained(router: &Router, target: &str) -> Reply {
        wire(
            router,
            bare(Method::GET, format!("/v2/managed/retained/{target}")),
        )
        .await
    }

    /// Takes every temporary name of the first history entry, so the entry
    /// commit of an append fails after its staged content was published: the
    /// cut the vault module's own test drives. The names are released on drop.
    struct CommitCut(Vec<std::path::PathBuf>);

    impl Drop for CommitCut {
        fn drop(&mut self) {
            for path in self.0.drain(..) {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    fn cut_entry_commit(root: &std::path::Path) -> CommitCut {
        // `ManagedLog::commit` tries sixteen `.tmp.<entry>.<attempt>` names.
        let entry = format!("{:020}.entry", 1);
        let paths = (0..16)
            .map(|attempt| {
                let path = root.join(LOG_DIR).join(format!(".tmp.{entry}.{attempt}"));
                std::fs::File::create_new(&path).unwrap();
                path
            })
            .collect();
        CommitCut(paths)
    }

    /// Nothing was released, admitted or committed: the reservation is still
    /// `staged` at the generation an append carries, the log is empty and no
    /// request is recorded.
    async fn assert_pending(server: &Served, staged: &Staged) {
        let summary = summary(&server.router, &staged.id).await;
        assert_eq!(summary["state"], json!("staged"), "{summary}");
        assert_eq!(
            summary["generation"],
            json!(staged.staged_generation),
            "{summary}"
        );
        assert_eq!(head(&server.router).await, json!({"head": 0}));
        lookup(&server.router, REQUEST)
            .await
            .error(404, "unknown_request");
    }

    /// A staged reservation whose first append was interrupted after its
    /// content was published and before its entry committed. The append
    /// answers the storage failure, and nothing is released, admitted or
    /// committed.
    async fn interrupted_append(server: &Served) -> Staged {
        let staged = staged_content(&server.router).await;
        let cut = {
            let _cut = cut_entry_commit(&server.root);
            send_append(&server.router, &staged, REQUEST, staged.staged_generation).await
        };
        cut.error(500, "internal");
        assert_pending(server, &staged).await;
        // The publication is durable already: the content is retained.
        let kept = retained(&server.router, &staged.target).await;
        assert_eq!(kept.status(), 200, "{kept:?}");
        assert_eq!(kept.content_type(), Some(OCTET_STREAM));
        assert_eq!(kept.body(), BYTES);
        staged
    }

    /// Runs a router case on a current-thread runtime with the time driver
    /// only. `#[tokio::test]` enables the I/O driver, whose signal driver
    /// creates a `socketpair`; a sandbox that refuses sockets would fail the
    /// case before its body starts. The handlers need time for the receive
    /// window, nothing else.
    fn on_time_only_runtime<F: std::future::Future>(case: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(case)
    }

    /// §11.2: an append interrupted before its entry commit resumes as its
    /// first attempt while the reservation is still `staged` at that
    /// generation. The identical retry is `201` with the entry and the
    /// admission; its own lost reply replays `200` and appends nothing.
    #[test]
    fn an_interrupted_append_resumes_as_a_first_append_through_the_router() {
        on_time_only_runtime(async {
            let server = served();
            let staged = interrupted_append(&server).await;

            let first =
                send_append(&server.router, &staged, REQUEST, staged.staged_generation).await;
            assert_eq!(first.status(), 201, "{first:?}");
            let reply = first.json();
            assert!(
                reply["entry"]["unix_micros"]
                    .as_u64()
                    .is_some_and(|t| t > 0),
                "{reply}"
            );
            let expected = |created: bool| {
                json!({
                    "created": created,
                    "entry": {
                        "seq": 1,
                        "request": REQUEST,
                        "reservation": staged.id,
                        "target": staged.target,
                        "length": BYTES.len(),
                        "generation": staged.staged_generation + 1,
                        "frame_len": FRAME.len(),
                        "unix_micros": reply["entry"]["unix_micros"],
                    },
                    "admission": {
                        "id": staged.id,
                        "target": staged.target,
                        "length": BYTES.len(),
                        "generation": staged.staged_generation + 1,
                    },
                })
            };
            assert_eq!(reply, expected(true));

            // One entry is committed, and the reservation is admitted at the
            // entry's generation.
            assert_eq!(head(&server.router).await, json!({"head": 1}));
            let recorded = lookup(&server.router, REQUEST).await;
            assert_eq!(recorded.status(), 200, "{recorded:?}");
            assert_eq!(recorded.json(), expected(true)["entry"]);
            let summary = summary(&server.router, &staged.id).await;
            assert_eq!(summary["state"], json!("admitted"), "{summary}");
            assert_eq!(
                summary["generation"],
                json!(staged.staged_generation + 1),
                "{summary}"
            );

            // The lost-reply replay answers the recorded outcome with `200` and
            // appends nothing, whatever generation it arrives with.
            let replay = send_append(&server.router, &staged, REQUEST, 0).await;
            assert_eq!(replay.status(), 200, "{replay:?}");
            assert_eq!(replay.json(), expected(false));
            assert_eq!(head(&server.router).await, json!({"head": 1}));
        })
    }

    /// §11.1: a stale abort does not abandon the pending append. It is
    /// `409 generation_stale` and changes nothing; the retry still resumes.
    #[test]
    fn a_stale_abort_leaves_an_interrupted_append_resumable_through_the_router() {
        on_time_only_runtime(async {
            let server = served();
            let staged = interrupted_append(&server).await;

            for stale in [0, staged.reserved_generation, staged.staged_generation + 1] {
                send_abort(&server.router, &staged, stale)
                    .await
                    .error(409, "generation_stale");
            }
            assert_pending(&server, &staged).await;

            let first =
                send_append(&server.router, &staged, REQUEST, staged.staged_generation).await;
            assert_eq!(first.status(), 201, "{first:?}");
            assert_eq!(first.json()["created"], json!(true));
            assert_eq!(head(&server.router).await, json!({"head": 1}));
        })
    }

    /// §11.1 step 4: an explicit abort after the publication keeps the
    /// content and commits no frame. The answer is `409 wrong_state`, the
    /// reservation is admitted one generation on, and the pending append is
    /// abandoned: nothing can replay it against the reservation any more.
    #[test]
    fn an_explicit_abort_abandons_an_interrupted_append_through_the_router() {
        on_time_only_runtime(async {
            let server = served();
            let staged = interrupted_append(&server).await;

            send_abort(&server.router, &staged, staged.staged_generation)
                .await
                .error(409, "wrong_state");

            // The content is retained; no frame was committed.
            let summary = summary(&server.router, &staged.id).await;
            assert_eq!(summary["state"], json!("admitted"), "{summary}");
            assert_eq!(
                summary["generation"],
                json!(staged.staged_generation + 1),
                "{summary}"
            );
            assert_eq!(head(&server.router).await, json!({"head": 0}));
            lookup(&server.router, REQUEST)
                .await
                .error(404, "unknown_request");
            let kept = retained(&server.router, &staged.target).await;
            assert_eq!(kept.status(), 200, "{kept:?}");
            assert_eq!(kept.body(), BYTES);

            // The uncommitted append is `409 wrong_state` now, at either
            // generation and under its own or a fresh request id.
            for generation in [staged.staged_generation, staged.staged_generation + 1] {
                for request in [REQUEST, OTHER_REQUEST] {
                    send_append(&server.router, &staged, request, generation)
                        .await
                        .error(409, "wrong_state");
                }
            }
            assert_eq!(head(&server.router).await, json!({"head": 0}));
            lookup(&server.router, OTHER_REQUEST)
                .await
                .error(404, "unknown_request");

            // A repeated abort answers `409 wrong_state` again, at any generation.
            for generation in [0, staged.staged_generation, staged.staged_generation + 1] {
                send_abort(&server.router, &staged, generation)
                    .await
                    .error(409, "wrong_state");
            }

            // The content id stays taken: the same length replays the admitted
            // reservation, a different length is the conflict.
            let again = reserve(&server.router, &staged.target, BYTES.len()).await;
            assert_eq!(again.status(), 200, "{again:?}");
            assert_eq!(again.json(), summary);
            reserve(&server.router, &staged.target, BYTES.len() - 1)
                .await
                .error(409, "target_taken");

            // Admit at any generation answers `200` with the admission object of
            // the generation the abort carried, + 1. Still nothing committed.
            for generation in [0, staged.staged_generation] {
                let admitted = send_admit(&server.router, &staged, generation).await;
                assert_eq!(admitted.status(), 200, "{admitted:?}");
                assert_eq!(
                    admitted.json(),
                    json!({
                        "id": staged.id,
                        "target": staged.target,
                        "length": BYTES.len(),
                        "generation": staged.staged_generation + 1,
                    })
                );
            }
            assert_eq!(head(&server.router).await, json!({"head": 0}));
        })
    }

    /// §11.1: an explicit abort that releases the reservation abandons an
    /// append that was interrupted before anything was published. The cut
    /// request is `400` and leaves the reservation `staged`; the abort
    /// answers `200` with the `released` summary, and the retry of the
    /// pending append is then `409 wrong_state`.
    #[test]
    fn a_releasing_abort_abandons_an_append_interrupted_in_flight_through_the_router() {
        on_time_only_runtime(async {
            let server = served();
            let staged = staged_content(&server.router).await;

            // The append request itself is cut: the peer's body ends early, and
            // then fails, before the declared length.
            let prefix = axum::body::Bytes::copy_from_slice(&FRAME[..FRAME.len() / 2]);
            let bodies = [
                Body::from_stream(futures_util::stream::once(futures_util::future::ready(
                    Ok::<_, std::io::Error>(prefix.clone()),
                ))),
                Body::from_stream(futures_util::stream::iter([
                    Ok::<_, std::io::Error>(prefix),
                    Err(std::io::Error::other("peer closed mid-body")),
                ])),
            ];
            for body in bodies {
                wire(
                    &server.router,
                    append_request(&staged, REQUEST, staged.staged_generation, body),
                )
                .await
                .error(400, "bad_request");
            }
            // Nothing was published: no retained entry answers yet.
            retained(&server.router, &staged.target)
                .await
                .error(404, "unknown_object");
            assert_pending(&server, &staged).await;

            // A stale abort is refused and changes nothing.
            send_abort(&server.router, &staged, staged.reserved_generation)
                .await
                .error(409, "generation_stale");
            assert_pending(&server, &staged).await;

            // The explicit abort releases the reservation one generation on.
            let released = send_abort(&server.router, &staged, staged.staged_generation).await;
            assert_eq!(released.status(), 200, "{released:?}");
            let reply = released.json();
            assert_eq!(reply["id"], json!(staged.id));
            assert_eq!(reply["target"], json!(staged.target));
            assert_eq!(reply["length"], json!(BYTES.len()));
            assert_eq!(reply["state"], json!("released"));
            assert_eq!(reply["generation"], json!(staged.staged_generation + 1));

            // A lost abort reply replays the recorded summary at any generation.
            let replay = send_abort(&server.router, &staged, 0).await;
            assert_eq!(replay.status(), 200, "{replay:?}");
            assert_eq!(replay.json(), reply);

            // The pending append is abandoned at either generation, and nothing
            // was committed or published.
            for generation in [staged.staged_generation, staged.staged_generation + 1] {
                send_append(&server.router, &staged, REQUEST, generation)
                    .await
                    .error(409, "wrong_state");
            }
            assert_eq!(head(&server.router).await, json!({"head": 0}));
            lookup(&server.router, REQUEST)
                .await
                .error(404, "unknown_request");
            retained(&server.router, &staged.target)
                .await
                .error(404, "unknown_object");

            // The content id is free again: the producer's retry reserves it
            // under a fresh identity.
            let again = reserve(&server.router, &staged.target, BYTES.len()).await;
            assert_eq!(again.status(), 201, "{again:?}");
            let again = again.json();
            assert_ne!(again["id"], json!(staged.id));
            assert_eq!(again["state"], json!("reserved"));
        })
    }
}
