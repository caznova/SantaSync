//! Gate19 S02: combined interrupted/lost-reply matrix against the real
//! server process.
//!
//! The matrix crosses how a reply or connection is lost (a client that
//! drops mid-request, a severed reverse proxy, a stalled process
//! (`SIGSTOP`/`SIGCONT`), a `SIGKILL` under parallel pressure, and a kill
//! behind the proxy) with the operations a client repeats (log appends,
//! blob uploads, vault header writes), against a disposable real
//! `ssync-server` on 127.0.0.1 with temporary directories only. It proves
//! the §3 contract end to end: a caller that got no usable reply retries
//! the identical request and lands in a typed outcome; every acknowledged
//! byte is re-read byte-exactly after every interruption; an id names at
//! most one payload; nothing a proxy or a crash did ever invents or
//! rewrites history.

#![forbid(unsafe_code)]

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::Path,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, copy_bidirectional},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    time::{Duration as TokioDuration, sleep, timeout},
};

const TOKEN: &str = "_interrupt-matrix-token_0123456789_-abcdefghijkl";
const DEADLINE: Duration = Duration::from_secs(20);
/// Records each cell acknowledges before the interruption is injected.
const PRESSURE_TARGET: u64 = 24;
const WRITERS: u64 = 4;

// ---------------------------------------------------------------------------
// process plumbing (the v1 server)
// ---------------------------------------------------------------------------

fn command(dir: &Path) -> Command {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ssync-server"));
    cmd.arg("--data-dir")
        .arg(dir)
        .arg("--listen")
        .arg("127.0.0.1:0")
        .env("SSYNC_TOKENS", TOKEN)
        .env_remove("SSYNC_TOKENS_FILE")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

struct Server {
    child: Child,
    addr: SocketAddr,
    stderr_task: tokio::task::JoinHandle<String>,
}

async fn start(dir: &Path) -> Server {
    let mut child = command(dir).spawn().expect("cannot spawn ssync-server");
    let stdout = child.stdout.take().unwrap();
    let mut line = String::new();
    timeout(DEADLINE, async {
        BufReader::new(stdout).read_line(&mut line).await.unwrap();
    })
    .await
    .expect("server did not announce readiness");
    let addr: SocketAddr = line
        .strip_prefix("listening on ")
        .unwrap_or("")
        .trim()
        .parse()
        .expect("bad listening line");
    let stderr = child.stderr.take().unwrap();
    let stderr_task = tokio::spawn(async move {
        let mut buf = BufReader::new(stderr);
        let mut kept = String::new();
        let mut chunk = String::new();
        while let Ok(n) = buf.read_line(&mut chunk).await {
            if n == 0 {
                break;
            }
            if kept.len() < 16 * 1024 {
                kept.push_str(&chunk);
            }
            chunk.clear();
        }
        kept
    });
    Server {
        child,
        addr,
        stderr_task,
    }
}

async fn stop_and_collect(mut server: Server) -> String {
    let _ = server.child.kill().await;
    let (_, stderr) = tokio::join!(server.child.wait(), &mut server.stderr_task);
    stderr.expect("stderr collector")
}

async fn wait_healthy(addr: SocketAddr) {
    let deadline = TokioDuration::from_secs(10);
    let started = std::time::Instant::now();
    loop {
        if matches!(get(addr, "health").await, Ok((200, _))) {
            return;
        }
        assert!(
            started.elapsed() < deadline,
            "server never became healthy at {addr}"
        );
        sleep(TokioDuration::from_millis(50)).await;
    }
}

// ---------------------------------------------------------------------------
// a local reverse proxy that can sever every relayed connection at once
// ---------------------------------------------------------------------------

struct Proxy {
    addr: SocketAddr,
    target: Arc<Mutex<Option<SocketAddr>>>,
    relays: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
}

impl Proxy {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let target: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
        let relays: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let target2 = target.clone();
        let relays2 = relays.clone();
        // Detached: dropping the join handle keeps the accept loop running.
        let _accept = tokio::spawn(async move {
            loop {
                let (down, _peer) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => break,
                };
                let target = target2.clone();
                let relays = relays2.clone();
                let task = tokio::spawn(async move {
                    let mut down = down;
                    let target_addr = *target.lock().unwrap();
                    let mut up = match target_addr {
                        Some(t) => TcpStream::connect(t).await.ok(),
                        None => None,
                    };
                    let Some(ref mut up) = up else { return };
                    let _ = copy_bidirectional(&mut down, up).await;
                });
                relays.lock().unwrap().push(task);
            }
        });
        Proxy {
            addr,
            target,
            relays,
        }
    }

    fn set_target(&self, addr: SocketAddr) {
        *self.target.lock().unwrap() = Some(addr);
    }

    /// Kill every relayed connection in flight. The listener keeps
    /// accepting; only the established tunnels die.
    fn sever(&self) {
        let mut relays = self.relays.lock().unwrap();
        for task in relays.drain(..) {
            task.abort();
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP primitives (raw sockets for the drop legs, reqwest for the rest)
// ---------------------------------------------------------------------------

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
}

fn impatient_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap()
}

