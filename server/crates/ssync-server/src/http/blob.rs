use std::{
    fmt,
    io::{self, Read, Seek},
};

use axum::{
    Extension,
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use futures_util::stream;
use serde::Serialize;
use serde::{
    Deserialize, Deserializer,
    de::{self, IgnoredAny, SeqAccess, Visitor},
};

use super::{declared_length, single};
use crate::{
    App,
    blobs::{Id, MAX},
    error::{Error, Result},
    parse_id,
};

fn url_id(uri: &Uri) -> Result<Id> {
    parse_id(uri.path().rsplit('/').next().unwrap_or(""))
}

pub(super) async fn put(
    State(app): State<App>,
    Extension(identity): Extension<crate::auth::Identity>,
    // Held until the awaited publication completes; see http::UploadPermit.
    permit: super::UploadPermit,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    let len = declared_length(&headers)?;
    let id = url_id(&uri)?;
    if !(1..=MAX).contains(&len) {
        return Err(Error::TooLarge);
    }
    // Track this body as active staging from admission through publication:
    // a ready GC plan must not sweep while any mutation body is unprotected.
    let active = app.active.enter_owned();
    let hold = app.quota.reserve_blobs(&app, vec![(id, len)]).await?;
    let blobs = app.blobs.clone();
    let new = app
        .quota
        .commit((hold, permit, active), async move {
            blobs.put(&identity, id, len, body).await
        })
        .await?;
    Ok((
        if new {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Bytes::new(),
    )
        .into_response())
}

pub(super) async fn get(
    State(app): State<App>,
    Extension(identity): Extension<crate::auth::Identity>,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
) -> Result<Response> {
    let id = url_id(&uri)?;
    // A normal read can still mark/sync damaged storage via checked_pin:
    // hold an entered decision around that possible side effect.
    let entered = identity.try_enter().ok_or(Error::Unauthorized)?;
    let (len, file) = app.blobs.open_read(id).await?;
    drop(entered);
    let range = single(&headers, "range")
        .map_err(|_| Error::Range(len))?
        .map(|s| parse_range(s, len))
        .transpose()?
        .flatten();
    let (start, end) = range.unwrap_or((0, len - 1));
    let size = end - start + 1;
    let body = if method != Method::HEAD {
        // Revoke active reads: check before handing off every bounded chunk;
        // abort by failing the stream, never by a successful EOF or a second
        // status. Bytes already handed off cannot be recalled. The aborted
        // emission outcome is recorded by the tracked response body
        // (http::TrackedBody), not here, so every serving path reports it
        // exactly once.
        Body::from_stream(stream::try_unfold(
            (file, size, start, app.replies, identity),
            |(mut file, left, start, budget, identity)| async move {
                if left == 0 {
                    return Ok(None);
                }
                if !identity.valid() {
                    return Err(io::Error::other("lease revoked"));
                }
                let n = left.min(64 * 1024) as usize;
                let lease = budget.reserve(n).await;
                let (chunk, file) = crate::storage_job(move || {
                    if start != 0 {
                        file.seek(io::SeekFrom::Start(start))?;
                    }
                    let mut bytes = vec![0; n];
                    file.read_exact(&mut bytes)?;
                    Ok::<_, io::Error>((lease.attach(bytes), file))
                })
                .await
                .map_err(io::Error::other)??;
                Ok::<_, io::Error>(Some((chunk, (file, left - n as u64, 0, budget, identity))))
            },
        ))
    } else {
        Body::empty()
    };
    let mut response = (
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
            (header::CONTENT_LENGTH, size.to_string()),
            (header::ETAG, format!("\"{}\"", hex::encode(id))),
            (header::ACCEPT_RANGES, "bytes".to_owned()),
        ],
        body,
    )
        .into_response();
    if range.is_some() {
        *response.status_mut() = StatusCode::PARTIAL_CONTENT;
        response.headers_mut().insert(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{len}")
                .parse()
                .expect("numeric range"),
        );
    }
    Ok(response)
}

fn range_number(s: &str) -> Option<u64> {
    (!s.is_empty() && s.bytes().all(|c| c.is_ascii_digit())).then(|| s.parse().unwrap_or(u64::MAX))
}

fn parse_range(s: &str, len: u64) -> Result<Option<(u64, u64)>> {
    let invalid = || Error::Range(len);
    let (unit, spec) = s.split_once('=').ok_or_else(invalid)?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return Err(invalid());
    }
    let multiple = spec.contains(',');
    let mut selected = None;
    for part in spec.split(',') {
        let (a, b) = part.trim().split_once('-').ok_or_else(invalid)?;
        let (start, end) = if a.is_empty() {
            let n = range_number(b).ok_or_else(invalid)?;
            (len.saturating_sub(n), len - 1)
        } else {
            let start = range_number(a).ok_or_else(invalid)?;
            let end = if b.is_empty() {
                len - 1
            } else {
                range_number(b).ok_or_else(invalid)?.min(len - 1)
            };
            (start, end)
        };
        if !multiple {
            if start > end {
                return Err(invalid());
            }
            selected = Some((start, end));
        }
    }
    Ok(selected)
}

