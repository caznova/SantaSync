use std::io::{self, Read};

use super::{declared_length, single};
use crate::{
    App,
    blobs::{Id, batch::MAX_BATCH},
    error::{Error, Result},
    parse_id,
};
use axum::{
    Extension, Json,
    body::Body,
    extract::State,
    http::{HeaderMap, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Deserializer};

const FETCH_BYTES: u64 = 32 << 20;
const JSON_BYTES: u64 = 64 << 10;
const TYPE: &str = "application/vnd.ssync.blob-batch";

fn content_type(headers: &HeaderMap, expected: &str) -> Result<()> {
    if single(headers, "content-type")? != Some(expected) {
        return Err(Error::Bad("Invalid Content-Type"));
    }
    Ok(())
}

pub(super) async fn put(
    State(app): State<App>,
    Extension(identity): Extension<crate::auth::Identity>,
    permit: super::UploadPermit,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    let length = declared_length(&headers)?;
    if length > MAX_BATCH {
        return Err(Error::TooLarge);
    }
    if length == 0 {
        return Err(Error::Bad("Empty batch"));
    }
    content_type(&headers, TYPE)?;
    let active = app.active.enter_owned();
    let receive = app.blobs.stage_batch(length, body);
    let staged = if app.ops.limiter.is_some() {
        tokio::time::timeout(std::time::Duration::from_secs(120), receive)
            .await
            .map_err(|_| Error::RequestTimeout)??
    } else {
        receive.await?
    };
    let hold = app.quota.reserve_blobs(&app, staged.sizes()).await?;
    // Commit owns all admission guards, even after a peer disconnect.
    let result = tokio::task::spawn_blocking(move || {
        let (_permit, _active, _hold) = (permit, active, hold);
        app.blobs.commit_batch(staged, identity)
    })
    .await
    .map_err(|_| Error::Internal)??;
    Ok(Json(result).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fetch {
    ids: Vec<String>,
}
struct Object;
impl<'de> serde::de::Visitor<'de> for Object {
    type Value = Fetch;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("fetch request object")
    }
    fn visit_map<M: serde::de::MapAccess<'de>>(
        self,
        map: M,
    ) -> std::result::Result<Fetch, M::Error> {
        Fetch::deserialize(serde::de::value::MapAccessDeserializer::new(map))
    }
}

pub(super) async fn fetch(
    State(app): State<App>,
    Extension(identity): Extension<crate::auth::Identity>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    let length = declared_length(&headers)?;
    if length > JSON_BYTES {
        return Err(Error::TooLarge);
    }
    if length == 0 {
        return Err(Error::Bad("Empty fetch request"));
    }
    content_type(&headers, "application/json")?;
    let dir = app.blobs.directory();
    let _input = dir.bodies.reserve(length, None)?;
    let input = super::read_body::ReadBody::receive(body, length as usize).await?;
    let parser = app
        .json_parsers
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| Error::Internal)?;
    // Plan only lengths, closing each source immediately. Emission opens one
    // source at a time: O(256) metadata, one FD and one budgeted 64 KiB chunk,
    // with no response-sized RAM allocation or scratch disk consumption.
    let blobs = app.blobs.clone();
    let reader = identity.clone();
    let (frames, size, truncated) = crate::storage_job(move || {
        let ids = {
            let _parser = parser;
            let input = input.into_bytes()?;
            let mut decoder = serde_json::Deserializer::from_slice(&input);
            let request = (&mut decoder)
                .deserialize_map(Object)
                .map_err(|_| Error::Bad("Invalid fetch request"))?;
            decoder.end().map_err(|_| Error::Bad("Trailing JSON"))?;
            if request.ids.len() > 256 {
                return Err(Error::TooLarge);
            }
            request
                .ids
                .iter()
                .map(|id| parse_id(id))
                .collect::<Result<Vec<Id>>>()?
        };
        let mut frames = std::collections::VecDeque::new();
        let mut size = 0;
        let mut truncated = false;
        for id in ids {
            let _entered = reader.try_enter().ok_or(Error::Unauthorized)?;
            let source = blobs.checked_pin(id)?;
            let len = source.as_ref().map_or(0, |(len, _)| *len);
            if size + 37 + len > FETCH_BYTES {
                truncated = true;
                break;
            }
            frames.push_back((id, len));
            size += 37 + len;
        }
        Ok::<_, Error>((frames, size, truncated))
    })
    .await
    .map_err(|_| Error::Internal)??;
    let returned = frames.len();
    let body = Body::from_stream(futures_util::stream::try_unfold(
        (
            frames,
            None::<(crate::packfile::BlobFile, u64)>,
            app.replies,
            identity,
            app.blobs,
        ),
        |(mut frames, current, budget, identity, blobs)| async move {
            if !identity.valid() {
                return Err(io::Error::other("lease revoked"));
            }
            if let Some((mut file, left)) = current {
                let n = left.min(64 * 1024) as usize;
                let lease = budget.reserve(n).await;
                let directory = blobs.directory();
                let (bytes, file) = crate::storage_job(move || {
                    let _directory = directory;
                    let mut bytes = vec![0; n];
                    file.read_exact(&mut bytes)?;
                    Ok::<_, io::Error>((lease.attach(bytes), file))
                })
                .await
                .map_err(io::Error::other)??;
                if !identity.valid() {
                    return Err(io::Error::other("lease revoked"));
                }
                let next = (left > n as u64).then_some((file, left - n as u64));
                return Ok(Some((bytes, (frames, next, budget, identity, blobs))));
            }
            let Some((id, len)) = frames.pop_front() else {
                return Ok(None);
            };
            let current = if len == 0 {
                None
            } else {
                let entered = identity
                    .try_enter()
                    .ok_or_else(|| io::Error::other("lease revoked"))?;
                let (actual, file) = blobs
                    .open_read(id)
                    .await
                    .map_err(|_| io::Error::other("blob unavailable"))?;
                drop(entered);
                if actual != len {
                    return Err(io::Error::other("blob length changed"));
                }
                Some((file, len))
            };
            let lease = budget.reserve(37).await;
            if !identity.valid() {
                return Err(io::Error::other("lease revoked"));
            }
            let mut header = Vec::with_capacity(37);
            header.push(u8::from(len == 0));
            header.extend_from_slice(&id);
            header.extend_from_slice(&(len as u32).to_be_bytes());
            Ok(Some((
                lease.attach(header),
                (frames, current, budget, identity, blobs),
            )))
        },
    ));
    let mut response = (
        [
            (header::CONTENT_TYPE, TYPE.to_owned()),
            (header::CONTENT_LENGTH, size.to_string()),
        ],
        body,
    )
        .into_response();
    response.headers_mut().insert(
        "x-ssync-batch-returned",
        returned.to_string().parse().expect("count"),
    );
    if truncated {
        response
            .headers_mut()
            .insert("x-ssync-batch-truncated", "true".parse().expect("static"));
    }
    Ok(response)
}
