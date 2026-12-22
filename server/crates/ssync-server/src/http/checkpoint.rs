use axum::{
    Extension,
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};

use super::{bearer_token, decimal, declared_length, single};
use crate::{
    App,
    checkpoint::{Bindings, CheckpointError, MAX, PutOutcome},
    error::{Error, Result},
    spool::Spool,
};

fn parse_hex32(s: &str, msg: &'static str) -> Result<[u8; 32]> {
    if s.len() != 64 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(Error::Bad(msg));
    }
    let mut out = [0u8; 32];
    hex::decode_to_slice(s, &mut out).map_err(|_| Error::Bad(msg))?;
    Ok(out)
}

fn parse_quoted_hex32(s: &str, msg: &'static str) -> Result<[u8; 32]> {
    let inner = s
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .ok_or(Error::Bad(msg))?;
    parse_hex32(inner, msg)
}

fn map_checkpoint_err(e: CheckpointError) -> Error {
    match e {
        // The message is a compile-time constant, never request data, so it
        // may join the strict 413 envelope like the other static texts.
        CheckpointError::OutOfRange(msg) => {
            Error::Envelope(StatusCode::PAYLOAD_TOO_LARGE, "too_large", msg)
        }
        CheckpointError::BadSeq(msg) => Error::Bad(msg),
        CheckpointError::Precondition(msg) => {
            Error::Envelope(StatusCode::PRECONDITION_FAILED, "precondition_failed", msg)
        }
        // Raw storage diagnostics stay in the bounded server-side channel;
        // the client sees only the generic internal envelope.
        CheckpointError::Damage(e) => {
            diagnostic!("checkpoint sidecar damage: {e:#}");
            Error::Internal
        }
    }
}

pub(super) async fn get(
    State(app): State<App>,
    axum::Extension(identity): axum::Extension<crate::auth::Identity>,
) -> Result<Response> {
    if !app.config.enable_checkpoint {
        return Err(Error::NotFound);
    }
    if !identity.valid() {
        return Err(Error::Unauthorized);
    }
    // Reserve the reply budget before the worker reads or allocates the
    // body: reply bytes are never materialized ahead of their reservation.
    // The lease travels inside the blocking worker so a handler cancelled
    // mid-read cannot release it while the read is still in flight; the
    // budget bounds concurrent GET materializations globally.
    let lease = app.replies.reserve(MAX as usize).await;
    let (result, lease) = tokio::task::spawn_blocking({
        let store = app.checkpoint.clone();
        move || (store.get(), lease)
    })
    .await
    .map_err(|_| Error::Internal)?;
    let Some((slot, body)) = result.map_err(map_checkpoint_err)? else {
        return Err(Error::NotFound);
    };
    // The lease must still be granted at the reply: a revocation that
    // raced the blocking read never serves checkpoint bytes.
    if !identity.valid() {
        return Err(Error::Unauthorized);
    }
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
            (header::ETAG, format!("\"{}\"", hex::encode(slot.etag))),
            (
                header::HeaderName::from_static("x-ssync-checkpoint-seq"),
                slot.bindings.seq.to_string(),
            ),
            (
                header::HeaderName::from_static("x-ssync-vault-etag"),
                format!("\"{}\"", hex::encode(slot.bindings.vault_etag)),
            ),
            (
                header::HeaderName::from_static("x-ssync-prefix"),
                hex::encode(slot.bindings.prefix),
            ),
        ],
        lease.attach(body),
    )
        .into_response())
}

