//! Q1 transport overhead, request direction: `HttpRemote` replays the 1% delta
//! overwrite's call tape (`ssync-core` test `q1_delta_ops`) through its own
//! request construction and HTTP/2 session, and every frame the session hands
//! to its transport is counted.
//!
//! The transport is an in-memory pipe seeded into the pool in place of a
//! dialed connection: no listener, socket, DNS or TLS. These are plaintext
//! HTTP/2 bytes, not LAN wire bytes (no TLS records, TCP or IP). The peer is a
//! hyper stand-in with the server's HTTP/2 settings and canned replies shaped
//! like server c5264816's, so only the request direction is production
//! encoding; the server's own reply framing is measured in its repository.
//!
//! Core retries above `Remote`, so each lost attempt is a complete request
//! whose stream the peer resets after reading it. Attempts are counted apart.
use super::super::super::{HttpRemote, h2::Session};
use super::super::*;
use crate::{PutOutcome, Remote, RemoteError};
use http_body_util::{BodyExt, Full};
use hyper::{
    Request, Response,
    body::{Bytes, Incoming},
    service::service_fn,
};
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::{
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

pub(super) const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const VAULT: usize = 625;
const HEADERS: u8 = 1;
const CONTINUATION: u8 = 9;
type Failure = Box<dyn std::error::Error + Send + Sync>;

/// Streaming frame census of one direction: `(stream, type) -> (frames, payload bytes)`.
#[derive(Default)]
pub(super) struct Lane {
    preface: usize,
    head: Vec<u8>,
    payload: usize,
    frames: BTreeMap<(u32, u8), (u64, u64)>,
    bytes: u64,
}

impl Lane {
    fn feed(&mut self, mut bytes: &[u8]) {
        self.bytes += bytes.len() as u64;
        while !bytes.is_empty() {
            let skip = if self.preface > 0 {
                &mut self.preface
            } else {
                &mut self.payload
            };
            if *skip > 0 {
                let n = (*skip).min(bytes.len());
                *skip -= n;
                bytes = &bytes[n..];
                continue;
            }
            let n = (9 - self.head.len()).min(bytes.len());
            self.head.extend_from_slice(&bytes[..n]);
            bytes = &bytes[n..];
            if let [a, b, c, kind, _, s0, s1, s2, s3] = self.head[..] {
                self.payload = usize::from(a) << 16 | usize::from(b) << 8 | usize::from(c);
                let stream = u32::from_be_bytes([s0, s1, s2, s3]) & 0x7fff_ffff;
                let entry = self.frames.entry((stream, kind)).or_default();
                entry.0 += 1;
                entry.1 += self.payload as u64;
                self.head.clear();
            }
        }
    }

    /// `[header-block bytes, DATA payload, DATA frame headers, other frames]` of one stream.
    fn stream(&self, stream: u32) -> [u64; 4] {
        let mut split = [0; 4];
        for (&(_, kind), &(frames, payload)) in self.frames.range((stream, 0)..=(stream, u8::MAX)) {
            match kind {
                HEADERS | CONTINUATION => split[0] += frames * 9 + payload,
                0 => {
                    split[1] += payload;
                    split[2] += frames * 9;
                }
                _ => split[3] += frames * 9 + payload,
            }
        }
        split
    }

    fn complete(&self) -> bool {
        self.head.is_empty() && self.payload == 0 && self.preface == 0
    }
}

/// The session's transport: `[written by the client, written by the peer]`.
pub(super) struct Meter<T>(pub(super) T, pub(super) Arc<Mutex<[Lane; 2]>>);

impl<T: AsyncRead + Unpin> AsyncRead for Meter<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.0).poll_read(cx, buf);
        self.1.lock().unwrap()[1].feed(&buf.filled()[before..]);
        result
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Meter<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.0).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = result {
            self.1.lock().unwrap()[0].feed(&buf[..n]);
        }
        result
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

/// Stand-in server state: a vault header, a log at head 1 and two pending faults.
pub(super) struct Peer {
    vault: Bytes,
    stats: String,
    /// The appended record as a log page entry.
    entry: Option<Bytes>,
    lose_put: bool,
    lose_append: bool,
    /// Decoded request heads, one per distinct shape.
    seen: Vec<String>,
}

