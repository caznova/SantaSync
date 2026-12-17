//! Review evidence (w4/r-server): stalled authenticated clients wedge the server.
#![forbid(unsafe_code)]

use std::time::Duration;

use ssync_server::{Server, Tokens};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};

const TOKEN: &str = "_review-stall-TestBearer_0123456789_-abcdefghijklmnopqrstuvwxyz";

async fn start() -> (std::net::SocketAddr, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::bind(
        dir.path(),
        "127.0.0.1:0".parse().unwrap(),
        Tokens::new([TOKEN]).unwrap(),
    )
    .await
    .unwrap();
    let addr = server.local_addr().unwrap();
    tokio::spawn(server.serve(std::future::pending()));
    assert_eq!(
        status(addr, "PUT /v1/vault", "If-None-Match: *\r\n", "wrapped").await,
        "HTTP/1.1 201 Created"
    );
    (addr, dir)
}

/// Send headers announcing `len` body bytes, then never send the body.
async fn stall(
    addr: std::net::SocketAddr,
    request_line: &str,
    extra: &str,
    len: usize,
) -> TcpStream {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(
        format!("{request_line} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {TOKEN}\r\n{extra}Expect: 100-continue\r\nContent-Length: {len}\r\n\r\n")
            .as_bytes(),
    )
    .await
    .unwrap();
    // Hyper emits Continue only when the handler starts reading this body.
    let mut interim = [0; b"HTTP/1.1 100 Continue\r\n\r\n".len()];
    timeout(Duration::from_secs(5), s.read_exact(&mut interim))
        .await
        .unwrap()
        .unwrap();
    assert!(interim.eq_ignore_ascii_case(b"HTTP/1.1 100 Continue\r\n\r\n"));
    s.write_all(b"{").await.unwrap(); // one byte (valid JSON prefix), the rest never arrives
    s
}

async fn status(addr: std::net::SocketAddr, request_line: &str, extra: &str, body: &str) -> String {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(
        format!("{request_line} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {TOKEN}\r\nConnection: close\r\n{extra}Content-Length: {}\r\n\r\n{body}", body.len())
            .as_bytes(),
    )
    .await
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    out.lines().next().unwrap_or("").to_owned()
}

/// 8 half-sent log appends (a phone that lost coverage mid-POST) hold all 8 `buffered_writes`
/// permits for as long as the TCP connection stays open; every other append and vault write then
/// hangs with no reply and no timeout.
#[tokio::test]
async fn stalled_log_appends_wedge_all_other_writers() {
    let (addr, _dir) = start().await;
    let mut held = Vec::new();
    for i in 0..8 {
        held.push(
            stall(
                addr,
                "POST /v1/log",
                &format!("X-SSync-Record-Id: {i:032x}\r\n"),
                100,
            )
            .await,
        );
    }
    let r = timeout(
        Duration::from_secs(5),
        status(
            addr,
            "POST /v1/log",
            &format!("X-SSync-Record-Id: {:032x}\r\n", 99),
            "ok",
        ),
    )
    .await;
    assert!(
        r.is_ok(),
        "a healthy 2-byte append got no reply in 5 s while 8 other clients stalled"
    );
    assert_eq!(r.unwrap(), "HTTP/1.1 201 Created");
    drop(held);
}

/// Same for `POST /v1/blobs/missing`: 8 stalled bodies hold all `json_parsers` permits.
#[tokio::test]
async fn stalled_missing_requests_wedge_resume_checks() {
    let (addr, _dir) = start().await;
    let mut held = Vec::new();
    for _ in 0..8 {
        held.push(stall(addr, "POST /v1/blobs/missing", "", 100).await);
    }
    let r = timeout(
        Duration::from_secs(5),
        status(addr, "POST /v1/blobs/missing", "", r#"{"ids":[]}"#),
    )
    .await;
    assert!(
        r.is_ok(),
        "blobs/missing got no reply in 5 s while 8 other clients stalled"
    );
    assert_eq!(r.unwrap(), "HTTP/1.1 200 OK");
    drop(held);
}

fn rss_mib() -> u64 {
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .unwrap();
    String::from_utf8(out.stdout)
        .unwrap()
        .trim()
        .parse::<u64>()
        .unwrap()
        / 1024
}

/// `POST /v1/blobs/missing` has no body-size limit: one authenticated request whose JSON holds a
/// single enormous string is buffered whole into a `String` (and again by serde) before the
/// id check can reject it. PROTOCOL.md bounds this endpoint at 10,000 ids (64 hex chars each,
/// well under 1 MiB); 8 parallel requests are allowed by `json_parsers`.
#[tokio::test]
async fn blobs_missing_buffers_unbounded_json_string() {
    let (addr, _dir) = start().await;
    let before = rss_mib();
    let pre = b"{\"ids\":[\"";
    let total: usize = 300 << 20;
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(
        format!("POST /v1/blobs/missing HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {TOKEN}\r\nContent-Length: {}\r\n\r\n", pre.len() + total)
            .as_bytes(),
    )
    .await
    .unwrap();
    s.write_all(pre).await.unwrap();
    let chunk = vec![b'a'; 1 << 20];
    // The declared oversized request is still 300 MiB. The revised contract
    // only promises to drain the first 16 MiB after sending the 413.
    for _ in 0..15 {
        s.write_all(&chunk).await.unwrap();
    }
    let mut status = [0; b"HTTP/1.1 413".len()];
    timeout(Duration::from_secs(5), s.read_exact(&mut status))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&status, b"HTTP/1.1 413");
    let grown = rss_mib().saturating_sub(before);
    assert!(
        grown < 100,
        "server RSS grew by {grown} MiB for ONE half-finished /blobs/missing request (300 MiB string sent)"
    );
}
