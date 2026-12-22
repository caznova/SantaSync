use crate::{ClaimError, Shared};
use axum::{
    Json,
    body::{Body, to_bytes},
    extract::{Query, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use hyper::body::Body as HttpBody;
use serde::Deserialize;
use serde_json::json;
use ssync_net::*;
use std::sync::Arc;
use subtle::ConstantTimeEq;

const BATCH: &str = "application/vnd.ssync.blob-batch";
const BINARY: &str = "application/octet-stream";
const MAX_MISSING_BODY: usize = 1_048_576;
type Result<T> = std::result::Result<T, WireError>;
enum WireError {
    Simple(u16, &'static str),
    HeadMismatch(u64),
    Range(usize),
    /// A storage-extension conflict carrying its server-defined code.
    Conflict(u16, String),
}
fn bad() -> WireError {
    WireError::Simple(400, "bad_request")
}
fn large() -> WireError {
    WireError::Simple(413, "too_large")
}
fn absent() -> WireError {
    WireError::Simple(404, "not_found")
}
impl From<RemoteError> for WireError {
    fn from(e: RemoteError) -> Self {
        match e {
            RemoteError::Network(_) | RemoteError::Protocol(_) => Self::Simple(500, "internal"),
            RemoteError::Unauthorized => Self::Simple(401, "unauthorized"),
            RemoteError::NotFound => absent(),
            RemoteError::BadRequest(_) => bad(),
            RemoteError::PreconditionFailed => Self::Simple(412, "precondition_failed"),
            RemoteError::RecordIdConflict => Self::Simple(409, "record_id_conflict"),
            RemoteError::HeadMismatch { head } => Self::HeadMismatch(head),
            RemoteError::HashMismatch => Self::Simple(422, "hash_mismatch"),
            RemoteError::Conflict(code) => Self::Conflict(409, code),
            // A typed §11 absence under an id (unknown_reservation,
            // unknown_sweep): the 404 names its code, unlike the bare
            // unknown-route refusal of a legacy v1 server.
            RemoteError::Absent(code) => Self::Conflict(404, code),
            RemoteError::TooLarge => large(),
            RemoteError::InsufficientStorage => Self::Simple(507, "insufficient_storage"),
            RemoteError::Forbidden => Self::Simple(403, "forbidden"),
            RemoteError::RateLimited { code, .. } => Self::Conflict(429, code),
            RemoteError::RequestTimeout => Self::Simple(408, "request_timeout"),
        }
    }
}
impl IntoResponse for WireError {
    fn into_response(self) -> Response {
        let range = if let Self::Range(len) = self {
            Some(len)
        } else {
            None
        };
        let head = if let Self::HeadMismatch(head) = self {
            Some(head)
        } else {
            None
        };
        let (status, code) = match self {
            Self::Simple(status, code) => (status, code.to_owned()),
            Self::HeadMismatch(_) => (409, "head_mismatch".to_owned()),
            Self::Range(_) => (416, "range_not_satisfiable".to_owned()),
            Self::Conflict(status, code) => (status, code),
        };
        let mut obj = json!({"error":{"code":code,"message":code.replace('_'," ")}});
        if let Some(head) = head {
            obj["head"] = json!(head);
        }
        let mut response = (StatusCode::from_u16(status).unwrap(), Json(obj)).into_response();
        if let Some(len) = range {
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                format!("bytes */{len}").parse().unwrap(),
            );
        }
        response
    }
}

pub(super) async fn handle(State(state): State<Arc<Shared>>, req: Request) -> Response {
    let is_head = req.method() == Method::HEAD;
    let h2 = req.version() == hyper::Version::HTTP_2;
    let mut response = serve(&state, req)
        .await
        .unwrap_or_else(IntoResponse::into_response);
    if is_head || h2 {
        // Route like GET and keep its representation metadata, not the size
        // of the empty HEAD body. Blob (including range) sets length itself.
        if let Some(len) = response.body().size_hint().exact() {
            response
                .headers_mut()
                .entry(header::CONTENT_LENGTH)
                .or_insert_with(|| len.into());
        }
    }
    if is_head {
        *response.body_mut() = Body::empty();
    }
    response
}
fn optional<'a>(headers: &'a HeaderMap, key: &str) -> Result<Option<&'a str>> {
    let mut values = headers.get_all(key).iter();
    let v = values
        .next()
        .map(|v| v.to_str())
        .transpose()
        .map_err(|_| bad())?;
    if values.next().is_some() {
        Err(bad())
    } else {
        Ok(v)
    }
}
fn id<const N: usize>(s: &str) -> Result<[u8; N]> {
    if s.len() != 2 * N
        || !s
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(bad());
    }
    let mut id = [0; N];
    hex::decode_to_slice(s, &mut id).map_err(|_| bad())?;
    Ok(id)
}
fn unsigned(s: &str) -> Result<u64> {
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    s.parse().map_err(|_| bad())
}
fn declared_length(headers: &HeaderMap) -> Result<u64> {
    unsigned(optional(headers, "content-length")?.ok_or(WireError::Simple(411, "length_required"))?)
}
fn admit_write(state: &Shared, len: u64, max: usize) -> Result<()> {
    if !(1..=max as u64).contains(&len) {
        return Err(large());
    }
    if state.disk_full.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(RemoteError::InsufficientStorage.into());
    }
    Ok(())
}
async fn body(req: Request, len: u64, max: usize) -> Result<Vec<u8>> {
    if len > max as u64 {
        return Err(large());
    }
    let b = to_bytes(req.into_body(), max).await.map_err(|e| {
        if std::error::Error::source(&e).is_some_and(|e| e.is::<http_body_util::LengthLimitError>())
        {
            large()
        } else {
            bad()
        }
    })?;
    if len != b.len() as u64 {
        return Err(bad());
    }
    Ok(b.to_vec())
}
fn status(outcome: PutOutcome) -> StatusCode {
    match outcome {
        PutOutcome::AlreadyPresent => StatusCode::OK,
        PutOutcome::Created => StatusCode::CREATED,
    }
}
#[derive(Deserialize)]
struct Missing {
    #[serde(deserialize_with = "deserialize_id_list")]
    ids: Option<Vec<BlobId>>,
}
#[derive(Deserialize)]
struct Page {
    after: Option<u64>,
    limit: Option<u32>,
    max_bytes: Option<u64>,
}
#[derive(Deserialize)]
struct Wait {
    after: u64,
    timeout_s: Option<u32>,
}
#[derive(Deserialize)]
struct Candidates {
    after: Option<String>,
    limit: Option<u32>,
}