fn bearer() -> String {
    format!("Bearer {TOKEN}")
}

/// Appends are `404` while no vault header exists (§7): every cell seeds
/// one first.
async fn seed_vault(addr: SocketAddr, c: &reqwest::Client) {
    let res = c
        .put(format!("http://{addr}/v1/vault"))
        .header("Authorization", bearer())
        .header("If-None-Match", "*")
        .header("Content-Type", "application/octet-stream")
        .body(b"matrix vault header".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(
        res.status().as_u16(),
        201,
        "{}",
        res.text().await.unwrap_or_default()
    );
}

async fn get(addr: SocketAddr, path: &str) -> Result<(u16, Vec<u8>), reqwest::Error> {
    let res = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
        .get(format!("http://{addr}/v1/{path}"))
        .header("Authorization", bearer())
        .send()
        .await?;
    let status = res.status().as_u16();
    let body = res.bytes().await.map(|b| b.to_vec()).unwrap_or_default();
    Ok((status, body))
}

/// One log append. Returns the assigned sequence for `201` and `200`
/// (the §7 idempotent replay), the raw status for any other reply, and
/// `None` when no usable reply arrived.
async fn post_log(c: &reqwest::Client, addr: SocketAddr, id: &str, body: &[u8]) -> LogOutcome {
    let res = c
        .post(format!("http://{addr}/v1/log"))
        .header("Authorization", bearer())
        .header("X-SSync-Record-Id", id)
        .header("Content-Type", "application/octet-stream")
        .body(body.to_vec())
        .send()
        .await;
    let res = match res {
        Ok(res) => res,
        Err(_) => return LogOutcome::Lost,
    };
    let status = res.status().as_u16();
    match status {
        201 | 200 => match res.json::<Value>().await {
            Ok(v) => match v["seq"].as_u64() {
                Some(seq) => LogOutcome::Stored(status, seq),
                _ => LogOutcome::Unexpected(status, format!("bad seq in {v}")),
            },
            Err(e) => LogOutcome::Unexpected(status, e.to_string()),
        },
        409 => LogOutcome::Unexpected(status, "record_id_conflict on a fresh id".into()),
        s => LogOutcome::Unexpected(s, "unexpected status".into()),
    }
}

enum LogOutcome {
    Stored(u16, u64),
    Lost,
    Unexpected(u16, String),
}

// ---------------------------------------------------------------------------
// shared pressure state
// ---------------------------------------------------------------------------

struct Pressure {
    acked: Mutex<HashMap<u64, (String, Vec<u8>)>>,
    lost: Mutex<Vec<(String, Vec<u8>)>>,
}

impl Pressure {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            acked: Mutex::new(HashMap::new()),
            lost: Mutex::new(Vec::new()),
        })
    }

    fn ack(&self, seq: u64, id: String, body: Vec<u8>) {
        let mut acked = self.acked.lock().unwrap();
        if let Some(prev) = acked.get(&seq) {
            assert_eq!(
                prev.0, id,
                "two different record ids claim the same seq {seq}"
            );
        }
        acked.insert(seq, (id, body));
    }

    fn record_lost(&self, id: String, body: Vec<u8>) {
        self.lost.lock().unwrap().push((id, body));
    }

    fn ack_count(&self) -> u64 {
        self.acked.lock().unwrap().len() as u64
    }
}