pub(super) async fn put(
    State(app): State<App>,
    Extension(identity): Extension<crate::auth::Identity>,
    // Held until the awaited publication turn completes; see http::UploadPermit.
    _permit: super::UploadPermit,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    if !app.config.enable_checkpoint {
        return Err(Error::NotFound);
    }
    let token = bearer_token(&headers).ok_or(Error::Unauthorized)?;
    let authorized = app
        .config
        .checkpoint_publishers
        .as_ref()
        .is_some_and(|p| p.accepts(token.as_bytes()));
    if !authorized {
        return Err(Error::NotFound);
    }

    let ct = single(&headers, "content-type")?.ok_or(Error::Bad(
        "Content-Type: application/octet-stream required",
    ))?;
    if !ct.eq_ignore_ascii_case("application/octet-stream") {
        return Err(Error::Bad("Content-Type must be application/octet-stream"));
    }

    let length = declared_length(&headers)?;
    if !(1..=MAX).contains(&length) {
        return Err(Error::TooLarge);
    }

    let seq = decimal(
        single(&headers, "x-ssync-checkpoint-seq")?
            .ok_or(Error::Bad("X-SSync-Checkpoint-Seq required"))?,
    )?;
    if seq == 0 {
        return Err(Error::Bad("X-SSync-Checkpoint-Seq must be >= 1"));
    }
    let vault_etag = parse_quoted_hex32(
        single(&headers, "x-ssync-vault-etag")?.ok_or(Error::Bad("X-SSync-Vault-Etag required"))?,
        "Invalid quoted X-SSync-Vault-Etag",
    )?;
    let prefix = parse_hex32(
        single(&headers, "x-ssync-prefix")?.ok_or(Error::Bad("X-SSync-Prefix required"))?,
        "Invalid X-SSync-Prefix",
    )?;

    let expected = match (
        single(&headers, "if-match")?,
        single(&headers, "if-none-match")?,
    ) {
        (None, Some("*")) => None,
        (Some(v), None) => Some(parse_quoted_hex32(v, "Invalid quoted If-Match ETag")?),
        _ => {
            return Err(Error::Bad(
                "Exactly one valid checkpoint precondition required",
            ));
        }
    };

    let bindings = Bindings {
        seq,
        vault_etag,
        prefix,
    };

    // Pre-check vault state and cheap conditions before buffering body bytes.
    let (vault_etag_now, _) = match app.db.get_vault().await {
        Ok(v) => v,
        Err(Error::NotFound) => {
            return Err(Error::Envelope(
                StatusCode::PRECONDITION_FAILED,
                "precondition_failed",
                "Vault is not initialized",
            ));
        }
        Err(e) => return Err(e),
    };
    let vault_etag_now =
        parse_hex32(&vault_etag_now, "Invalid stored vault ETag").map_err(|_| Error::Internal)?;
    let (_, head, _) = app.db.stats().await?;
    app.checkpoint
        .precheck(expected, &bindings, vault_etag_now, head)
        .map_err(map_checkpoint_err)?;
    let expected_prefix = app.db.checkpoint_prefix(seq).await?;
    if bindings.prefix != expected_prefix {
        return Err(Error::Envelope(
            StatusCode::PRECONDITION_FAILED,
            "precondition_failed",
            "Checkpoint prefix does not match verified history",
        ));
    }

    // The spool and staged object can coexist, including the staged header.
    // Reserve their peak before reading any body bytes.
    // Track this body as active staging from admission through publication.
    let dir = app.blobs.directory();
    let _active = app.active.enter();
    let _hold = app.quota.reserve(&app, length).await?;
    let reservation = dir
        .reserve_write(crate::checkpoint::peak_allocation(length)?)
        .await?;
    let spool = {
        // With limits enabled the receive runs under the same 120 s
        // window as every v1 mutation body: a clean pre-entry overrun
        // replies 408 and the reservation below is released.
        let receive = Spool::receive(body, dir.clone(), MAX as usize);
        if app.ops.limiter.is_some() {
            tokio::time::timeout(std::time::Duration::from_secs(120), receive)
                .await
                .map_err(|_| Error::RequestTimeout)?
        } else {
            receive.await
        }
    }?;
    if spool.len() as u64 != length {
        return Err(Error::Bad("Content-Length does not match body length"));
    }
    // Final entry gate before any publication work: a lease retired by a
    // reload never enters the checkpoint write decision.
    let _entered = identity.try_enter().ok_or(Error::Unauthorized)?;

    // Stage on a blocking worker: stream the spool into private
    // same-filesystem staging, fsync it, and read it back with bounded
    // buffers. The lease keeps the directory alive for detached work, and a
    // stage whose handler dies before the fenced commit removes its own
    // file. The returned slot still faces the full fenced CAS turn below.
    let staged = {
        let checkpoint = app.checkpoint.clone();
        let bindings = bindings.clone();
        crate::storage_job(move || {
            let mut staged = checkpoint.stage(spool, expected, bindings, vault_etag_now, head)?;
            staged.reservation = Some(reservation);
            Ok::<_, crate::checkpoint::CheckpointError>(staged)
        })
        .await
        .map_err(|_| Error::Internal)?
        .map_err(map_checkpoint_err)?
    };

    // Re-check committed vault state, head, prefix, LOCK and damage fence in
    // the same ordered publication turn as the staged rename.
    let outcome = app
        .db
        .publish_checkpoint(
            &identity,
            app.checkpoint.clone(),
            expected,
            bindings,
            staged,
        )
        .await?
        .map_err(map_checkpoint_err)?;

    let (status, slot) = match outcome {
        PutOutcome::Created(slot) => (StatusCode::CREATED, slot),
        PutOutcome::Replaced(slot) => (StatusCode::OK, slot),
    };
    // The mutation-epoch bump for the publication happened inside the
    // serialized publication turn itself (see Db::publish_checkpoint), so
    // the durable decision and its GC plan invalidation are one step.
    Ok((
        status,
        [(header::ETAG, format!("\"{}\"", hex::encode(slot.etag)))],
        Bytes::new(),
    )
        .into_response())
}