async fn serve(state: &Arc<Shared>, req: Request) -> Result<Response> {
    let path = req.uri().path();
    let health = req.method() == Method::GET && path == "/v1/health";
    // The pairing claim is deliberately unauthenticated.
    let anon = health || (req.method() == Method::POST && path == "/v1/devices/pairings/claim");
    let mut authed_device: Option<String> = None;
    if !anon {
        let credential = optional(req.headers(), "authorization")
            .ok()
            .flatten()
            .and_then(|s| s.split_once(' '));
        let (scheme, token) = credential.ok_or(RemoteError::Unauthorized)?;
        if !scheme.eq_ignore_ascii_case("bearer") {
            return Err(RemoteError::Unauthorized.into());
        }
        let digest = blake3::hash(token.as_bytes());
        let master = bool::from(digest.as_bytes().ct_eq(state.token_hash.as_bytes()));
        let read_only = state
            .read_only_token_hash
            .is_some_and(|hash| bool::from(digest.as_bytes().ct_eq(hash.as_bytes())));
        let device = state.devices.lock().unwrap().device_of(digest.as_bytes());
        if !master && !read_only && device.is_none() {
            return Err(RemoteError::Unauthorized.into());
        }
        let write = matches!(*req.method(), Method::GET | Method::HEAD)
            || (req.method() == Method::POST
                && matches!(path, "/v1/blobs/fetch-batch" | "/v1/blobs/missing"));
        if read_only && !write {
            return Err(RemoteError::Forbidden.into());
        }
        if let Some((id, role)) = device {
            if role != "rw" && !write {
                return Err(RemoteError::Forbidden.into());
            }
            state.devices.lock().unwrap().touch(&id);
            authed_device = Some(id);
        }
    }
    if req.headers().contains_key(header::TRANSFER_ENCODING) {
        return Err(WireError::Simple(411, "length_required"));
    }
    if optional(req.headers(), "content-encoding")?
        .is_some_and(|v| !v.eq_ignore_ascii_case("identity"))
    {
        return Err(bad());
    }
    let device = optional(req.headers(), "x-ssync-device")?;
    if device.is_some_and(|s| {
        !(1..=64).contains(&s.len())
            || !s
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    }) {
        return Err(bad());
    }
    if path == "/v1/health" && matches!(*req.method(), Method::GET | Method::HEAD) {
        let mut caps = state.memory.capabilities();
        caps.push("h2".into());
        return Ok(Json(
            json!({"status":"ok","protocol":1,"capabilities":caps,"protocol_revision":3}),
        )
        .into_response());
    }
    {
        let mut override_once = state.override_once.lock().unwrap();
        let log_read = path == "/v1/log" && req.method() == Method::GET;
        let serve = match override_once.as_ref() {
            Some((log_only, _)) => !log_only || log_read,
            None => false,
        };
        if serve && let Some((_, response)) = override_once.take() {
            return Ok(response);
        }
    }
    let m = &state.memory;
    if let Some(id) = path.strip_prefix("/v1/devices/") && req.method() == Method::DELETE {
        return if state.devices.lock().unwrap().revoke(id) {
            Ok(Json(json!({"revoked": true, "device_id": id})).into_response())
        } else {
            Err(absent())
        };
    }
    match (req.method(), path) {
        (&Method::GET | &Method::HEAD, "/v1/stats") => {
            let mut s = m.stats()?;
            s.capabilities.push("h2".into());
            let mut obj = json!({"protocol":s.protocol,"capabilities":s.capabilities,"protocol_revision":3,"waiting_polls":0,"server_version":s.server_version,"vault_initialized":s.vault_initialized,"blob_count":s.blob_count,"blob_bytes":s.blob_bytes,"log_head":s.log_head,"log_bytes":s.log_bytes});
            if let Some((quota, used)) = *state.quota.lock().unwrap() {
                obj["quota_bytes"] = json!(quota);
                obj["used_bytes"] = json!(used);
            }
            Ok(Json(obj).into_response())
        }
        (&Method::GET | &Method::HEAD, "/v1/devices") => {
            let registry = state.devices.lock().unwrap();
            let devices: Vec<_> = registry
                .list()
                .into_iter()
                .map(|(id, name, role, created_at_ms, last_sync_at_ms)| {
                    let is_current = authed_device.as_deref() == Some(id.as_str());
                    json!({"device_id": id, "name": name, "role": role,
                        "created_at_ms": created_at_ms, "last_sync_at_ms": last_sync_at_ms,
                        "is_current": is_current, "revocable": !is_current})
                })
                .collect();
            Ok(Json(json!({"devices": devices})).into_response())
        }
        (&Method::POST, "/v1/devices/pairings") => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Pair {
                name_hint: Option<String>,
                role: Option<String>,
                ttl_seconds: Option<u64>,
            }
            let len = declared_length(req.headers())?;
            if optional(req.headers(), "content-type")? != Some("application/json") {
                return Err(bad());
            }
            let b = body(req, len, 4096).await?;
            let p: Pair = serde_json::from_slice(&b).map_err(|_| bad())?;
            let _ = p.name_hint;
            let role = p.role.unwrap_or_else(|| "rw".into());
            if !matches!(role.as_str(), "rw" | "ro") {
                return Err(bad());
            }
            let (pairing_id, pairing_code, expires_at_ms, role) = state
                .devices
                .lock()
                .unwrap()
                .create_pairing(role, p.ttl_seconds.unwrap_or(300).clamp(60, 900));
            Ok((
                StatusCode::CREATED,
                Json(json!({"pairing_id": pairing_id, "pairing_code": pairing_code,
                    "expires_at_ms": expires_at_ms, "role": role})),
            )
                .into_response())
        }
        (&Method::POST, "/v1/devices/pairings/claim") => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Claim {
                pairing_code: String,
                device_name: String,
            }
            let len = declared_length(req.headers())?;
            if optional(req.headers(), "content-type")? != Some("application/json") {
                return Err(bad());
            }
            let b = body(req, len, 4096).await?;
            let c: Claim = serde_json::from_slice(&b).map_err(|_| bad())?;
            if c.device_name.is_empty() || c.device_name.len() > 64 {
                return Err(bad());
            }
            match state.devices.lock().unwrap().claim(&c.pairing_code, &c.device_name) {
                Ok((device_id, device_name, role, token, created_at_ms)) => Ok(Json(json!(
                    {"device_id": device_id, "device_name": device_name, "role": role,
                     "token": token, "created_at_ms": created_at_ms}
                ))
                .into_response()),
                Err(ClaimError::Unknown) => Err(WireError::Simple(404, "unknown_pairing")),
                Err(ClaimError::Expired) => Err(WireError::Simple(410, "pairing_expired")),
            }
        }
        (&Method::POST, "/v1/blobs/batch") => {
            use futures_util::TryStreamExt;
            use tokio::io::AsyncReadExt;
            let len = declared_length(req.headers())?;
            if len == 0 {
                return Err(bad());
            }
            admit_write(state, len, MAX_BATCH_UPLOAD_BYTES)?;
            if optional(req.headers(), "content-type")? != Some(BATCH) {
                return Err(bad());
            }
            let mut reader = tokio_util::io::StreamReader::new(
                http_body_util::BodyStream::new(req.into_body())
                    .map_err(std::io::Error::other)
                    .and_then(|frame| {
                        std::future::ready(
                            frame
                                .into_data()
                                .map_err(|_| std::io::ErrorKind::InvalidData.into()),
                        )
                    }),
            );
            let mut frames = Vec::new();
            let mut left = len as usize;
            while left > 0 {
                if frames.len() == MAX_BATCH_UPLOAD_BLOBS {
                    return Err(large());
                }
                if left < 36 {
                    return Err(bad());
                }
                let mut head = [0; 36];
                reader.read_exact(&mut head).await.map_err(|_| bad())?;
                let size = u32::from_be_bytes(head[32..].try_into().unwrap()) as usize;
                if !(1..=MAX_BLOB_BYTES_FRAMED).contains(&size) || size > left - 36 {
                    return Err(bad());
                }
                let mut b = vec![0; size];
                reader.read_exact(&mut b).await.map_err(|_| bad())?;
                let id: BlobId = head[..32].try_into().unwrap();
                if *blake3::hash(&b).as_bytes() != id {
                    return Err(RemoteError::HashMismatch.into());
                }
                frames.push((id, b));
                left -= 36 + size;
            }
            if reader.read(&mut [0]).await.map_err(|_| bad())? != 0 {
                return Err(bad());
            }
            let blobs = frames
                .iter()
                .map(|(id, b)| (*id, b.as_slice()))
                .collect::<Vec<_>>();
            Ok(Json(m.put_blobs_batch(&blobs)?).into_response())
        }
        (&Method::POST, "/v1/blobs/fetch-batch") => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Fetch {
                ids: Vec<String>,
            }
            let len = declared_length(req.headers())?;
            if optional(req.headers(), "content-type")? != Some("application/json") {
                return Err(bad());
            }
            let b = body(req, len, 64 * 1024).await?;
            if !b.trim_ascii_start().starts_with(b"{") {
                return Err(bad());
            }
            let f: Fetch = serde_json::from_slice(&b).map_err(|_| bad())?;
            if f.ids.len() > MAX_BATCH_FETCH_IDS {
                return Err(large());
            }
            let ids = f.ids.iter().map(|s| id(s)).collect::<Result<Vec<_>>>()?;
            let result = m.fetch_blobs_batch(&ids)?;
            let mut wire = Vec::new();
            let count = result.items.len();
            for item in result.items {
                wire.push(item.bytes.is_none() as u8);
                wire.extend_from_slice(&item.id);
                let b = item.bytes.unwrap_or_default();
                wire.extend_from_slice(&(b.len() as u32).to_be_bytes());
                wire.extend_from_slice(&b);
            }
            let mut reply = ([(header::CONTENT_TYPE, BATCH)], wire).into_response();
            reply
                .headers_mut()
                .insert("x-ssync-batch-returned", count.into());
            if result.truncated {
                reply
                    .headers_mut()
                    .insert("x-ssync-batch-truncated", "true".parse().unwrap());
            }
            Ok(reply)
        }
        (&Method::POST, "/v1/blobs/missing") => {
            let len = declared_length(req.headers())?;
            let b = body(req, len, MAX_MISSING_BODY).await?;
            if !b.trim_ascii_start().starts_with(b"{") {
                return Err(bad());
            }
            let text = std::str::from_utf8(&b).map_err(|_| bad())?;
            let query: Missing = serde_json::from_str(text).map_err(|_| bad())?;
            let ids = query.ids.ok_or_else(large)?;
            let missing: Vec<_> = m.missing_blobs(&ids)?.iter().map(hex::encode).collect();
            Ok(Json(json!({"missing":missing})).into_response())
        }
        // Only POST selects the missing-list operation. Blob methods on the
        // same spelling validate `missing` as an id, like the release router.
        (&Method::GET | &Method::HEAD, "/v1/vault") => {
            let h = m.get_vault()?.ok_or_else(absent)?;
            Ok((
                [
                    (header::CONTENT_TYPE, BINARY.into()),
                    (header::ETAG, format!("\"{}\"", h.etag)),
                ],
                h.bytes,
            )
                .into_response())
        }
        (&Method::PUT, "/v1/vault") => {
            let len = declared_length(req.headers())?;
            let tag = match (
                optional(req.headers(), "if-none-match")?,
                optional(req.headers(), "if-match")?,
            ) {
                (Some("*"), None) => None,
                (None, Some(s)) => {
                    let s = s
                        .strip_prefix('"')
                        .and_then(|v| v.strip_suffix('"'))
                        .ok_or_else(bad)?;
                    // If-Match is a single strong opaque tag, not necessarily a tag we issued.
                    if !s.bytes().all(|b| b == b'!' || (b'#'..=b'~').contains(&b)) {
                        return Err(bad());
                    }
                    Some(s.to_owned())
                }
                _ => return Err(bad()),
            };
            admit_write(state, len, MAX_VAULT_HEADER_BYTES)?;
            if !m.vault_matches(tag.as_deref()) {
                return Err(RemoteError::PreconditionFailed.into());
            }
            let bytes = body(req, len, MAX_VAULT_HEADER_BYTES).await?;
            let status = if let Some(tag) = tag {
                m.replace_vault(&bytes, &tag)?;
                StatusCode::OK
            } else {
                m.create_vault(&bytes)?;
                StatusCode::CREATED
            };
            let tag = format!("\"{}\"", blake3::hash(&bytes).to_hex());
            Ok((status, [(header::ETAG, tag)], ()).into_response())
        }
        (&Method::POST, "/v1/log") => {
            let len = declared_length(req.headers())?;
            let record_id = id(optional(req.headers(), "x-ssync-record-id")?.ok_or_else(bad)?)?;
            let expect = optional(req.headers(), "x-ssync-expect-head")?
                .map(unsigned)
                .transpose()?;
            admit_write(state, len, MAX_RECORD_BYTES)?;
            let label = device.map(str::to_owned);
            let bytes = body(req, len, MAX_RECORD_BYTES).await?;
            let (seq, outcome) = m.append_with_outcome(&record_id, &bytes, expect)?;
            if outcome == PutOutcome::Created
                && let Some(label) = label
            {
                state.labels.lock().unwrap().insert(record_id, label);
            }
            Ok((status(outcome), Json(json!({"seq":seq}))).into_response())
        }
        (&Method::GET | &Method::HEAD, "/v1/log/head") => {
            Ok(Json(json!({"seq":m.log_head()?})).into_response())
        }
        // -- Storage extensions (storage2 contract). The bearer-gated routes
        // answer 404 on a plain v1 fixture; the GC namespace is plan-only and
        // no sweep route exists here, matching the real server. --
        (&Method::GET | &Method::HEAD, "/v1/storage/features") => {
            let f = m.storage_features()?;
            let mut obj = serde_json::Map::new();
            if f.checkpoint {
                obj.insert("checkpoint".into(), json!(1));
                if let Some(max) = f.max_checkpoint_bytes {
                    obj.insert("max_checkpoint_bytes".into(), json!(max));
                }
            }
            if let Some(gc) = f.gc {
                obj.insert(
                    "gc".into(),
                    json!(match gc {
                        GcMode::Plan => "plan",
                        GcMode::Sweep => "sweep",
                    }),
                );
            }
            Ok(Json(obj).into_response())
        }
        (&Method::GET | &Method::HEAD, "/v1/checkpoint") => {
            let Some(t) = m.get_checkpoint()? else {
                return Err(absent());
            };
            Ok((
                [
                    ("content-type", BINARY.to_owned()),
                    ("etag", format!("\"{}\"", t.etag)),
                    ("x-ssync-checkpoint-seq", t.seq.to_string()),
                    ("x-ssync-vault-etag", format!("\"{}\"", t.vault_etag)),
                    ("x-ssync-prefix", hex::encode(t.prefix)),
                ],
                t.bytes,
            )
                .into_response())
        }
        (&Method::PUT, "/v1/checkpoint") => {
            if let Some((status, code)) = *state.checkpoint_put_refusal.lock().unwrap() {
                return Err(WireError::Simple(status, code));
            }
            let len = declared_length(req.headers())?;
            if len > MAX_CHECKPOINT_BYTES as u64 {
                return Err(large());
            }
            let seq =
                unsigned(optional(req.headers(), "x-ssync-checkpoint-seq")?.ok_or_else(bad)?)?;
            let quoted = |v: &str| {
                v.strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .map(str::to_owned)
                    .ok_or_else(bad)
            };
            let vault_etag =
                quoted(optional(req.headers(), "x-ssync-vault-etag")?.ok_or_else(bad)?)?;
            let prefix = optional(req.headers(), "x-ssync-prefix")?
                .ok_or_else(bad)?
                .to_owned();
            let replace = match (
                optional(req.headers(), "if-none-match")?,
                optional(req.headers(), "if-match")?,
            ) {
                (Some("*"), None) => None,
                (None, Some(s)) => Some(quoted(s)?),
                _ => return Err(bad()),
            };
            let bytes = body(req, len, MAX_CHECKPOINT_BYTES).await?;
            let created = m.checkpoint_slot().is_none();
            let etag = m.put_checkpoint(&bytes, seq, &vault_etag, &prefix, replace.as_deref())?;
            let status = if created {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            Ok((status, [(header::ETAG, format!("\"{etag}\""))], ()).into_response())
        }
        (method, path) if path.starts_with("/v2/gc/plans") => {
            gc_route(m, method.clone(), path.to_owned(), req).await
        }
        (method, path) if path.starts_with("/v2/managed") => {
            managed_route(m, method.clone(), path.to_owned(), req).await
        }
        (&Method::GET | &Method::HEAD, "/v1/log/wait") => {
            let Query(q) = Query::<Wait>::try_from_uri(req.uri()).map_err(|_| bad())?;
            let mut shutdown = state.shutdown.clone();
            let seq = tokio::select! {
                biased;
                result = m.wait_log_async(q.after, q.timeout_s.unwrap_or(30)) => result?,
                _ = shutdown.changed() => m.log_head()?,
            };
            Ok(Json(json!({"seq":seq})).into_response())
        }
        (&Method::GET | &Method::HEAD, "/v1/log") => {
            let Query(q) = Query::<Page>::try_from_uri(req.uri()).map_err(|_| bad())?;
            let p = m.stored_log_page(
                q.after.unwrap_or(0),
                q.limit.unwrap_or(256),
                q.max_bytes.unwrap_or(33_554_432),
            )?;
            let mut data = Vec::new();
            for e in p.entries {
                data.extend_from_slice(&e.seq.to_be_bytes());
                data.extend_from_slice(&(e.payload.len() as u32).to_be_bytes());
                data.extend_from_slice(&e.record_id);
                data.extend_from_slice(&e.payload);
            }
            Ok((
                [
                    ("content-type", "application/vnd.ssync.log-frames".into()),
                    ("x-ssync-head-seq", p.head_seq.to_string()),
                ],
                data,
            )
                .into_response())
        }
        (method, path) if path.starts_with("/v1/blobs/") => {
            let name = &path["/v1/blobs/".len()..];
            if name.is_empty() || name.contains('/') {
                return Err(absent());
            }
            match *method {
                Method::PUT => {
                    let len = declared_length(req.headers())?;
                    let hash: BlobId = id(name)?;
                    admit_write(state, len, MAX_BLOB_BYTES_FRAMED)?;
                    let b = body(req, len, MAX_BLOB_BYTES_FRAMED).await?;
                    Ok(status(m.put_blob(&hash, &b)?).into_response())
                }
                Method::GET | Method::HEAD => {
                    let hash: BlobId = id(name)?;
                    let (bytes, len) = if method == Method::HEAD {
                        (None, m.stored_blob_len(&hash)?)
                    } else {
                        let bytes = m.stored_blob(&hash)?;
                        let len = bytes.len();
                        (Some(axum::body::Bytes::from(bytes)), len)
                    };
                    blob_reply(
                        bytes,
                        len,
                        &hash,
                        optional(req.headers(), "range").map_err(|_| WireError::Range(len))?,
                    )
                }
                _ => Err(absent()),
            }
        }
        _ => Err(absent()),
    }
}