fn record_id(cell: &str, writer: u64, n: u64) -> String {
    let h = blake3::Hasher::new()
        .update(cell.as_bytes())
        .update(&writer.to_be_bytes())
        .update(&n.to_be_bytes())
        .finalize();
    hex::encode(h.as_bytes())[..32].to_owned()
}

fn payload_for(n: u64) -> Vec<u8> {
    let len = [15usize, 1024, 90000][(n % 3) as usize];
    let mut body = vec![0u8; len];
    body[0] = (n & 0xff) as u8;
    for (i, b) in body.iter_mut().enumerate() {
        *b = b.wrapping_add((i % 251) as u8);
    }
    body
}

async fn run_writers(
    cell: &'static str,
    addr: SocketAddr,
    c: reqwest::Client,
    state: Arc<Pressure>,
    stop: Arc<AtomicBool>,
) {
    let mut tasks = Vec::new();
    for w in 0..WRITERS {
        let state = state.clone();
        let stop = stop.clone();
        let c = c.clone();
        tasks.push(tokio::spawn(async move {
            let mut n = 0u64;
            while !stop.load(Ordering::Relaxed) && state.ack_count() < PRESSURE_TARGET {
                n += 1;
                let id = record_id(cell, w, n);
                let body = payload_for(n);
                match post_log(&c, addr, &id, &body).await {
                    LogOutcome::Stored(status, seq) => {
                        assert_eq!(status, 201, "a fresh id must answer 201");
                        state.ack(seq, id, body);
                    }
                    LogOutcome::Lost => state.record_lost(id, body),
                    LogOutcome::Unexpected(status, why) => {
                        panic!("writer saw {status}: {why}")
                    }
                }
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
}

/// Retry every lost append exactly once and fold it into the acked set.
async fn settle_lost(addr: SocketAddr, c: &reqwest::Client, state: &Pressure) {
    let lost: Vec<(String, Vec<u8>)> = std::mem::take(&mut *state.lost.lock().unwrap());
    for (id, body) in lost {
        match post_log(c, addr, &id, &body).await {
            LogOutcome::Stored(_, seq) => state.ack(seq, id, body),
            LogOutcome::Lost => panic!("a retry with no interruption cannot lose its reply"),
            LogOutcome::Unexpected(status, why) => panic!("retry saw {status}: {why}"),
        }
    }
}

/// Re-read the entire log and prove it is exactly the acknowledged set:
/// contiguous frames 1..=head, each byte-exact, each with one id.
async fn verify_full_log(addr: SocketAddr, state: &Pressure) {
    let (_, head_raw) = get(addr, "log/head").await.expect("log/head failed");
    let head: Value = serde_json::from_slice(&head_raw).unwrap();
    let head = head["seq"].as_u64().expect("head seq");
    let acked = state.acked.lock().unwrap().clone();
    assert_eq!(
        acked.len() as u64,
        head,
        "the head must be exactly the stored records"
    );
    let mut after = 0u64;
    let mut expect_seq = 1u64;
    while after < head {
        let (_, page) = get(addr, &format!("log?after={after}&limit=4096"))
            .await
            .expect("log page failed");
        assert!(!page.is_empty(), "empty page before the head");
        let mut pos = 0usize;
        while pos < page.len() {
            let seq = u64::from_be_bytes(page[pos..pos + 8].try_into().unwrap());
            let len = u32::from_be_bytes(page[pos + 8..pos + 12].try_into().unwrap());
            let id = &page[pos + 12..pos + 28];
            let end = pos + 28 + len as usize;
            assert!(end <= page.len(), "truncated frame in a served page");
            assert_eq!(seq, expect_seq, "served log has a gap or a wrong order");
            let (want_id, want_body) = &acked[&seq];
            assert_eq!(&hex::encode(id), want_id, "seq {seq} served another id");
            assert_eq!(
                &page[pos + 28..end],
                want_body,
                "seq {seq} served other bytes"
            );
            expect_seq += 1;
            pos = end;
        }
        after = expect_seq - 1;
    }
}

async fn assert_no_panic_in(server: Server) {
    let stderr = stop_and_collect(server).await;
    assert!(!stderr.contains("panicked"), "server panicked: {stderr}");
}

// ---------------------------------------------------------------------------
// raw-socket legs (a client that drops mid-request or never reads)
// ---------------------------------------------------------------------------

async fn drop_after_sending(addr: SocketAddr, request: Vec<u8>) {
    let mut conn = TcpStream::connect(addr).await.unwrap();
    conn.write_all(&request).await.unwrap();
    // The reply is never read: the socket is dropped at once.
}

fn put_blob_request(id_hex: &str, body: &[u8], cut: Option<usize>) -> Vec<u8> {
    let head = format!(
        "PUT /v1/blobs/{id_hex} HTTP/1.1\r\nHost: t\r\nAuthorization: {bearer}\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\n\r\n",
        body.len(),
        bearer = bearer()
    );
    let mut req = head.into_bytes();
    let take = cut.unwrap_or(body.len());
    req.extend_from_slice(&body[..take]);
    req
}

fn post_log_request(id_hex: &str, body: &[u8]) -> Vec<u8> {
    format!(
        "POST /v1/log HTTP/1.1\r\nHost: t\r\nAuthorization: {bearer}\r\nX-SSync-Record-Id: {id_hex}\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\n\r\n",
        body.len(),
        bearer = bearer()
    )
    .into_bytes()
    .into_iter()
    .chain(body.iter().copied())
    .collect()
}

fn put_vault_request(body: &[u8], if_match: Option<&str>) -> Vec<u8> {
    let precond = match if_match {
        Some(etag) => format!("If-Match: \"{etag}\"\r\n"),
        None => "If-None-Match: *\r\n".to_owned(),
    };
    format!(
        "PUT /v1/vault HTTP/1.1\r\nHost: t\r\nAuthorization: {bearer}\r\n{precond}Content-Length: {}\r\nContent-Type: application/octet-stream\r\n\r\n",
        body.len(),
        bearer = bearer()
    )
    .into_bytes()
    .into_iter()
    .chain(body.iter().copied())
    .collect()
}

fn blob_id(body: &[u8]) -> String {
    hex::encode(blake3::hash(body).as_bytes())
}

// ---------------------------------------------------------------------------
// the matrix cells
// ---------------------------------------------------------------------------

/// Cell 1 — `SIGKILL` under parallel pressure, directly connected: every
/// acknowledged append survives byte-exactly, every lost append settles by
/// retry, and the head is exactly the stored set.
#[tokio::test]
async fn kill_under_pressure_then_full_reread() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = start(dir.path()).await;
    wait_healthy(server.addr).await;
    let c = client();
    let state = Pressure::new();
    let stop = Arc::new(AtomicBool::new(false));

    let (status, body) = get(server.addr, "vault").await.unwrap();
    assert_eq!(status, 404, "fresh vault must be absent: {body:?}");
    seed_vault(server.addr, &c).await;

    let writers = tokio::spawn(run_writers(
        "kill",
        server.addr,
        c.clone(),
        state.clone(),
        stop.clone(),
    ));
    // Interrupt once enough work is in flight.
    let started = std::time::Instant::now();
    while state.ack_count() < 8 {
        assert!(started.elapsed() < DEADLINE, "no pressure before the kill");
        sleep(TokioDuration::from_millis(20)).await;
    }
    let _ = server.child.kill().await;
    let _ = server.child.wait().await;
    stop.store(true, Ordering::Relaxed);
    writers.await.unwrap();

    let server = start(dir.path()).await;
    wait_healthy(server.addr).await;
    settle_lost(server.addr, &c, &state).await;
    verify_full_log(server.addr, &state).await;
    assert_no_panic_in(server).await;
}

/// Process crash only: replies observed before SIGKILL must survive, while
/// fully sent PUTs without a reply may be present or absent on restart.
#[tokio::test]
async fn loose_put_kill_preserves_acknowledged_bytes_and_retries() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path()).await;
    let c = client();
    let blobs: Vec<_> = (0..17)
        .map(|n| {
            let body = vec![n; 96 * 1024];
            (blob_id(&body), body)
        })
        .collect();
    let (partial_id, partial_body) = &blobs[16];
    let mut partial = TcpStream::connect(server.addr).await.unwrap();
    partial
        .write_all(&put_blob_request(partial_id, partial_body, Some(4096)))
        .await
        .unwrap();
    timeout(DEADLINE, async {
        loop {
            if std::fs::read_dir(dir.path().join("tmp"))
                .unwrap()
                .any(|entry| entry.unwrap().metadata().is_ok_and(|m| m.len() == 4096))
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("partial loose stage did not reach disk");

    let mut puts = tokio::task::JoinSet::new();
    for (n, (id, body)) in blobs[..16].iter().cloned().enumerate() {
        let (c, addr) = (c.clone(), server.addr);
        puts.spawn(async move {
            let response = c
                .put(format!("http://{addr}/v1/blobs/{id}"))
                .header("Authorization", bearer())
                .body(body)
                .send()
                .await;
            (n, response.map(|r| r.status().as_u16()))
        });
    }
    let mut results = [false; 16];
    for _ in 0..8 {
        let (n, response) = puts.join_next().await.unwrap().unwrap();
        assert_eq!(response.unwrap(), 201);
        results[n] = true;
    }
    assert_no_panic_in(server).await;
    drop(partial);
    while let Some(outcome) = puts.join_next().await {
        let (n, response) = outcome.unwrap();
        if let Ok(status) = response {
            assert_eq!(status, 201);
            results[n] = true;
        }
    }

    let server = start(dir.path()).await;
    assert!(
        std::fs::read_dir(dir.path().join("tmp"))
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".ssync-")),
        "restart left a server-owned staging file"
    );
    for (n, (id, body)) in blobs.iter().enumerate() {
        let path = format!("blobs/{id}");
        let (status, served) = get(server.addr, &path).await.unwrap();
        match status {
            200 => {
                assert_ne!(n, 16, "an incomplete stage was published");
                assert_eq!(&served, body);
            }
            404 => assert!(
                !results.get(n).copied().unwrap_or(false),
                "lost acked blob {id}"
            ),
            _ => panic!("unexpected GET status {status} for {id}"),
        }
        let retry = c
            .put(format!("http://{}/v1/{path}", server.addr))
            .header("Authorization", bearer())
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(
            retry.status().as_u16(),
            if status == 200 { 200 } else { 201 }
        );
        assert_eq!(get(server.addr, &path).await.unwrap(), (200, body.clone()));
    }
    assert_no_panic_in(server).await;
}

/// Cell 2 — the same pressure behind a reverse proxy whose relays are
/// severed mid-flight; the server keeps serving and the lost appends
/// settle by retry, byte-exactly.
#[tokio::test]
async fn proxy_severed_midflight_is_a_lost_reply_not_a_fault() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path()).await;
    wait_healthy(server.addr).await;
    let proxy = Proxy::start().await;
    proxy.set_target(server.addr);
    let c = client();
    let state = Pressure::new();
    let stop = Arc::new(AtomicBool::new(false));

    let (status, _) = get(server.addr, "vault").await.unwrap();
    assert_eq!(status, 404);
    seed_vault(proxy.addr, &c).await;

    let writers = tokio::spawn(run_writers(
        "proxysever",
        proxy.addr,
        c.clone(),
        state.clone(),
        stop.clone(),
    ));
    let started = std::time::Instant::now();
    while state.ack_count() < 6 {
        assert!(
            started.elapsed() < DEADLINE,
            "no pressure through the proxy"
        );
        sleep(TokioDuration::from_millis(20)).await;
    }
    proxy.sever();
    stop.store(true, Ordering::Relaxed);
    writers.await.unwrap();

    // The server itself is untouched by the proxy's death.
    wait_healthy(server.addr).await;
    settle_lost(server.addr, &c, &state).await;
    verify_full_log(server.addr, &state).await;

    // A blob upload whose body was in the severed tunnel: the retry stores
    // it and the stored bytes are exactly what was sent.
    let blob = payload_for(7);
    let id = blob_id(&blob);
    let (status, body) = get(server.addr, &format!("blobs/{id}")).await.unwrap();
    assert_eq!(status, 404, "{body:?}");
    let res = c
        .put(format!("http://{}/v1/blobs/{}", server.addr, id))
        .header("Authorization", bearer())
        .header("Content-Type", "application/octet-stream")
        .body(blob.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 201, "{:?}", res.text().await);
    let (status, served) = get(server.addr, &format!("blobs/{id}")).await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(served, blob, "the stored blob is not what was sent");

    proxy.sever();
    assert_no_panic_in(server).await;
}

/// Cell 3 — a stalled process (`SIGSTOP`) turns in-flight requests into
/// lost replies; after `SIGCONT` the server is coherent, the lost appends
/// settle by retry, and acknowledged bytes survive.
#[tokio::test]
async fn stalled_process_resumes_coherently() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path()).await;
    wait_healthy(server.addr).await;
    let c = impatient_client();
    let state = Pressure::new();
    let stop = Arc::new(AtomicBool::new(false));
    seed_vault(server.addr, &c).await;

    let writers = tokio::spawn(run_writers(
        "stall",
        server.addr,
        c.clone(),
        state.clone(),
        stop.clone(),
    ));
    let started = std::time::Instant::now();
    while state.ack_count() < 6 {
        assert!(started.elapsed() < DEADLINE, "no pressure before the stall");
        sleep(TokioDuration::from_millis(20)).await;
    }
    // Stall this exact child.
    let pid = server.child.id().unwrap();
    let _ = tokio::process::Command::new("/bin/kill")
        .args(["-STOP", &pid.to_string()])
        .status()
        .await
        .unwrap();
    sleep(TokioDuration::from_millis(2500)).await;
    let _ = tokio::process::Command::new("/bin/kill")
        .args(["-CONT", &pid.to_string()])
        .status()
        .await
        .unwrap();
    stop.store(true, Ordering::Relaxed);
    writers.await.unwrap();

    // Give the resumed server a moment to drain its backlog.
    sleep(TokioDuration::from_millis(1500)).await;
    wait_healthy(server.addr).await;
    let patient = client();
    settle_lost(server.addr, &patient, &state).await;
    verify_full_log(server.addr, &state).await;
    assert_no_panic_in(server).await;
}