async fn serve(
    peer: Arc<Mutex<Peer>>,
    req: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Failure> {
    let (head, body) = req.into_parts();
    let body = body.collect().await?.to_bytes();
    let mut peer = peer.lock().unwrap();
    let target = head.uri.path_and_query().unwrap().as_str();
    let shape = format!(
        "{} {} [{}]",
        head.method,
        match target.strip_prefix("/v1/blobs/") {
            Some(id) => format!("/v1/blobs/<{} hex>", id.len()),
            None => target.to_owned(),
        },
        head.headers
            .iter()
            .map(|(name, value)| format!("{name}: <{}>", value.len()))
            .collect::<Vec<_>>()
            .join(", ")
    );
    if !peer.seen.contains(&shape) {
        peer.seen.push(shape);
    }
    let reply = |status: u16, kind: &str, extra: Option<(&str, String)>, body: Bytes| {
        let mut reply = Response::builder()
            .status(status)
            .header("content-type", kind);
        if let Some((name, value)) = extra {
            reply = reply.header(name, value);
        }
        Ok(reply
            .header("content-length", body.len())
            .body(Full::new(body))
            .unwrap())
    };
    match (head.method.as_str(), target) {
        ("GET", "/v1/vault") => reply(
            200,
            "application/octet-stream",
            Some((
                "etag",
                format!("\"{}\"", blake3::hash(&peer.vault).to_hex()),
            )),
            peer.vault.clone(),
        ),
        ("GET", "/v1/stats") => reply(200, "application/json", None, peer.stats.clone().into()),
        ("GET", "/v1/log?after=1&limit=4096&max_bytes=8388608") => reply(
            200,
            "application/vnd.ssync.log-frames",
            Some((
                "x-ssync-head-seq",
                (1 + u64::from(peer.entry.is_some())).to_string(),
            )),
            peer.entry.clone().unwrap_or_default(),
        ),
        ("PUT", path) if path.starts_with("/v1/blobs/") => {
            // Lost before storage, as on the tape: the retry is a first write.
            if std::mem::take(&mut peer.lose_put) {
                return Err("lost blob upload".into());
            }
            reply(201, "application/octet-stream", None, Bytes::new())
        }
        ("POST", "/v1/log") => {
            assert_eq!(head.headers["x-ssync-expect-head"], "1");
            let created = peer.entry.is_none();
            if created {
                // PROTOCOL: seq (8) + length (4) + record id (16) + frame.
                let mut entry = 2u64.to_be_bytes().to_vec();
                entry.extend((body.len() as u32).to_be_bytes());
                entry.extend(hex::decode(&head.headers["x-ssync-record-id"]).unwrap());
                entry.extend(&body);
                peer.entry = Some(entry.into());
            }
            // Lost after storage: the retry is acknowledged as a duplicate.
            if std::mem::take(&mut peer.lose_append) {
                return Err("lost append acknowledgement".into());
            }
            reply(
                if created { 201 } else { 200 },
                "application/json",
                None,
                Bytes::from_static(b"{\"seq\":2}"),
            )
        }
        other => panic!("unexpected request {other:?}"),
    }
}

/// The stand-in peer on `io`, with the HTTP/2 settings of the server's
/// `transport::auto_config`.
pub(super) async fn serve_h2<T: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    io: T,
    peer: Arc<Mutex<Peer>>,
) {
    let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
        .initial_stream_window_size(4 << 20)
        .initial_connection_window_size(16 << 20)
        .adaptive_window(false)
        .max_frame_size(16 << 10)
        .max_concurrent_streams(32)
        .serve_connection(
            TokioIo::new(io),
            service_fn(move |req| serve(peer.clone(), req)),
        )
        .await;
}

/// Deterministic incompressible bytes; `tag` separates the bodies.
fn body(tag: u64, len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    blake3::Hasher::new()
        .update(&tag.to_le_bytes())
        .finalize_xof()
        .fill(&mut bytes);
    bytes
}

/// One `get_vault` + `read_log`, as every Core sync issues them.
fn sync(remote: &HttpRemote, calls: &mut Vec<&'static str>, frame: Option<usize>) {
    assert_eq!(remote.get_vault().unwrap().unwrap().bytes.len(), VAULT);
    calls.push("get_vault");
    let page = remote.read_log(1, 4096, 8 << 20).unwrap();
    let sizes: Vec<_> = page.entries.iter().map(|e| e.payload.len()).collect();
    assert_eq!(sizes, Vec::from_iter(frame));
    calls.push(match frame {
        Some(_) => "read_log (one record)",
        None => "read_log (empty)",
    });
}