/// The plan-only GC namespace over the fixture memory. Routes exist after
/// bearer auth only when the feature is enabled; the memory answers 404/409
/// with the contract's codes otherwise. No sweep route exists.
async fn gc_route(
    m: &MemoryRemote,
    method: Method,
    path: String,
    req: Request,
) -> Result<Response> {
    const CONTROL_JSON_MAX: usize = 4096;
    let rest = &path["/v2/gc/plans".len()..];
    let mut parts = rest.split('/').filter(|s| !s.is_empty());
    let plan = parts.next().unwrap_or("");
    match (&method, parts.next()) {
        (&Method::POST, None) => {
            let len = declared_length(req.headers())?;
            let b = body(req, len, CONTROL_JSON_MAX).await?;
            #[derive(Deserialize)]
            struct Create {
                request_id: String,
                head: u64,
                vault_etag: String,
                coverage: String,
            }
            let q: Create = serde_json::from_str(std::str::from_utf8(&b).map_err(|_| bad())?)
                .map_err(|_| bad())?;
            let p = m.gc_create_plan(&q.request_id, q.head, &q.vault_etag, &q.coverage)?;
            Ok((
                StatusCode::CREATED,
                Json(json!({
                    "plan":p.plan,"state":p.state,"epoch":p.epoch,"expires_at":p.expires_at,
                })),
            )
                .into_response())
        }
        (&Method::PUT, Some("marks")) => {
            let page = unsigned(parts.next().unwrap_or(""))?;
            let len = declared_length(req.headers())?;
            let max = MAX_GC_MARK_IDS * 32;
            if len == 0 || len % 32 != 0 || len > max as u64 {
                return Err(bad());
            }
            let b = body(req, len, max).await?;
            let mut ids = Vec::with_capacity(b.len() / 32);
            for c in b.chunks(32) {
                ids.push(BlobId::try_from(c).expect("validated 32-byte chunks"));
            }
            m.gc_put_marks(plan, page, &ids)?;
            Ok(StatusCode::CREATED.into_response())
        }
        (&Method::POST, Some("seal")) => {
            let len = declared_length(req.headers())?;
            let b = body(req, len, CONTROL_JSON_MAX).await?;
            #[derive(Deserialize)]
            struct Seal {
                pages: u64,
                ids: u64,
                digest: String,
            }
            let q: Seal = serde_json::from_str(std::str::from_utf8(&b).map_err(|_| bad())?)
                .map_err(|_| bad())?;
            let s = m.gc_seal_plan(plan, q.pages, q.ids, &q.digest)?;
            let (_, etag) = m.gc_plan_status_with_etag(plan)?;
            let body = gc_status_json(&s);
            Ok((
                [(header::ETAG, format!("\"{etag}\""))],
                Json(body),
            )
                .into_response())
        }
        (&Method::POST, Some("sweep")) => {
            if optional(req.headers(), "content-type")? != Some("application/json") {
                return Err(bad());
            }
            let if_match = optional(req.headers(), "if-match")?
                .and_then(|v| v.strip_prefix('"').and_then(|s| s.strip_suffix('"')))
                .ok_or_else(bad)?
                .to_owned();
            let len = declared_length(req.headers())?;
            let b = body(req, len, CONTROL_JSON_MAX).await?;
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Sweep {
                manifest_digest: String,
                request_id: String,
            }
            let q: Sweep = serde_json::from_str(std::str::from_utf8(&b).map_err(|_| bad())?)
                .map_err(|_| bad())?;
            let receipt = m.gc_sweep_plan(plan, &if_match, &q.manifest_digest, &q.request_id)?;
            let mut body = gc_status_json(&receipt.status);
            if let Some(obj) = body.as_object_mut() {
                obj.insert("reclaimed_ids".into(), json!(receipt.reclaimed_ids));
                obj.insert("reclaimed_bytes".into(), json!(receipt.reclaimed_bytes));
            }
            Ok((
                [(header::ETAG, format!("\"{}\"", receipt.etag))],
                Json(body),
            )
                .into_response())
        }
        (&Method::GET | &Method::HEAD, Some("candidates")) => {
            let Query(q) = Query::<Candidates>::try_from_uri(req.uri()).map_err(|_| bad())?;
            let limit = q.limit.unwrap_or(MAX_GC_CANDIDATE_LIMIT);
            let p = m.gc_candidates(plan, q.after.as_deref(), limit)?;
            let items: Vec<_> = p
                .items
                .iter()
                .map(|(id, bytes)| json!({"id":id,"bytes":bytes}))
                .collect();
            Ok(Json(json!({"items":items,"next":p.next})).into_response())
        }
        (&Method::GET | &Method::HEAD, None) if !plan.is_empty() => {
            let (s, etag) = m.gc_plan_status_with_etag(plan)?;
            Ok((
                [(header::ETAG, format!("\"{etag}\""))],
                Json(gc_status_json(&s)),
            )
                .into_response())
        }
        _ => Err(absent()),
    }
}