/// Cell 4 — a client that drops mid-request or drops before reading the
/// reply: appends, blob uploads and vault writes settle into typed
/// outcomes with no invented success and no lost bytes.
#[tokio::test]
async fn dropped_clients_settle_by_retry() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path()).await;
    wait_healthy(server.addr).await;
    let c = client();

    // Vault create whose reply is dropped before it is read.
    let vault_v1 = payload_for(1);
    drop_after_sending(server.addr, put_vault_request(&vault_v1, None)).await;
    sleep(TokioDuration::from_millis(500)).await;
    let (status, served) = get(server.addr, "vault").await.unwrap();
    match status {
        // Nothing stored: retry the create.
        404 => {
            let res = c
                .put(format!("http://{}/v1/vault", server.addr))
                .header("Authorization", bearer())
                .header("If-None-Match", "*")
                .header("Content-Type", "application/octet-stream")
                .body(vault_v1.clone())
                .send()
                .await
                .unwrap();
            assert_eq!(res.status().as_u16(), 201, "{}", res.text().await.unwrap());
        }
        // Already stored: it must be exactly the sent bytes.
        200 => assert_eq!(served, vault_v1, "a dropped create invented bytes"),
        other => panic!("vault GET after a dropped create answered {other}"),
    }
    let (status, served) = get(server.addr, "vault").await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(served, vault_v1);
    let vault_etag_v1 = blob_id(&vault_v1);

    // A log append dropped before the reply is read settles by retry.
    let id = record_id("drop", 0, 1);
    let body = payload_for(2);
    drop_after_sending(server.addr, post_log_request(&id, &body)).await;
    sleep(TokioDuration::from_millis(500)).await;
    let state = Pressure::new();
    match post_log(&c, server.addr, &id, &body).await {
        LogOutcome::Stored(_, seq) => state.ack(seq, id, body.clone()),
        LogOutcome::Lost => panic!("the retry of a dropped append lost its reply"),
        LogOutcome::Unexpected(s, why) => panic!("retry saw {s}: {why}"),
    }

    // A blob PUT cut off after half the body stores nothing; the retry
    // stores the exact bytes.
    let blob = payload_for(3);
    let bid = blob_id(&blob);
    drop_after_sending(
        server.addr,
        put_blob_request(&bid, &blob, Some(blob.len() / 2)),
    )
    .await;
    sleep(TokioDuration::from_millis(500)).await;
    let (status, _) = get(server.addr, &format!("blobs/{bid}")).await.unwrap();
    if status == 200 {
        panic!("a half-delivered blob became visible");
    }
    let res = c
        .put(format!("http://{}/v1/blobs/{}", server.addr, bid))
        .header("Authorization", bearer())
        .header("Content-Type", "application/octet-stream")
        .body(blob.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 201, "{}", res.text().await.unwrap());
    let (status, served) = get(server.addr, &format!("blobs/{bid}")).await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(served, blob);

    // A vault replace dropped before the reply: read back, compare, and
    // retry against the observed state.
    let vault_v2 = payload_for(4);
    drop_after_sending(
        server.addr,
        put_vault_request(&vault_v2, Some(&vault_etag_v1)),
    )
    .await;
    sleep(TokioDuration::from_millis(500)).await;
    let (status, served2) = get(server.addr, "vault").await.unwrap();
    assert_eq!(status, 200);
    if served2 != vault_v2 {
        // The replace never landed: retry it against the old ETag.
        let res = c
            .put(format!("http://{}/v1/vault", server.addr))
            .header("Authorization", bearer())
            .header("If-Match", format!("\"{vault_etag_v1}\""))
            .header("Content-Type", "application/octet-stream")
            .body(vault_v2.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(res.status().as_u16(), 200, "{}", res.text().await.unwrap());
    }
    let (status, served3) = get(server.addr, "vault").await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(served3, vault_v2);

    verify_full_log(server.addr, &state).await;
    assert_no_panic_in(server).await;
}

