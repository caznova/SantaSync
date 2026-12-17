use super::*;
use axum::body::Bytes;
use std::sync::Arc;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    process::Command,
    sync::Barrier,
};

async fn rss_kib(pid: u32) -> u64 {
    let out = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .await
        .unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

// Measure the child, not the clients or file cache. All 64 clients send all
// but their final byte before any can finish. Then require 64 successful
// full-size writes, sampling both the receive and the processing phase.
async fn load(log: bool, max_growth_mib: u64) {
    let dir = tempdata();
    let (mut child, _, addr) =
        process::start(process::command(dir.path()).env("SSYNC_TOKENS", TOKEN)).await;
    if log {
        create_header(addr).await;
    }
    let pid = child.id().unwrap();
    let base = rss_kib(pid).await;
    let mut peak = base;
    let route = if log { "log" } else { "blobs/missing" };
    let mut body = if log {
        vec![0x7c; 8 << 20]
    } else {
        // Full-size ID vector as well as a full-size wire body. Present IDs
        // keep the response small so we measure ingestion, not slow readers.
        let id = hash(b"present");
        send(
            client()
                .put(format!("http://{addr}/v1/blobs/{id}"))
                .bearer_auth(TOKEN)
                .body("present"),
            201,
        )
        .await;
        serde_json::to_vec(&json!({"ids":vec![id;10_000]})).unwrap()
    };
    if !log {
        body.resize(1 << 20, b' ');
    }
    let body = Bytes::from(body);
    let barrier = Arc::new(Barrier::new(64));
    let mut jobs = tokio::task::JoinSet::new();
    for id in 0..64u64 {
        let (body, barrier) = (body.clone(), barrier.clone());
        jobs.spawn(async move {
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(format!("POST /v1/{route} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {TOKEN}\r\nX-SSync-Record-Id: {id:032x}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes()).await.unwrap();
            let (last, prefix) = body.split_last().unwrap();
            s.write_all(prefix).await.unwrap();
            barrier.wait().await;
            s.write_all(&[*last]).await.unwrap();
            let mut response = String::new();
            s.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with(if log { "HTTP/1.1 201" } else { "HTTP/1.1 200" }), "{}", response.lines().next().unwrap_or("EOF"));
        });
    }
    timeout(Duration::from_secs(180), async {
        let mut tick = tokio::time::interval(Duration::from_millis(25));
        while !jobs.is_empty() {
            tokio::select! {
                Some(r) = jobs.join_next() => r.unwrap(),
                _ = tick.tick() => peak = peak.max(rss_kib(pid).await),
            }
        }
    })
    .await
    .unwrap();
    eprintln!(
        "{route}: 64 x {} KiB; server RSS baseline={base} KiB peak={peak} KiB",
        body.len() / 1024
    );
    assert!(
        peak - base < max_growth_mib * 1024,
        "server buffered concurrent {route} bodies"
    );
    process::signal(&child, "-TERM").await;
    assert!(child.wait().await.unwrap().success());
}

#[tokio::test]
async fn sixty_four_maximum_records_bounded_rss() {
    load(true, 192).await;
}

#[tokio::test]
async fn sixty_four_maximum_missing_bounded_rss() {
    load(false, 56).await;
}