/// The managed reservation and sealed-sweep namespace (wire contract §11)
/// over the fixture memory. The routes exist after bearer auth only when the
/// managed store is enabled; a disabled fixture answers the bare
/// unknown-route `not_found` of a legacy v1 server, because the memory
/// remote refuses the whole surface with `NotFound`.
async fn managed_route(
    m: &MemoryRemote,
    method: Method,
    path: String,
    req: Request,
) -> Result<Response> {
    const CONTROL_JSON_MAX: usize = 4096;
    let rest = &path["/v2/managed".len()..];
    let mut parts = rest.split('/').filter(|s| !s.is_empty());
    let first = parts.next().unwrap_or("");
    match (&method, first, parts.next(), parts.next()) {
        (&Method::POST, "reservations", None, None) => {
            let len = declared_length(req.headers())?;
            let b = body(req, len, CONTROL_JSON_MAX).await?;
            #[derive(Deserialize)]
            struct Reserve {
                target: String,
                length: u64,
            }
            let q: Reserve = serde_json::from_str(std::str::from_utf8(&b).map_err(|_| bad())?)
                .map_err(|_| bad())?;
            // The lost-reply replay answers 200 with the live reservation.
            let replay = m.managed_live_target(&q.target).is_some();
            let s = m.managed_reserve(&q.target, q.length)?;
            let code = if replay {
                StatusCode::OK
            } else {
                StatusCode::CREATED
            };
            Ok((code, Json(managed_summary_json(&s))).into_response())
        }
        (&Method::GET | &Method::HEAD, "reservations", Some(id), None) => {
            let s = m.managed_reservation(id)?;
            Ok(Json(managed_summary_json(&s)).into_response())
        }
        (&Method::PUT, "reservations", Some(id), Some("stage")) => {
            let len = declared_length(req.headers())?;
            if len == 0 {
                return Err(bad());
            }
            let generation =
                unsigned(optional(req.headers(), "x-ssync-generation")?.ok_or_else(bad)?)?;
            let replay = m
                .managed_reservation_state(id)
                .is_some_and(|s| s == "staged" || s == "admitted");
            let b = body(req, len, MAX_MANAGED_CONTENT).await?;
            let s = m.managed_stage(id, generation, &b)?;
            let code = if replay {
                StatusCode::OK
            } else {
                StatusCode::CREATED
            };
            Ok((code, Json(managed_summary_json(&s))).into_response())
        }
        (&Method::POST, "reservations", Some(id), Some("renew")) => {
            let len = declared_length(req.headers())?;
            let b = body(req, len, CONTROL_JSON_MAX).await?;
            #[derive(Deserialize)]
            struct Renew {
                generation: u64,
            }
            let q: Renew = serde_json::from_str(std::str::from_utf8(&b).map_err(|_| bad())?)
                .map_err(|_| bad())?;
            let s = m.managed_renew(id, q.generation)?;
            Ok(Json(managed_summary_json(&s)).into_response())
        }
        (&Method::POST, "reservations", Some(id), Some("admit")) => {
            let len = declared_length(req.headers())?;
            let b = body(req, len, CONTROL_JSON_MAX).await?;
            #[derive(Deserialize)]
            struct Admit {
                generation: u64,
            }
            let q: Admit = serde_json::from_str(std::str::from_utf8(&b).map_err(|_| bad())?)
                .map_err(|_| bad())?;
            // A replay answers the recorded outcome, whatever generation.
            let replay = m.managed_reservation_state(id).as_deref() == Some("admitted");
            let a = m.managed_admit(id, q.generation)?;
            let code = if replay {
                StatusCode::OK
            } else {
                StatusCode::CREATED
            };
            Ok((
                code,
                Json(json!({
                    "id":a.id,"target":a.target,"length":a.length,"generation":a.generation,
                })),
            )
                .into_response())
        }
        (&Method::POST, "sweeps", None, None) => {
            let len = declared_length(req.headers())?;
            let b = body(req, len, CONTROL_JSON_MAX).await?;
            // The body is exactly {}.
            let empty = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(
                std::str::from_utf8(&b).map_err(|_| bad())?,
            )
            .map_err(|_| bad())?
            .is_empty();
            if !empty {
                return Err(bad());
            }
            let manifest = m.managed_seal_sweep()?;
            let entries: Vec<_> = manifest
                .entries
                .iter()
                .map(|e| json!({"id":e.id,"generation":e.generation,"state":e.state,"length":e.length}))
                .collect();
            Ok((
                Json(json!({"manifest":manifest.manifest,"sealed_at":manifest.sealed_at,"entries":entries})),
            )
                .into_response())
        }
        (&Method::POST, "sweeps", Some(manifest), Some("reclaim")) => {
            let len = declared_length(req.headers())?;
            let b = body(req, len, CONTROL_JSON_MAX).await?;
            #[derive(Deserialize)]
            struct Reclaim {
                request_id: String,
            }
            let q: Reclaim = serde_json::from_str(std::str::from_utf8(&b).map_err(|_| bad())?)
                .map_err(|_| bad())?;
            let replay = m
                .managed_receipt_request(manifest)
                .is_some_and(|r| r == q.request_id);
            let r = m.managed_reclaim(manifest, &q.request_id)?;
            let entries: Vec<_> = r
                .entries
                .iter()
                .map(|e| json!({"id":e.id,"target":e.target,"length":e.length,"generation":e.generation}))
                .collect();
            let code = if replay {
                StatusCode::OK
            } else {
                StatusCode::CREATED
            };
            Ok((
                code,
                Json(json!({"manifest":r.manifest,"request":r.request,"reclaimed_at":r.reclaimed_at,"entries":entries})),
            )
                .into_response())
        }
        _ => Err(absent()),
    }
}

