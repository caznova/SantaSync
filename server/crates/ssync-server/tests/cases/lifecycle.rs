use super::*;
use std::{fs, time::Instant};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

#[tokio::test]
async fn idle_headers_and_blob_body_expire_and_reclaim_tmp() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    let mut header = TcpStream::connect(s.addr).await.unwrap();
    header
        .write_all(b"GET /v1/health HTTP/1.1\r\nHost:")
        .await
        .unwrap();
    let mut body = blob::partial_upload(s.addr, dir.path(), &hash(&vec![7; 1_000_000])).await;
    let before = Instant::now();
    timeout(Duration::from_secs(36), async {
        for socket in [&mut header, &mut body] {
            let mut response = vec![];
            socket.read_to_end(&mut response).await.unwrap();
            assert!(!response.starts_with(b"HTTP/1.1 2"));
        }
    })
    .await
    .unwrap();
    assert!(before.elapsed() >= Duration::from_secs(29));
    assert_eq!(fs::read_dir(dir.path().join("tmp")).unwrap().count(), 0);
    s.stop().await;
}

#[tokio::test]
async fn progressing_headers_still_expire() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    let mut socket = TcpStream::connect(s.addr).await.unwrap();
    socket
        .write_all(b"GET /v1/health HTTP/1.1\r\nHost: ")
        .await
        .unwrap();
    let (mut reader, mut writer) = socket.into_split();
    let drip = async {
        loop {
            tokio::time::sleep(Duration::from_secs(3)).await;
            writer.write_all(b"x").await?;
        }
        #[allow(unreachable_code)]
        Ok::<(), std::io::Error>(())
    };
    let mut response = Vec::new();
    timeout(Duration::from_secs(36), async {
        tokio::select! { _ = drip => (), r = reader.read_to_end(&mut response) => { r.unwrap(); } }
    })
    .await
    .unwrap();
    assert!(!response.starts_with(b"HTTP/1.1 2"));
    s.stop().await;
}

#[tokio::test]
async fn progressing_maximum_blob_upload_has_no_total_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    let bytes = vec![0x37; 16 << 20];
    let route = format!("blobs/{}", hash(&bytes));
    let mut conn = TcpStream::connect(s.addr).await.unwrap();
    conn.write_all(format!("PUT /v1/{route} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {TOKEN}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len()).as_bytes()).await.unwrap();
    let start = Instant::now();
    for (i, part) in bytes.chunks(1 << 20).enumerate() {
        if i != 0 {
            tokio::time::sleep(Duration::from_millis(2200)).await;
        }
        conn.write_all(part).await.unwrap();
    }
    assert!(start.elapsed() > Duration::from_secs(30));
    let mut response = String::new();
    timeout(DEADLINE, conn.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(response.starts_with("HTTP/1.1 201"));
    assert_eq!(send(s.get(&route), 200).await.bytes().await.unwrap(), bytes);
    s.stop().await;
}

#[tokio::test]
async fn shutdown_returns_current_head_and_closes_journal() {
    let dir = tempdata();
    let (mut child, _, addr) =
        process::start(process::command(dir.path()).env("SSYNC_TOKENS", TOKEN)).await;
    create_header(addr).await;
    let c = client();
    send(
        c.post(format!("http://{addr}/v1/log"))
            .header("x-ssync-record-id", "0".repeat(32))
            .bearer_auth(TOKEN)
            .body("record"),
        201,
    )
    .await;
    let req = c
        .get(format!("http://{addr}/v1/log/wait?after=1&timeout_s=60"))
        .bearer_auth(TOKEN);
    let wait = tokio::spawn(json_ok(req, 200));
    wait_for_poll(addr).await;
    assert!(!wait.is_finished());
    process::signal(&child, "-TERM").await;
    timeout(Duration::from_secs(5), async {
        assert_eq!(wait.await.unwrap(), json!({"seq":1}));
        assert!(child.wait().await.unwrap().success());
    })
    .await
    .unwrap();
    assert!(ssync_server::verify(dir.path()));
}

#[tokio::test]
async fn one_safe_diagnostic_per_fault_no_access_log() {
    let dir = tempdata();
    let (child, _, addr) =
        process::start(process::command(dir.path()).env("SSYNC_TOKENS", TOKEN)).await;
    let bytes = "body-must-not-appear";
    let url = format!(
        "http://{addr}/v1/blobs/{}?private-query",
        hash(bytes.as_bytes())
    );
    send(client().get(format!("http://{addr}/v1/health")), 200).await;
    fs::remove_dir(dir.path().join("tmp")).unwrap();
    for _ in 0..2 {
        error(
            client()
                .put(&url)
                .bearer_auth(TOKEN)
                .header("x-ssync-device", "private-device")
                .body(bytes),
            500,
            "internal",
        )
        .await;
    }
    process::signal(&child, "-TERM").await;
    let out = child.wait_with_output().await.unwrap();
    assert!(out.status.success());
    let log = String::from_utf8(out.stderr).unwrap();
    assert_eq!(log.lines().count(), 2);
    for line in log.lines() {
        let (time, rest) = line.strip_prefix("time=").unwrap().split_once(' ').unwrap();
        assert!(time.parse::<f64>().unwrap() > 0.);
        assert!(rest.starts_with("method=PUT path=/v1/blobs/{id} status=500 cause=I/O:"));
        for secret in [bytes, TOKEN, "private-query", "private-device"] {
            assert!(!line.contains(secret));
        }
    }
}

#[tokio::test]
async fn default_startup_leaves_the_documented_data_directory_entries() {
    // Pack storage is an unconditional Phase 3 storage extension.
    let dir = tempfile::tempdir().unwrap();
    Running::start(dir.path()).await.stop().await;
    let mut names: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_str().unwrap().to_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["LOCK", "blobs", "journal", "packs", "tmp"]);
}