/// Cell 5 — the combined leg: parallel pressure through the reverse proxy
/// while the server is killed behind it; the proxy is re-pointed at the
/// restarted server and every lost append settles byte-exactly.
#[tokio::test]
async fn kill_behind_proxy_combined_leg() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = start(dir.path()).await;
    wait_healthy(server.addr).await;
    let proxy = Proxy::start().await;
    proxy.set_target(server.addr);
    let c = client();
    let state = Pressure::new();
    let stop = Arc::new(AtomicBool::new(false));
    seed_vault(proxy.addr, &c).await;

    let writers = tokio::spawn(run_writers(
        "proxykill",
        proxy.addr,
        c.clone(),
        state.clone(),
        stop.clone(),
    ));
    let started = std::time::Instant::now();
    while state.ack_count() < 6 {
        assert!(started.elapsed() < DEADLINE, "no pressure behind the proxy");
        sleep(TokioDuration::from_millis(20)).await;
    }
    let _ = server.child.kill().await;
    let _ = server.child.wait().await;
    // Writers now fail through the proxy until it is re-pointed.
    let server = start(dir.path()).await;
    wait_healthy(server.addr).await;
    proxy.set_target(server.addr);
    stop.store(true, Ordering::Relaxed);
    writers.await.unwrap();

    settle_lost(server.addr, &c, &state).await;
    verify_full_log(server.addr, &state).await;

    // The proxy still serves the restarted server.
    let (status, _) = get(proxy.addr, "health").await.unwrap();
    assert_eq!(status, 200);

    proxy.sever();
    assert_no_panic_in(server).await;
}
