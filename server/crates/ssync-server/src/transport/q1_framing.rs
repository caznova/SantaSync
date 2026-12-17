//! Q1 transport overhead, response direction: the production v1 router behind
//! the production connection configuration (`driven`/`auto_config`) over an
//! in-memory pipe, counting every HTTP/2 frame the server writes while a
//! client replays the 1% delta overwrite's request list.
//!
//! The request list is the Core `Remote` call tape of client 55b201af
//! (`q1_delta_ops`): sync, 13 + 1 single-blob PUTs, sync, stats, two appends
//! of one record, sync. Both retries are modelled as lost acknowledgements:
//! the server answers each attempt in full and the client sends it again.
//!
//! No listener, socket or TLS is involved. These are plaintext HTTP/2 bytes
//! handed to the transport, not LAN wire bytes. The requests come from a
//! hyper test client, so only the response direction is this server's encoding.
use super::*;
use crate::{
    App, Ops, StorageConfig,
    auth::{Policy, Tokens},
};
use axum::body::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http2;
use std::{collections::BTreeMap, sync::Mutex};
use tokio::io::DuplexStream;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const HEADERS: u8 = 1;
const CONTINUATION: u8 = 9;

/// Streaming frame census of one direction: `(stream, type) -> (frames, payload bytes)`.
#[derive(Default)]
struct Lane {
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

/// The test client's end of the pipe: `[written by the client, written by the server]`.
struct Meter(DuplexStream, Arc<Mutex<[Lane; 2]>>);

impl AsyncRead for Meter {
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

impl AsyncWrite for Meter {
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

/// The production v1 router over a real store in `root`; no limits, audit or extensions.
fn v1(root: &std::path::Path) -> (Router, impl Sized + use<>) {
    let epoch = Arc::new(crate::gc::Epoch::default());
    let writers = Arc::new(crate::gc::Writers::default());
    let (dir, released) = crate::directory::Directory::open(root).unwrap();
    let (index, journal) = crate::store::start(&dir).unwrap();
    let (db, closed) = crate::db::Db::open(dir.clone(), journal, epoch.clone()).unwrap();
    let blobs = crate::blobs::Blobs::new(dir, db.clone(), index, writers.clone()).unwrap();
    let gc = Arc::new(crate::gc::Gc::open(false, false, false, epoch, writers, None).unwrap());
    let ops = Arc::new(Ops {
        limiter: None,
        audit: None,
        stats_extended: false,
        watermark: None,
        scrub: Arc::new(crate::scrub::Scrub::new(false, 0).with_packs(blobs.packs())),
    });
    let app = App::new(
        Policy::from(Tokens::new([TOKEN]).unwrap()),
        StorageConfig::default(),
        Arc::new(crate::checkpoint::CheckpointStore::disabled()),
        gc,
        Arc::new(crate::gc::ActiveUploads::default()),
        blobs,
        db,
        ops,
    );
    (crate::http::router(app), (released, closed))
}

/// Deterministic incompressible bytes; `tag` separates the bodies.
fn body(tag: u64, len: usize) -> Bytes {
    let mut bytes = vec![0; len];
    blake3::Hasher::new()
        .update(&tag.to_le_bytes())
        .finalize_xof()
        .fill(&mut bytes);
    bytes.into()
}

struct Client {
    sender: http2::SendRequest<Full<Bytes>>,
    lanes: Arc<Mutex<[Lane; 2]>>,
    /// `(label, client stream, status, response body bytes)` in request order.
    log: Vec<(String, u32, u16, usize)>,
    shown: Vec<String>,
}

impl Client {
    /// Sends the header list `HttpRemote` builds for this operation, in its order.
    async fn send(
        &mut self,
        label: &str,
        method: &str,
        path: &str,
        extra: &[(&str, String)],
        body: Bytes,
        expect: u16,
    ) -> Bytes {
        let mut request = hyper::Request::builder()
            .method(method)
            .uri(format!("https://q1.invalid/v1{path}"))
            .header("authorization", format!("Bearer {TOKEN}"))
            .header("accept-encoding", "identity");
        for (name, value) in extra {
            request = request.header(*name, value);
        }
        if matches!(method, "PUT" | "POST") {
            request = request.header("content-length", body.len());
        }
        let reply = self
            .sender
            .send_request(request.body(Full::new(body)).unwrap())
            .await
            .unwrap();
        let status = reply.status().as_u16();
        let head: Vec<_> = reply
            .headers()
            .iter()
            .map(|(name, value)| match name.as_str() {
                "date" => "date: <29 bytes>".to_owned(),
                name => format!("{name}: {}", value.to_str().unwrap()),
            })
            .collect();
        let bytes = reply.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            status,
            expect,
            "{label}: {}",
            String::from_utf8_lossy(&bytes)
        );
        if !self.shown.iter().any(|seen| seen == label) {
            println!(
                "reply {label}: {status} [{}] body={}",
                head.join(", "),
                bytes.len()
            );
            self.shown.push(label.to_owned());
        }
        let stream = 2 * self.log.len() as u32 + 1;
        self.log
            .push((label.to_owned(), stream, status, bytes.len()));
        bytes
    }