const MAX_IDS: usize = 10_000;

const MAX_JSON: usize = 1_048_576;

// Bound the number of decoded IDs independently of the wire byte limit.
#[derive(Deserialize)]
struct Batch {
    ids: Ids,
}
// Serde's default struct decoder also accepts a positional array. The wire
// format requires an object, then the normal named-field checks inside it.
struct Object;
impl<'de> Visitor<'de> for Object {
    type Value = Batch;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("missing request object")
    }
    fn visit_map<M: de::MapAccess<'de>>(self, map: M) -> std::result::Result<Batch, M::Error> {
        Batch::deserialize(de::value::MapAccessDeserializer::new(map))
    }
}

#[derive(Serialize)]
pub(super) struct Missing {
    missing: Vec<String>,
}

struct Ids {
    values: Vec<Id>,
    overflow: bool,
}
impl<'de> Deserialize<'de> for Ids {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Items;
        impl<'de> Visitor<'de> for Items {
            type Value = Ids;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("array of blob IDs")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Ids, A::Error> {
                let mut values = Vec::new();
                while values.len() < MAX_IDS {
                    let Some(s) = seq.next_element::<String>()? else {
                        return Ok(Ids {
                            values,
                            overflow: false,
                        });
                    };
                    values.push(parse_id(&s).map_err(|_| de::Error::custom("invalid blob ID"))?);
                }
                let mut overflow = false;
                while seq.next_element::<IgnoredAny>()?.is_some() {
                    overflow = true;
                }
                Ok(Ids { values, overflow })
            }
        }
        d.deserialize_seq(Items)
    }
}

pub(super) async fn missing(
    State(app): State<App>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    let len = declared_length(&headers)?;
    if len > MAX_JSON as u64 {
        return Err(Error::TooLarge);
    }
    let dir = app.blobs.directory();
    let _reservation = dir.bodies.reserve(len, None)?;
    // Ingress is per connection (MAX_JSON and the connection cap). No
    // outbound or parser permit belongs to a client still sending bytes.
    let len = len as usize;
    let input = super::read_body::ReadBody::receive(body, len).await?;
    // Compact hex IDs cannot expand on serialization; allow for the key
    // changing from "ids" to "missing" and the object delimiters.
    let lease = app.replies.reserve(len + 32).await;
    let permit = app
        .json_parsers
        .acquire_owned()
        .await
        .map_err(|_| Error::Internal)?;
    let bytes = crate::storage_job(move || {
        let _permit = permit;
        let input = input.into_bytes()?;
        let mut json = serde_json::Deserializer::from_slice(&input);
        let invalid = |_| Error::Bad("Invalid missing request");
        let batch = (&mut json).deserialize_map(Object).map_err(invalid)?;
        json.end().map_err(invalid)?;
        if batch.ids.overflow {
            return Err(Error::TooLarge);
        }
        let missing = app.blobs.missing(batch.ids.values)?;
        let bytes = serde_json::to_vec(&Missing { missing }).map_err(|_| Error::Internal)?;
        Ok::<_, Error>(lease.attach(bytes))
    })
    .await
    .map_err(|_| Error::Internal)??;
    Ok(([(header::CONTENT_TYPE, "application/json")], bytes).into_response())
}
