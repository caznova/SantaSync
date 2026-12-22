use axum::{
    Extension, Json,
    body::{Body, to_bytes},
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;
use std::{sync::Arc, time::Duration};

use super::{declared_length, denial, valid_label};
use crate::{
    App,
    auth::{Identity, Role},
    devices::Devices,
    error::{Error, Result},
};

const MAX_JSON: u64 = 4096;
const NO_STORE: [(header::HeaderName, &str); 1] = [(header::CACHE_CONTROL, "no-store")];

fn devices(app: &App) -> Result<Arc<Devices>> {
    app.devices.clone().ok_or(Error::NotFound)
}

/// Claims are unauthenticated: bound both the size and the time of the body.
async fn json_body<T: DeserializeOwned>(headers: &HeaderMap, body: Body) -> Result<T> {
    if declared_length(headers)? > MAX_JSON {
        return Err(Error::TooLarge);
    }
    let bytes = tokio::time::timeout(Duration::from_secs(10), to_bytes(body, MAX_JSON as usize))
        .await
        .map_err(|_| Error::RequestTimeout)?
        .map_err(|_| Error::Bad("Incomplete body"))?;
    serde_json::from_slice(&bytes).map_err(|_| Error::Bad("Invalid JSON request"))
}

async fn blocking(op: impl FnOnce() -> Result<Value> + Send + 'static) -> Result<Value> {
    tokio::task::spawn_blocking(op)
        .await
        .map_err(|_| Error::Internal)?
}

pub(super) async fn list(
    State(app): State<App>,
    Extension(identity): Extension<Identity>,
) -> Result<Json<Value>> {
    Ok(Json(devices(&app)?.list(&app.policy, &identity)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pair {
    name_hint: Option<String>,
    role: Option<String>,
    ttl_seconds: Option<u64>,
}

pub(super) async fn pair(
    State(app): State<App>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    let req: Pair = json_body(&headers, body).await?;
    if req.name_hint.is_some_and(|n| !valid_label(&n)) {
        return Err(Error::Bad("Invalid name hint"));
    }
    let role = Role::parse(req.role.as_deref().unwrap_or("rw"))
        .ok_or(Error::Bad("Role must be ro or rw"))?;
    let ttl = req.ttl_seconds.unwrap_or(300).clamp(60, 900);
    let reply = devices(&app)?.pair(role, ttl)?;
    Ok((StatusCode::CREATED, NO_STORE, Json(reply)).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    pairing_code: String,
    device_name: String,
}

pub(super) async fn claim(
    State(app): State<App>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    let req: Claim = json_body(&headers, body).await?;
    if !valid_label(&req.device_name) {
        return Err(Error::Bad("Invalid device name"));
    }
    let devices = devices(&app)?;
    match blocking(move || devices.claim(&req.pairing_code, req.device_name)).await {
        Ok(reply) => Ok((NO_STORE, Json(reply)).into_response()),
        Err(Error::Unauthorized) => Err(denial(&app)),
        Err(e) => Err(e),
    }
}

pub(super) async fn revoke(State(app): State<App>, Path(id): Path<String>) -> Result<Json<Value>> {
    let devices = devices(&app)?;
    blocking(move || devices.revoke(&id)).await.map(Json)
}