/// `blob`: one sealed chunk; `edited`: chunks the overwrite replaces; `frame`:
/// the overwrite's log frame. `link` connects a session to the stand-in peer
/// through a `Meter` on the given lanes. Returns `[bytes written by the client,
/// request bodies, bytes written by the peer]`, all HTTP/2 plaintext.
pub(super) fn replay<F>(
    blob: usize,
    edited: u64,
    frame: usize,
    remote: &HttpRemote,
    link: impl FnOnce(Arc<Mutex<Peer>>, Arc<Mutex<[Lane; 2]>>, Duration) -> F,
) -> [u64; 3]
where
    F: Future<Output = io::Result<Arc<Session>>> + Send + 'static,
{
    let lanes = Arc::new(Mutex::new(<[Lane; 2]>::default()));
    lanes.lock().unwrap()[0].preface = 24;
    let stats = format!(
        "{{\"blob_bytes\":{},\"blob_count\":{edited},\"capabilities\":[\"batch_blobs\",\
         \"fetch_batch\",\"blob_16m_framed\",\"packfile\",\"h2\"],\"log_bytes\":41226,\
         \"log_head\":1,\"protocol\":1,\"protocol_revision\":3,\"server_version\":\"0.1.0\",\
         \"vault_initialized\":true,\"waiting_polls\":0}}",
        edited * blob as u64
    );
    let peer = Arc::new(Mutex::new(Peer {
        vault: body(1, VAULT).into(),
        stats,
        entry: None,
        lose_put: true,
        lose_append: true,
        seen: Vec::new(),
    }));
    let idle = remote.pool.config.max_idle_age();
    let session = super::super::super::h2::wait(
        Duration::from_secs(30),
        link(peer.clone(), lanes.clone(), idle),
    )
    .unwrap();
    // What `Pool::route` stores after ALPN selects h2 on a dialed connection.
    *remote.pool.h2.lock().unwrap() = Some(session);

    let mut calls = Vec::new();
    sync(remote, &mut calls, None);
    let first = body(100, blob);
    let lost = remote.put_blob(blake3::hash(&first).as_bytes(), &first);
    assert!(matches!(lost, Err(RemoteError::Network(_))), "{lost:?}");
    calls.push("put_blob (lost)");
    for i in 0..edited {
        let bytes = body(100 + i, blob);
        let stored = remote.put_blob(blake3::hash(&bytes).as_bytes(), &bytes);
        assert!(matches!(stored, Ok(PutOutcome::Created)), "{stored:?}");
        calls.push(if i == 0 {
            "put_blob (retry)"
        } else {
            "put_blob"
        });
    }
    sync(remote, &mut calls, None);
    assert_eq!(remote.stats().unwrap().blob_count, edited);
    calls.push("stats");
    let record = body(3, frame);
    let lost = remote.append_log(&[2; 16], &record, Some(1));
    assert!(matches!(lost, Err(RemoteError::Network(_))), "{lost:?}");
    calls.push("append_log (lost)");
    assert_eq!(remote.append_log(&[2; 16], &record, Some(1)).unwrap(), 2);
    calls.push("append_log (retry)");
    sync(remote, &mut calls, Some(frame));

    let peer = peer.lock().unwrap();
    assert!(!peer.lose_put && !peer.lose_append);
    println!("request heads as decoded by the peer (values as lengths):");
    for shape in &peer.seen {
        println!("  {shape}");
    }
    let lanes = lanes.lock().unwrap();
    assert!(lanes.iter().all(Lane::complete));
    let opened: Vec<u32> = (lanes[0].frames.keys())
        .filter(|key| key.1 == HEADERS)
        .map(|key| key.0)
        .collect();
    // One stream per call, in call order: nothing was sent twice below `Remote`.
    assert_eq!(
        opened,
        Vec::from_iter((0..calls.len() as u32).map(|i| 2 * i + 1))
    );
    // Per call label: client `[header blocks, body, DATA frame headers, stream
    // control]`, the same four for the peer, and the number of calls.
    let mut rows: Vec<(&str, [u64; 9])> = Vec::new();
    let mut total = [0u64; 9];
    for (i, label) in calls.iter().enumerate() {
        let stream = 2 * i as u32 + 1;
        let split = [lanes[0].stream(stream), lanes[1].stream(stream)].concat();
        let row = match rows.iter_mut().find(|row| row.0 == *label) {
            Some(row) => row,
            None => {
                rows.push((label, [0; 9]));
                rows.last_mut().unwrap()
            }
        };
        for (i, part) in split.iter().chain([&1]).enumerate() {
            row.1[i] += part;
            total[i] += part;
        }
    }
    println!(
        "client-written bytes by call (header blocks | body | DATA frame headers | stream \
         control), then the stand-in peer's (header blocks | body | DATA frame headers | \
         stream control):"
    );
    for (label, r) in &rows {
        println!(
            "  {:>2} x {label:<22} {:>5} | {:>9} | {:>6} | {:>3}   peer {:>4} | {:>6} | {:>3} | {:>5}",
            r[8], r[0], r[1], r[2], r[3], r[4], r[5], r[6], r[7]
        );
    }
    let [client, server] = &*lanes;
    let streams: u64 = total[..4].iter().sum();
    let connection = client.bytes - streams;
    let kinds = |lane: &Lane| -> Vec<String> {
        (lane.frames.range((0, 0)..=(0, u8::MAX)))
            .map(|(key, n)| format!("type {} x {} ({} bytes)", key.1, n.0, n.0 * 9 + n.1))
            .collect()
    };
    println!(
        "request direction: total={} header_blocks={} body={} data_frame_headers={} \
         stream_control={} connection={connection} (preface 24 + {})",
        client.bytes,
        total[0],
        total[1],
        total[2],
        total[3],
        kinds(client).join(", ")
    );
    let retried = |part: usize| -> u64 {
        (rows.iter().filter(|row| row.0.ends_with("(lost)")))
            .map(|row| row.1[part])
            .sum()
    };
    println!(
        "  of which lost attempts: header_blocks={} body={} data_frame_headers={} stream_control={}",
        retried(0),
        retried(1),
        retried(2),
        retried(3)
    );
    println!(
        "request metadata and framing (total - body) = {}; without lost attempts = {}",
        client.bytes - total[1],
        client.bytes - total[1] - retried(0) - retried(2) - retried(3)
    );
    println!(
        "stand-in peer direction (not the server's encoding): total={} body={} connection: {}",
        server.bytes,
        total[5],
        kinds(server).join(", ")
    );
    let bodies = (edited + 1) * blob as u64 + 2 * frame as u64;
    assert_eq!(total[1], bodies);
    // The peer's 16 KiB frame limit bounds every DATA frame.
    assert!(total[2] >= 9 * bodies.div_ceil(16 << 10));
    [client.bytes, bodies, server.bytes]
}

