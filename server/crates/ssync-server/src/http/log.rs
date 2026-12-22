use std::time::Duration;

use axum::{
    Extension, Json,
    body::Body,
    extract::{Query, State, rejection::QueryRejection},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{decimal, limited, single};
use crate::{
    App,
    db::MAX_RECORD,
    error::{Error, Result},
    parse_id,
};

pub(super) async fn append(
    State(app): State<App>,
    Extension(identity): Extension<crate::auth::Identity>,
    // The permit must stay alive until the publication finishes.
    permit: super::UploadPermit,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    let length = super::declared_length(&headers)?;
    let id =
        parse_id(single(&headers, "x-ssync-record-id")?.ok_or(Error::Bad("Missing record ID"))?)?;
    let device = single(&headers, "x-ssync-device")?.map(str::to_owned);
    let expect = single(&headers, "x-ssync-expect-head")?
        .map(decimal)
        .transpose()?;
    if !(1..=MAX_RECORD as u64).contains(&length) {
        return Err(Error::TooLarge);
    }
    let dir = app.blobs.directory();
    app.db.admit_write().await?;
    // Track this body as active staging from admission through publication.
    let active = app.active.enter_owned();
    // A retried record is already stored and adds nothing.
    let charge = if app.quota.limit().is_some() && app.db.has_record(id).await? {
        0
    } else {
        length
    };
    let hold = app.quota.reserve(&app, charge).await?;
    let reservation = dir.reserve_write(length).await?;
    let bytes = limited(&app, length, body, MAX_RECORD).await?;
    let db = app.db.clone();
    let (new, seq) = app
        .quota
        .commit((hold, permit, active, reservation), async move {
            db.append(&identity, id, expect, bytes, device).await
        })
        .await?;
    Ok((
        if new {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(json!({"seq":seq})),
    )
        .into_response())
}

pub(super) async fn head(State(app): State<App>) -> Json<Value> {
    Json(json!({"seq":app.db.head()}))
}

#[derive(Deserialize)]
pub(super) struct Wait {
    after: u64,
    timeout_s: Option<u64>,
}

#[cfg(test)]
impl Wait {
    /// A direct-call test probe: the query is strict JSON on the wire, so
    /// only tests constructing a handler call need a field-level entry.
    pub(super) fn probe(after: u64, timeout_s: Option<u64>) -> Self {
        Self { after, timeout_s }
    }
}

pub(super) async fn wait(
    State(app): State<App>,
    Extension(identity): Extension<crate::auth::Identity>,
    query: std::result::Result<Query<Wait>, QueryRejection>,
) -> Result<Json<Value>> {
    let q = query.map_err(|_| Error::Bad("Invalid wait query"))?.0;
    let timeout = q.timeout_s.unwrap_or(30);
    if timeout > 60 {
        return Err(Error::Bad("timeout_s exceeds 60"));
    }
    // Long polls wake on their lease's revocation signal, never via a fake
    // head change; a retired lease is a 401 (no headers were sent yet).
    // The wake source is armed before the liveness check: a revocation
    // between authentication and this point is either seen by the check or
    // wakes the armed waiter, never lost in the gap between them (a lost
    // wake would park the poll until its timeout and then answer a head to
    // a retired lease).
    let revoke = identity.revoke_signal();
    let mut armed = revoke.as_ref().map(|sig| Box::pin(sig.notified()));
    if let Some(notified) = armed.as_mut() {
        notified.as_mut().enable();
    }
    if !identity.valid() {
        return Err(Error::Unauthorized);
    }
    let head = tokio::select! {
        n = app.db.wait(q.after, Duration::from_secs(timeout)) => n,
        _ = app.shutdown.cancelled() => app.db.head(),
        _ = async move {
            match armed {
                Some(notified) => notified.await,
                None => std::future::pending::<()>().await,
            }
        } => {
            if !identity.valid() {
                return Err(Error::Unauthorized);
            }
            app.db.head()
        }
    };
    // The lease must still be granted at the reply: a revocation that
    // raced the wait's completion never answers a head.
    if !identity.valid() {
        return Err(Error::Unauthorized);
    }
    Ok(Json(json!({"seq":head})))
}

#[derive(Deserialize)]
pub(super) struct Page {
    after: Option<u64>,
    limit: Option<u64>,
    max_bytes: Option<u64>,
}

pub(super) async fn page(
    State(app): State<App>,
    Extension(identity): Extension<crate::auth::Identity>,
    query: std::result::Result<Query<Page>, QueryRejection>,
) -> Result<Response> {
    let q = query.map_err(|_| Error::Bad("Invalid page query"))?.0;
    let after = q.after.unwrap_or(0);
    let limit = q.limit.unwrap_or(256);
    let budget = q.max_bytes.unwrap_or(33_554_432);
    if !(1..=4096).contains(&limit) || budget > 268_435_456 {
        return Err(Error::Bad("Page bound out of range"));
    }
    let head = app.db.head();
    let end = after.saturating_add(limit).min(head);
    // Check lease liveness at response start: a retired lease must not have
    // response bytes selected for emission.
    if !identity.valid() {
        return Err(Error::Unauthorized);
    }
    let body = if after >= end {
        Body::empty()
    } else {
        // A fault even in the last selected frame must still be a 500, not
        // a truncated stream after we already sent the success headers.
        let bytes = app.db.page(after + 1, end, budget, &app.replies).await?;
        if !identity.valid() {
            return Err(Error::Unauthorized);
        }
        Body::from(bytes)
    };
    Ok((
        [
            (
                header::CONTENT_TYPE,
                "application/vnd.ssync.log-frames".to_owned(),
            ),
            (
                header::HeaderName::from_static("x-ssync-head-seq"),
                head.to_string(),
            ),
        ],
        body,
    )
        .into_response())
}
