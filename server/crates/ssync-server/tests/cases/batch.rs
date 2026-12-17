//! Frozen client 7c0131c §4/§5 conformance, including bounded wire framing.
use super::*;
const TYPE: &str = "application/vnd.ssync.blob-batch";
fn frame(bytes: &[u8]) -> Vec<u8> {
    let mut v = blake3::hash(bytes).as_bytes().to_vec();
    v.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    v.extend_from_slice(bytes);
    v
}
fn upload(s: &Running, bytes: Vec<u8>) -> RequestBuilder {
    s.post("blobs/batch")
        .header("content-type", TYPE)
        .header("content-length", bytes.len())
        .body(bytes)
}
async fn fetch(s: &Running, ids: &[String]) -> Response {
    send(s.post("blobs/fetch-batch").json(&json!({"ids":ids})), 200).await
}

#[tokio::test]
async fn batch_atomic_validation_duplicates_retry_fetch_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("data");
    let s = Running::start(&root).await;
    let a = b"batch-a";
    let b = b"batch-b";
    let mut good = frame(a);
    good.extend(frame(b));
    good.extend(frame(a));
    let mut bad = good.clone();
    *bad.last_mut().unwrap() ^= 1;
    error(upload(&s, bad), 422, "hash_mismatch").await;
    assert_eq!(json_ok(s.get("stats"), 200).await["blob_count"], 0);
    for tail in [vec![0], vec![0; 35], vec![0; 36]] {
        let mut bad = good.clone();
        bad.extend(tail);
        error(upload(&s, bad), 400, "bad_request").await;
        assert_eq!(json_ok(s.get("stats"), 200).await["blob_count"], 0);
    }
    assert_eq!(
        json_ok(upload(&s, good.clone()), 200).await,
        json!({"created":2,"existing":1,"bytes_stored":14})
    );
    assert_eq!(
        json_ok(upload(&s, good.clone()), 200).await,
        json!({"created":0,"existing":3,"bytes_stored":0})
    );
    let missing = hash(b"absent");
    let ids = vec![hash(b), missing.clone(), hash(a), hash(a)];
    let r = fetch(&s, &ids).await;
    assert_eq!(r.headers()["content-type"], TYPE);
    assert_eq!(r.headers()["x-ssync-batch-returned"], "4");
    assert!(!r.headers().contains_key("x-ssync-batch-truncated"));
    let mut expected = vec![0];
    expected.extend(frame(b));
    expected.push(1);
    expected.extend(hex::decode(missing).unwrap());
    expected.extend([0; 4]);
    for _ in 0..2 {
        expected.push(0);
        expected.extend(frame(a));
    }
    assert_eq!(r.headers()["content-length"], expected.len().to_string());
    assert_eq!(r.bytes().await.unwrap(), expected);
    s.stop().await;
    let s = Running::start(&root).await;
    assert_eq!(json_ok(upload(&s, good), 200).await["existing"], 3);
    s.stop().await;
}

#[tokio::test]
async fn batch_caps_empty_strict_json_and_prefix_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(&dir.path().join("data")).await;
    for route in ["health", "stats"] {
        let v = json_ok(s.get(route), 200).await;
        assert_eq!(v["protocol_revision"], 3);
        assert_eq!(
            v["capabilities"],
            json!([
                "batch_blobs",
                "fetch_batch",
                "blob_16m_framed",
                "packfile",
                "h2"
            ])
        );
    }
    error(upload(&s, vec![]), 400, "bad_request").await;
    error(s.post("blobs/batch").body(frame(b"a")), 400, "bad_request").await;
    error(upload(&s, frame(b"a").repeat(1025)), 413, "too_large").await;
    let mut oversized = vec![0; 32];
    oversized.extend(u32::MAX.to_be_bytes());
    error(upload(&s, oversized), 400, "bad_request").await;
    let mut partial = frame(b"abc");
    partial.pop();
    error(upload(&s, partial), 400, "bad_request").await;
    for body in [
        "",
        "[]",
        "{}",
        "{\"ids\":[],\"extra\":0}",
        "{\"ids\":[],\"ids\":[]}",
        "{\"ids\":[\"A\"]}",
        "[[]]",
    ] {
        error(
            s.post("blobs/fetch-batch")
                .header("content-type", "application/json")
                .header("content-length", body.len())
                .body(body),
            400,
            "bad_request",
        )
        .await;
    }
    error(
        s.post("blobs/fetch-batch")
            .json(&json!({"ids":vec![hash(b"x");257]})),
        413,
        "too_large",
    )
    .await;
    error(
        s.post("blobs/fetch-batch")
            .header("content-type", "application/json")
            .body(vec![b' '; 65537]),
        413,
        "too_large",
    )
    .await;
    let r = fetch(&s, &[]).await;
    assert_eq!(r.headers()["x-ssync-batch-returned"], "0");
    assert_eq!(r.headers()["content-length"], "0");
    assert!(r.bytes().await.unwrap().is_empty());
    let max = vec![7; 16_781_312];
    assert_eq!(json_ok(upload(&s, frame(&max)), 200).await["created"], 1);
    let id = hash(&max);
    let r = fetch(&s, &[id.clone(), id]).await;
    assert_eq!(r.headers()["x-ssync-batch-returned"], "1");
    assert_eq!(r.headers()["x-ssync-batch-truncated"], "true");
    let bytes = r.bytes().await.unwrap();
    assert_eq!(bytes.len(), max.len() + 37);
    assert_eq!(&bytes[37..], max);
    s.stop().await;
}