fn overwrite(blob: usize, edited: u64, frame: usize) -> [u64; 2] {
    // `.invalid` never resolves: a request that missed the seeded session fails.
    let remote = HttpRemote::new("https://q1.invalid", TOKEN).unwrap();
    let [total, bodies, _] = replay(
        blob,
        edited,
        frame,
        &remote,
        |peer, lanes, idle| async move {
            let (client, server) = tokio::io::duplex(1 << 16);
            tokio::spawn(serve_h2(server, peer));
            Session::start(Meter(client, lanes), idle).await
        },
    );
    [total, bodies]
}

#[test]
fn q1_small_overwrite_request_framing() {
    // One edited 4 MiB chunk and a 561-byte record, as on the small call tape.
    let [total, bodies] = overwrite((4 << 20) + 46, 1, 561);
    assert!(total - bodies < 16 << 10, "{}", total - bodies);
}

/// The 10 GiB overwrite shape of 55b201af: 13 edited 8 MiB chunks (14 PUT
/// attempts) and a 42,545-byte log frame. About 117 MiB crosses the pipe.
#[test]
#[ignore = "moves 14 x 8 MiB through an in-memory pipe; run explicitly"]
fn q1_10gib_delta_overwrite_request_framing() {
    let [total, bodies] = overwrite((8 << 20) + 46, 13, 42_545);
    assert!(total - bodies < 128 << 10, "{}", total - bodies);
}