    async fn sync(&mut self, vault: &Bytes, expect_frame: Option<usize>) {
        assert_eq!(
            self.send("get_vault", "GET", "/vault", &[], Bytes::new(), 200)
                .await,
            vault
        );
        let page = self
            .send(
                if expect_frame.is_some() {
                    "read_log one record"
                } else {
                    "read_log empty"
                },
                "GET",
                "/log?after=1&limit=4096&max_bytes=8388608",
                &[],
                Bytes::new(),
                200,
            )
            .await;
        // PROTOCOL: each entry is seq (8) + record id (16) + length (4) + frame.
        assert_eq!(page.len(), expect_frame.map_or(0, |frame| frame + 28));
    }

    async fn append(&mut self, label: &str, id: [u8; 16], head: u64, frame: &Bytes, expect: u16) {
        let extra = [
            ("content-type", "application/octet-stream".to_owned()),
            ("x-ssync-record-id", hex::encode(id)),
            ("x-ssync-expect-head", head.to_string()),
        ];
        let reply = self
            .send(label, "POST", "/log", &extra, frame.clone(), expect)
            .await;
        assert_eq!(reply, format!("{{\"seq\":{}}}", head + 1).as_bytes());
    }

    async fn put(&mut self, label: &str, blob: &Bytes, expect: u16) {
        let path = format!("/blobs/{}", blake3::hash(blob).to_hex());
        let extra = [("content-type", "application/octet-stream".to_owned())];
        let reply = self
            .send(label, "PUT", &path, &extra, blob.clone(), expect)
            .await;
        assert!(reply.is_empty());
    }
}

/// `blob`: one sealed chunk; `edited`: chunks the overwrite replaces; `frames`:
/// the baseline and overwrite log frames. Returns the server-written bytes.
async fn overwrite(blob: usize, edited: u64, vault: usize, frames: [usize; 2]) -> u64 {
    let temp = tempfile::tempdir().unwrap();
    let (router, _store) = v1(&temp.path().join("vault"));
    let (peer, server) = tokio::io::duplex(1 << 16);
    let stop = CancellationToken::new();
    let conn = tokio::spawn(driven(
        server,
        router,
        Arc::new(Semaphore::new(64)),
        stop.clone(),
    ));
    let lanes = Arc::new(Mutex::new(<[Lane; 2]>::default()));
    lanes.lock().unwrap()[0].preface = 24;
    // The stream and connection windows `ssync-net` configures on its sessions.
    let (sender, driver) = http2::Builder::new(TokioExecutor::new())
        .initial_stream_window_size(4 << 20)
        .initial_connection_window_size(16 << 20)
        .handshake(TokioIo::new(Meter(peer, lanes.clone())))
        .await
        .unwrap();
    let driver = tokio::spawn(driver);
    let mut client = Client {
        sender,
        lanes: lanes.clone(),
        log: vec![],
        shown: vec![],
    };

    let vault = body(1, vault);
    let [base, frame] = [body(2, frames[0]), body(3, frames[1])];
    let condition = [("if-none-match", "*".to_owned())];
    client
        .send(
            "create vault",
            "PUT",
            "/vault",
            &condition,
            vault.clone(),
            201,
        )
        .await;
    client
        .append("baseline append", [1; 16], 0, &base, 201)
        .await;
    let setup = client.log.len();
    let before: Vec<u64> = lanes
        .lock()
        .unwrap()
        .iter()
        .map(|lane| lane.bytes)
        .collect();

    client.sync(&vault, None).await;
    let first = body(100, blob);
    client.put("put_blob lost ack", &first, 201).await;
    client.put("put_blob retry", &first, 200).await;
    for i in 1..edited {
        client.put("put_blob", &body(100 + i, blob), 201).await;
    }
    client.sync(&vault, None).await;
    let stats = client
        .send("stats", "GET", "/stats", &[], Bytes::new(), 200)
        .await;
    println!("stats body: {}", String::from_utf8_lossy(&stats));
    let stats: serde_json::Value = serde_json::from_slice(&stats).unwrap();
    assert_eq!(stats["blob_count"], edited);
    assert_eq!(stats["blob_bytes"], edited * blob as u64);
    client
        .append("append_log lost ack", [2; 16], 1, &frame, 201)
        .await;
    client
        .append("append_log retry", [2; 16], 1, &frame, 200)
        .await;
    client.sync(&vault, Some(frame.len())).await;

    drop(client.sender);
    driver.await.unwrap().unwrap();
    stop.cancel();
    conn.await.unwrap().unwrap();
    let lanes = client.lanes.lock().unwrap();
    assert!(lanes.iter().all(Lane::complete));
    for lane in lanes.iter() {
        let framed: u64 = lane
            .frames
            .values()
            .map(|(n, payload)| n * 9 + payload)
            .sum();
        assert_eq!(
            lane.bytes,
            framed + if std::ptr::eq(lane, &lanes[0]) { 24 } else { 0 }
        );
    }
    let server = &lanes[1];
    // [header blocks, body payload, DATA frame headers, stream control, replies]
    let mut total = [0u64; 5];
    let mut rows: Vec<(String, [u64; 5])> = Vec::new();
    for (label, stream, _, body) in &client.log[setup..] {
        let split = server.stream(*stream);
        assert_eq!(split[1], *body as u64, "{label}");
        let label = label
            .replace(" lost ack", " (lost ack)")
            .replace(" retry", " (retry)");
        let row = match rows.iter_mut().find(|row| row.0 == label) {
            Some(row) => row,
            None => {
                rows.push((label, [0; 5]));
                rows.last_mut().unwrap()
            }
        };
        for (sum, part) in row.1.iter_mut().zip(split.iter().chain([&1])) {
            *sum += part;
        }
        for (sum, part) in total.iter_mut().zip(split.iter().chain([&1])) {
            *sum += part;
        }
    }
    println!(
        "server-written bytes by reply (header blocks | body | DATA frame headers | stream control):"
    );
    for (label, [head, body, data, control, replies]) in &rows {
        println!("  {replies:>2} x {label:<24} {head:>6} | {body:>8} | {data:>4} | {control:>4}");
    }
    // Connection-level frames after the handshake: flow-control credit for the uploads.
    let measured = server.bytes - before[1];
    let streams: u64 = total[..4].iter().sum();
    let connection = measured - streams;
    let window: (u64, u64) = server.frames.get(&(0, 8)).copied().unwrap_or_default();
    println!(
        "response direction: total={measured} header_blocks={} body={} data_frame_headers={} \
         stream_control={} connection_control={connection} (all-run connection WINDOW_UPDATE frames={})",
        total[0], total[1], total[2], total[3], window.0
    );
    println!(
        "request direction as sent by the hyper test client (not ssync-net): {}",
        lanes[0].bytes - before[0]
    );
    // Every reply byte that is not a body the client asked for.
    assert_eq!(
        total[1],
        3 * vault.len() as u64 + stats_len(&stats) + 2 * 9 + frame.len() as u64 + 28
    );
    let overhead = measured - total[1];
    println!("response metadata and framing (total - body) = {overhead}");
    measured
}

fn stats_len(stats: &serde_json::Value) -> u64 {
    serde_json::to_vec(stats).unwrap().len() as u64
}

fn run(blob: usize, edited: u64, frames: [usize; 2]) -> u64 {
    // Time only: no I/O driver, so not even a wake-up socketpair is created.
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(overwrite(blob, edited, 625, frames))
}

#[test]
fn q1_small_overwrite_reply_framing() {
    // One edited 4 MiB chunk, as in the client's small call tape.
    let total = run((4 << 20) + 46, 1, [560, 561]);
    assert!(total < 8 << 10, "{total}");
}

/// The exact 10 GiB overwrite shape of client 55b201af: 13 edited 8 MiB chunks
/// (14 PUT attempts) and a 42,545-byte log frame after a 41,226-byte baseline.
#[test]
#[ignore = "writes 13 x 8 MiB blobs to a temporary store; run explicitly"]
fn q1_10gib_delta_overwrite_reply_framing() {
    // Each 8 MiB upload draws roughly 255 stream WINDOW_UPDATE frames (13 bytes
    // each); their exact number follows the pipe's scheduling, so only bound it.
    let total = run((8 << 20) + 46, 13, [41_226, 42_545]);
    assert!(total < 128 << 10, "{total}");
}