#[tokio::test]
async fn batch_cancelled_ingress_publishes_nothing_and_releases_upload_slot() {
    use tokio::io::AsyncWriteExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("data");
    let config = dir.path().join("ops.toml");
    std::fs::write(
        &config,
        "[limits]\nuploads_per_credential = 1\nuploads_global = 1\n",
    )
    .unwrap();
    let s = Running::start_ops(
        &root,
        Tokens::new([TOKEN]).unwrap().into(),
        ssync_server::OpsConfig {
            enable_limits: true,
            ops_stats: true,
            ops_config_file: Some(config),
            ..Default::default()
        },
    )
    .await;
    let mut conn = tokio::net::TcpStream::connect(s.addr).await.unwrap();
    let bytes = frame(b"complete but private");
    conn.write_all(format!("POST /v1/blobs/batch HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: {TYPE}\r\nContent-Length: {}\r\n\r\n",bytes.len()+1).as_bytes()).await.unwrap();
    conn.write_all(&bytes).await.unwrap();
    timeout(DEADLINE, async {
        loop {
            if json_ok(s.get("stats"), 200).await["ops"]["active_uploads"] == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    error(upload(&s, frame(b"busy")), 429, "upload_busy").await;
    assert_eq!(json_ok(s.get("stats"), 200).await["blob_count"], 0);
    drop(conn);
    timeout(DEADLINE, async {
        loop {
            if json_ok(s.get("stats"), 200).await["ops"]["active_uploads"] == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(json_ok(upload(&s, bytes), 200).await["created"], 1);
    assert_eq!(std::fs::read_dir(root.join("tmp")).unwrap().count(), 0);
    s.stop().await;
}

#[tokio::test]
async fn batch_auth_and_bounded_fetch_disconnects() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("tokens");
    let ro = "read-only-batch-token-0123456789_abcdefghij";
    std::fs::write(
        &file,
        format!("ssync-named-tokens 1\nrevision 1\nreader ro {ro}\nwriter rw {TOKEN}\n"),
    )
    .unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let s = Running::start_policy(
        &dir.path().join("data"),
        ssync_server::Policy::Named(ssync_server::NamedPolicy::load(&file).unwrap()),
    )
    .await;
    // RO denial precedes content type, length, framing and body reads.
    error(
        s.client
            .post(format!("http://{}/v1/blobs/batch", s.addr))
            .bearer_auth(ro),
        403,
        "forbidden",
    )
    .await;
    error(
        s.client.post(format!("http://{}/v1/blobs/batch", s.addr)),
        401,
        "unauthorized",
    )
    .await;
    let bytes = vec![3; 128 * 1024];
    let id = hash(&bytes);
    send(upload(&s, frame(&bytes)), 200).await;
    let ids = vec![id.clone(); 256];
    let response = send(
        s.client
            .post(format!("http://{}/v1/blobs/fetch-batch", s.addr))
            .bearer_auth(ro)
            .json(&json!({"ids":ids})),
        200,
    )
    .await;
    assert_eq!(response.headers()["x-ssync-batch-returned"], "255");
    assert_eq!(response.headers()["x-ssync-batch-truncated"], "true");
    drop(response); // release the unconsumed bounded stream and pinned inode
    for _ in 0..24 {
        drop(fetch(&s, &ids).await);
    }
    let response = fetch(&s, &[id]).await;
    assert_eq!(response.bytes().await.unwrap().len(), bytes.len() + 37);
    // No scratch response files, and shutdown releases every directory lease.
    assert_eq!(
        std::fs::read_dir(dir.path().join("data/tmp"))
            .unwrap()
            .count(),
        0
    );
    s.stop().await;
}

#[tokio::test]
async fn batch_header_caps_and_length_required_are_pre_body() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(&dir.path().join("data")).await;
    for (route, content_type, length, status) in [
        ("batch", TYPE, Some(64 * 1024 * 1024 + 1), 413),
        ("batch", TYPE, None, 411),
        ("fetch-batch", "application/json", Some(65537), 413),
        ("fetch-batch", "application/json", None, 411),
    ] {
        let mut conn = tokio::net::TcpStream::connect(s.addr).await.unwrap();
        let length = length.map_or(String::new(), |n| format!("Content-Length: {n}\r\n"));
        conn.write_all(format!("POST /v1/blobs/{route} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: {content_type}\r\n{length}Connection: close\r\n\r\n").as_bytes()).await.unwrap();
        let mut reply = [0; 1024];
        let n = timeout(DEADLINE, conn.read(&mut reply))
            .await
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&reply[..n]).starts_with(&format!("HTTP/1.1 {status}")));
    }
    assert_eq!(json_ok(s.get("stats"), 200).await["blob_count"], 0);
    s.stop().await;
}

#[tokio::test]
async fn batch_never_overwrites_damaged_existing_blob() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("data");
    let s = Running::start(&root).await;
    let body = b"immutable";
    let id = hash(body);
    send(upload(&s, frame(body)), 200).await;
    let path = root.join("blobs").join(&id[..2]).join(&id[2..4]).join(&id);
    // Tiny blobs are packed, and the batch path must not repair or overwrite
    // their immutable bytes either.
    let packed = root.join("packs/00000000.pack");
    let mut pack = std::fs::OpenOptions::new()
        .write(true)
        .open(&packed)
        .unwrap();
    use std::io::{Seek, SeekFrom, Write};
    pack.seek(SeekFrom::Start(40)).unwrap();
    pack.write_all(b"corrupted").unwrap();
    pack.sync_all().unwrap();
    drop(pack);
    error(upload(&s, frame(body)), 500, "internal").await;
    assert!(std::fs::read(&path).is_err());
    s.stop().await;
}