fn managed_summary_json(s: &ManagedSummary) -> serde_json::Value {
    let lease = match s.lease.state {
        ManagedLeaseState::Abandoned => json!({"state":"abandoned"}),
        state => json!({
            "state": if state == ManagedLeaseState::Active { "active" } else { "grace" },
            "remaining_s": s.lease.remaining_s,
        }),
    };
    json!({
        "id":s.id,"seq":s.seq,"target":s.target,"length":s.length,"generation":s.generation,
        "state":s.state,"lease":lease,"lease_term_s":s.lease_term_s,"grace_term_s":s.grace_term_s,
    })
}

fn gc_status_json(s: &GcStatus) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    obj.insert("plan".into(), json!(s.plan));
    obj.insert("state".into(), json!(s.state));
    obj.insert("head".into(), json!(s.head));
    obj.insert("epoch".into(), json!(s.epoch));
    obj.insert("marked_ids".into(), json!(s.marked_ids));
    if let Some(v) = s.candidate_ids {
        obj.insert("candidate_ids".into(), json!(v));
    }
    if let Some(v) = s.candidate_bytes {
        obj.insert("candidate_bytes".into(), json!(v));
    }
    obj.insert("sweepable".into(), json!(s.sweepable));
    if let Some(v) = &s.reason {
        obj.insert("reason".into(), json!(v));
    }
    if let Some(v) = s.not_before {
        obj.insert("not_before".into(), json!(v));
    }
    if let Some(v) = s.expires_at {
        obj.insert("expires_at".into(), json!(v));
    }
    if let Some(v) = &s.manifest_digest {
        obj.insert("manifest_digest".into(), json!(v));
    }
    serde_json::Value::Object(obj)
}

