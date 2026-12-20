use axum::{
    Json,
    body::{Body, Bytes},
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{bearer_token, decimal, declared_length, single};
use crate::{
    App,
    error::{Error, Result},
    gc::{Coverage, CreateOutcome, CreatePlan, GcFault, Id, PlanStatus, SealStage},
    spool::Spool,
};

const MAX_CONTROL_BODY: usize = 4096;
const MAX_MARK_BODY: usize = 4096 * 32;

fn require_gc_operator(app: &App, headers: &HeaderMap) -> Result<()> {
    if !app.gc.enabled() {
        return Err(Error::NotFound);
    }
    let token = bearer_token(headers).ok_or(Error::Unauthorized)?;
    let authorized = app
        .config
        .gc_operators
        .as_ref()
        .is_some_and(|ops| ops.accepts(token.as_bytes()));
    if !authorized {
        return Err(Error::NotFound);
    }
    Ok(())
}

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

async fn read_json<T: serde::de::DeserializeOwned>(app: &App, body: Body) -> Result<T> {
    let length = MAX_CONTROL_BODY;
    let spool = receive(app, body, length).await?;
    let bytes = spool.into_bytes().map_err(|_| Error::Internal)?;
    serde_json::from_slice(&bytes).map_err(|_| Error::Bad("Invalid JSON body"))
}

/// The GC body receive, bounded like every v1 mutation body: with limits
/// enabled the receive runs under a 120 s window. A clean pre-entry
/// overrun replies 408; the body is incomplete and nothing was entered.
async fn receive(app: &App, body: Body, max: usize) -> Result<Spool> {
    let receive = Spool::receive(body, app.blobs.directory(), max);
    if app.ops.limiter.is_some() {
        tokio::time::timeout(std::time::Duration::from_secs(120), receive)
            .await
            .map_err(|_| Error::RequestTimeout)?
    } else {
        receive.await
    }
}

/// Typed GC faults map onto the wire contract exactly; nothing falls through
/// to a generic 400, so unknown plans are 404 and every conflict is a typed
/// JSON envelope.
fn map_gc_err(e: GcFault) -> Error {
    match e {
        // Typed 404 so a missing plan is distinguishable from a missing route.
        GcFault::Disabled | GcFault::UnknownPlan => {
            Error::Envelope(StatusCode::NOT_FOUND, "unknown_plan", "Unknown GC plan")
        }
        GcFault::InvalidFormat(msg) => Error::Bad(msg),
        GcFault::Busy => Error::Envelope(
            StatusCode::CONFLICT,
            "busy",
            "Another GC plan is already open",
        ),
        GcFault::RequestConflict => Error::Envelope(
            StatusCode::CONFLICT,
            "request_conflict",
            "Conflicting request_id reuse",
        ),
        GcFault::PageConflict => {
            Error::Envelope(StatusCode::CONFLICT, "page_conflict", "Mark page conflict")
        }
        GcFault::Incomplete => Error::Envelope(
            StatusCode::CONFLICT,
            "incomplete",
            "Plan totals do not match",
        ),
        GcFault::SealConflict => Error::Envelope(
            StatusCode::CONFLICT,
            "seal_conflict",
            "Conflicting seal parameters",
        ),
        GcFault::Expired => Error::Envelope(StatusCode::CONFLICT, "expired", "Plan has expired"),
        GcFault::Stale => Error::Envelope(StatusCode::CONFLICT, "stale", "Plan is stale"),
        GcFault::StaleCas => Error::Envelope(
            StatusCode::PRECONDITION_FAILED,
            "precondition_failed",
            "Stale If-Match ETag or precondition",
        ),
        GcFault::HeadMismatch(head) => Error::HeadMismatch(head),
        GcFault::SweepDisabled => Error::Envelope(
            StatusCode::CONFLICT,
            "sweep_disabled",
            "Sweep is disabled on this store",
        ),
        GcFault::UnsafeCoverage => Error::Envelope(
            StatusCode::CONFLICT,
            "unsafe_coverage",
            "Plan coverage is not sweep-safe",
        ),
        GcFault::GracePending => Error::Envelope(
            StatusCode::CONFLICT,
            "grace_pending",
            "Minimum grace period has not elapsed",
        ),
        GcFault::Quota => Error::Envelope(
            StatusCode::INSUFFICIENT_STORAGE,
            "insufficient_storage",
            "GC scratch quota exceeded",
        ),
        GcFault::SnapshotStale => Error::Envelope(
            StatusCode::CONFLICT,
            "stale",
            "Vault moved while the plan was decided",
        ),
        GcFault::InventoryUnsafe => Error::Envelope(
            StatusCode::INTERNAL_SERVER_ERROR,
            "inventory_unsafe",
            "Blob inventory is not a safe canonical snapshot",
        ),
        GcFault::Internal(_) => Error::Internal,
    }
}

fn status_json(s: &PlanStatus) -> Value {
    let mut obj = json!({
        "plan": s.plan,
        "state": s.state.name(),
        "head": s.head,
        "epoch": s.epoch,
        "marked_ids": s.marked_ids,
        "candidate_ids": s.candidate_ids,
        "candidate_bytes": s.candidate_bytes,
        "sweepable": s.sweepable,
        "reason": s.reason,
        "not_before": s.not_before,
        "expires_at": s.expires_at,
        "manifest_digest": s.manifest_digest,
    });
    if let Some((reclaimed_ids, reclaimed_bytes)) = s.reclaimed {
        obj["reclaimed_ids"] = json!(reclaimed_ids);
        obj["reclaimed_bytes"] = json!(reclaimed_bytes);
    }
    obj
}

fn status_response(status: PlanStatus, etag: String) -> Response {
    (
        StatusCode::OK,
        [(header::ETAG, format!("\"{etag}\""))],
        Json(status_json(&status)),
    )
        .into_response()
}

/// Read the committed vault conditions and the mutation epoch in one
/// coherent serialized worker turn (vault header, log head and epoch are
/// mutually consistent by construction). The vault must be initialized.
async fn checked_snapshot(app: &App) -> Result<crate::gc::CheckedSnapshot> {
    match app.db.gc_snapshot().await {
        Err(Error::NotFound) => Err(Error::Envelope(
            StatusCode::PRECONDITION_FAILED,
            "precondition_failed",
            "Vault is not initialized",
        )),
        other => other,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CreatePlanBody {
    request_id: String,
    head: u64,
    vault_etag: String,
    coverage: String,
}

pub(super) async fn create_plan(
    State(app): State<App>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
    // Held until the awaited plan decision completes; see http::UploadPermit.
    _permit: super::UploadPermit,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    require_gc_operator(&app, &headers)?;
    if !identity.valid() {
        return Err(Error::Unauthorized);
    }
    require_json_content_type(&headers)?;
    let length = declared_length(&headers)?;
    if length > MAX_CONTROL_BODY as u64 {
        return Err(Error::TooLarge);
    }
    let req: CreatePlanBody = read_json(&app, body).await?;
    // Final entry gate before any plan work: a lease retired by a reload
    // never enters the GC decision. The guard is held through the plan
    // decision, so reload drain observes completion.
    let _entered = identity.try_enter().ok_or(Error::Unauthorized)?;
    let coverage = Coverage::parse(&req.coverage).map_err(|_| Error::Bad("Invalid coverage"))?;
    let checked = checked_snapshot(&app).await?;

    let outcome = match app.gc.create_plan(
        CreatePlan {
            request_id: req.request_id,
            head: req.head,
            vault_etag: req.vault_etag,
            coverage,
        },
        checked,
    ) {
        Err(GcFault::SnapshotStale) => {
            // The snapshot moved between the committed read and the locked
            // decision: re-read to report the contract's head_mismatch.
            let (_, head_now, _) = app.db.stats().await?;
            return Err(Error::HeadMismatch(head_now));
        }
        other => other.map_err(map_gc_err)?,
    };

    let (status_code, plan) = match outcome {
        CreateOutcome::Created(p) => (StatusCode::CREATED, p),
        CreateOutcome::Reused(p) => (StatusCode::OK, p),
    };
    Ok((
        status_code,
        Json(json!({
            "plan": plan.plan,
            "state": plan.state.name(),
            "epoch": plan.epoch,
            "expires_at": plan.expires_at,
        })),
    )
        .into_response())
}

pub(super) async fn put_marks(
    State(app): State<App>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
    // Held until the awaited mark write completes; see http::UploadPermit.
    _permit: super::UploadPermit,
    Path((plan_id, page_raw)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    require_gc_operator(&app, &headers)?;
    require_octet_stream(&headers)?;
    let page = decimal(&page_raw)?;
    let length = declared_length(&headers)?;
    if length == 0 || length > MAX_MARK_BODY as u64 || length % 32 != 0 {
        return Err(Error::TooLarge);
    }
    let spool = receive(&app, body, MAX_MARK_BODY).await?;
    let bytes = spool.into_bytes().map_err(|_| Error::Internal)?;
    if bytes.is_empty() || bytes.len() % 32 != 0 || bytes.len() as u64 != length {
        return Err(Error::TooLarge);
    }
    // Final entry gate before any mark work: a lease retired by a reload
    // never enters the GC decision. The guard is held through the mark
    // write, so reload drain observes completion.
    let _entered = identity.try_enter().ok_or(Error::Unauthorized)?;
    let (chunks, rest) = bytes.as_chunks::<32>();
    if !rest.is_empty() {
        return Err(Error::TooLarge);
    }
    let mut ids = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        ids.push(*chunk);
    }
    let created = app
        .gc
        .upload_mark(&plan_id, page, ids)
        .map_err(map_gc_err)?;
    Ok((
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Bytes::new(),
    )
        .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SealBody {
    pages: u64,
    ids: u64,
    digest: String,
}

pub(super) async fn seal_plan(
    State(app): State<App>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
    // Held until the awaited seal decision completes; see http::UploadPermit.
    _permit: super::UploadPermit,
    Path(plan_id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    require_gc_operator(&app, &headers)?;
    require_json_content_type(&headers)?;
    let length = declared_length(&headers)?;
    if length > MAX_CONTROL_BODY as u64 {
        return Err(Error::TooLarge);
    }
    let req: SealBody = read_json(&app, body).await?;
    if req.digest.len() != 64
        || !req
            .digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(Error::Bad("Invalid seal digest"));
    }
    let mut digest = [0u8; 32];
    hex::decode_to_slice(&req.digest, &mut digest)
        .map_err(|_| Error::Bad("Invalid seal digest"))?;
    // Final entry gate before any seal work: a lease retired by a reload
    // never enters the GC decision. The guard is held through the build
    // and commit, so reload drain observes completion.
    let _entered = identity.try_enter().ok_or(Error::Unauthorized)?;

    // Preflight while locked: identity, state, totals and mark digest are
    // validated *before* any inventory scan.
    let checked_pre = checked_snapshot(&app).await?;
    let intent = match app
        .gc
        .verify_seal(&plan_id, req.pages, req.ids, digest, &checked_pre)
        .map_err(map_gc_err)?
    {
        SealStage::Replayed(status, etag) => return Ok(status_response(status, etag)),
        SealStage::Ready(intent) => intent,
    };

    // Blocking validated stage: digest check over the durable pages, strict
    // canonical inventory scan (no content reads, no repairs) and a streaming
    // merge into a bounded durable manifest, under the per-plan scratch cap.
    // M05 aggregate budget: admitted after the preflight, before any blocking
    // work. The lease moves into the blocking closure: tokio cannot abort a
    // running closure when this handler future is cancelled, so the
    // reservation (worker slot, aggregate scratch/FD/RAM bounds and the
    // plan's one-live-build slot) follows the completed build through the
    // postflight and commit. A refusal is typed
    // (`busy`/`insufficient_storage`), retriable, and touches nothing.
    let blobs_dir = app.blobs.directory().root.join("blobs");
    let lease = app
        .gc
        .begin_inventory_build(&intent.plan)
        .map_err(map_gc_err)?;
    let plan_dir = app.gc.seal_plan_dir(&intent.plan).map_err(map_gc_err)?;
    let scratch_cap = app.gc.scratch_cap();
    let mem_records = app.gc.mem_records();
    let intent2 = intent.clone();
    let (build, _lease) = crate::storage_job(move || {
        let build =
            crate::gc::build_seal(&plan_dir, &blobs_dir, &intent2, scratch_cap, mem_records);
        (build, lease)
    })
    .await
    .map_err(|_| Error::Internal)?;
    let build = build.map_err(map_gc_err)?;
    // Re-read the checked conditions after the scan: the commit validates
    // coherence again around the freeze.
    let checked_post = checked_snapshot(&app).await?;

    let (status, etag) = app
        .gc
        .commit_seal(&intent, build, &checked_post)
        .map_err(map_gc_err)?;
    Ok(status_response(status, etag))
}

pub(super) async fn get_plan(
    State(app): State<App>,
    Path(plan_id): Path<String>,
    headers: HeaderMap,
) -> Result<Response> {
    require_gc_operator(&app, &headers)?;
    let (status, etag) = app.gc.status(&plan_id).map_err(map_gc_err)?;
    Ok(status_response(status, etag))
}

/// Parsed candidates query. Extractor rejections are handled manually so
/// every failure is a typed JSON envelope, and out-of-range pagination is
/// rejected rather than clamped.
fn parse_candidates_query(query: Option<&str>) -> Result<(Option<Id>, usize)> {
    let mut after: Option<Id> = None;
    let mut limit: Option<usize> = None;
    let mut seen_after = false;
    let mut seen_limit = false;
    if let Some(query) = query {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (key, value) = pair
                .split_once('=')
                .ok_or(Error::Bad("Invalid query string"))?;
            match key {
                "after" if !seen_after => {
                    seen_after = true;
                    if value.len() != 64
                        || !value
                            .bytes()
                            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    {
                        return Err(Error::Bad("Invalid after cursor"));
                    }
                    let mut id = [0u8; 32];
                    hex::decode_to_slice(value, &mut id)
                        .map_err(|_| Error::Bad("Invalid after cursor"))?;
                    after = Some(id);
                }
                "limit" if !seen_limit => {
                    seen_limit = true;
                    let parsed = decimal(value)?;
                    if parsed == 0 || parsed > 4096 {
                        return Err(Error::Bad("limit must be 1..=4096"));
                    }
                    limit = Some(parsed as usize);
                }
                _ => return Err(Error::Bad("Unknown or repeated query parameter")),
            }
        }
    }
    Ok((after, limit.unwrap_or(256)))
}

pub(super) async fn get_candidates(
    State(app): State<App>,
    uri: axum::http::Uri,
    Path(plan_id): Path<String>,
    headers: HeaderMap,
) -> Result<Response> {
    require_gc_operator(&app, &headers)?;
    let (after, limit) = parse_candidates_query(uri.query())?;
    // Pagination reads the durable manifest from disk with a binary search;
    // keep that off the runtime threads.
    let gc = app.gc.clone();
    let page = crate::storage_job(move || gc.candidates(&plan_id, after, limit))
        .await
        .map_err(|_| Error::Internal)?
        .map_err(map_gc_err)?;
    let items_json: Vec<Value> = page
        .items
        .into_iter()
        .map(|(id, bytes)| json!({"id": hex::encode(id), "bytes": bytes}))
        .collect();
    Ok(Json(json!({
        "items": items_json,
        "next": page.next.map(hex::encode),
    }))
    .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SweepBody {
    manifest_digest: String,
    request_id: String,
}

pub(super) async fn sweep_plan(
    State(app): State<App>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
    // Held until the awaited sweep decision completes; see http::UploadPermit.
    _permit: super::UploadPermit,
    Path(plan_id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    require_gc_operator(&app, &headers)?;
    require_json_content_type(&headers)?;
    let length = declared_length(&headers)?;
    if length > MAX_CONTROL_BODY as u64 {
        return Err(Error::TooLarge);
    }
    let if_match = single(&headers, "if-match")?
        .and_then(|v| v.strip_prefix('"').and_then(|s| s.strip_suffix('"')))
        .ok_or(Error::Bad("Quoted If-Match header required"))?
        .to_owned();
    let req: SweepBody = read_json(&app, body).await?;
    if req.manifest_digest.len() != 64
        || !req
            .manifest_digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(Error::Bad("Invalid manifest digest"));
    }
    // Final entry gate before any sweep work: a lease retired by a reload
    // never enters the GC decision. The guard is held through the sweep,
    // so reload drain observes completion.
    let _entered = identity.try_enter().ok_or(Error::Unauthorized)?;
    let stage = app
        .gc
        .authorize_physical_sweep(
            &plan_id,
            &if_match,
            &req.manifest_digest,
            &req.request_id,
            app.active.get(),
        )
        .map_err(map_gc_err)?;
    let receipt = match stage {
        crate::gc::PhysicalSweepStage::Replay(r) => r,
        crate::gc::PhysicalSweepStage::Execute(manifest_path) => {
            let blobs = app.blobs.clone();
            let reclaimed = crate::storage_job(move || blobs.reclaim_gc_manifest(&manifest_path))
                .await
                .map_err(|_| Error::Internal)??;
            app.gc
                .commit_physical_sweep(&plan_id, &if_match, &req.request_id, reclaimed)
                .map_err(map_gc_err)?
        }
    };
    Ok(status_response(receipt.status, receipt.etag))
}