/// Single range, inclusive HTTP endpoints converted to an exclusive Rust end.
fn byte_range(s: &str, len: usize) -> Result<Option<std::ops::Range<usize>>> {
    let range_error = || WireError::Range(len);
    let (unit, spec) = s.split_once('=').ok_or_else(range_error)?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return Err(range_error());
    }
    let mut parts = spec.split(',').map(str::trim);
    let first = range_spec(parts.next().ok_or_else(range_error)?, len)?;
    if let Some(second) = parts.next() {
        // Only a list of actual byte-range specs qualifies for the multi-range fallback.
        for part in std::iter::once(second).chain(parts) {
            range_spec(part, len)?;
        }
        return Ok(None);
    }
    if first.is_empty() {
        return Err(range_error());
    }
    Ok(Some(first))
}

/// Parse syntax first; an empty intersection with the blob is unsatisfiable.
fn range_spec(spec: &str, len: usize) -> Result<std::ops::Range<usize>> {
    let range_error = || WireError::Range(len);
    let (first, last) = spec.split_once('-').ok_or_else(range_error)?;
    let parse = |v: &str| {
        if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
            return Err(range_error());
        }
        Ok(v.parse::<u64>().unwrap_or(u64::MAX))
    };
    let len = len as u64;
    let (start, end) = if first.is_empty() {
        let suffix = parse(last)?;
        (len.saturating_sub(suffix), len)
    } else {
        let start = parse(first)?;
        let end = if last.is_empty() {
            len
        } else {
            let last = parse(last)?;
            last.saturating_add(1).min(len)
        };
        (start.min(len), end)
    };
    Ok(start as usize..end as usize)
}
fn blob_reply(
    bytes: Option<axum::body::Bytes>,
    len: usize,
    id: &BlobId,
    range: Option<&str>,
) -> Result<Response> {
    let range = range.map(|s| byte_range(s, len)).transpose()?.flatten();
    let mut reply = Response::builder()
        .header(header::CONTENT_TYPE, BINARY)
        .header(header::ETAG, format!("\"{}\"", hex::encode(id)))
        .header(header::ACCEPT_RANGES, "bytes");
    let body = if let Some(r) = range {
        reply = reply
            .status(206)
            .header(
                header::CONTENT_RANGE,
                format!("bytes {}-{}/{len}", r.start, r.end - 1),
            )
            .header(header::CONTENT_LENGTH, r.len());
        bytes.map_or_else(Body::empty, |b| Body::from(b.slice(r)))
    } else {
        reply = reply.header(header::CONTENT_LENGTH, len);
        bytes.map_or_else(Body::empty, Body::from)
    };
    Ok(reply.body(body).unwrap())
}
