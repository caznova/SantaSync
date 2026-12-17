use super::*;
use axum::body::Bytes;
use futures_util::{future::join_all, stream};
use std::{fs, io, os::unix::fs::MetadataExt, time::Duration};
use tokio::{io::AsyncWriteExt, net::TcpStream};

#[tokio::test]
async fn concurrent_and_retried_put_publish_one_immutable_file() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    let data = vec![b'b'; 70 * 1024];
    let id = hash(&data);
    let route = format!("blobs/{id}");
    let results = join_all((0..16).map(|_| s.put(&route).body(data.clone()).send())).await;
    let mut codes: Vec<_> = results
        .into_iter()
        .map(|r| r.unwrap().status().as_u16())
        .collect();
    codes.sort();
    assert_eq!(codes, [vec![200; 15], vec![201]].concat());
    let path = dir
        .path()
        .join("blobs")
        .join(&id[..2])
        .join(&id[2..4])
        .join(&id);
    let inode = fs::metadata(&path).unwrap().ino();
    send(s.put(&route).body(data.clone()), 200).await;
    error(s.put(&route).body("other"), 422, "hash_mismatch").await;
    assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
    assert_eq!(fs::read(&path).unwrap(), data);
    let stats = json_ok(s.get("stats"), 200).await;
    assert_eq!(stats["blob_count"], 1);
    assert_eq!(stats["blob_bytes"], data.len());
    assert_eq!(fs::read_dir(dir.path().join("tmp")).unwrap().count(), 0);
    s.stop().await;
    let s = Running::start(dir.path()).await;
    assert_eq!(
        send(s.get(&route), 200).await.bytes().await.unwrap(),
        data.as_slice()
    );
    send(s.put(&route).body(data.clone()), 200).await;
    s.stop().await;
}

#[tokio::test]
async fn get_head_and_all_range_forms() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    let data = b"0123456789";
    let id = hash(data);
    let route = format!("blobs/{id}");
    send(s.put(&route).body(data.as_slice()), 201).await;
    for (range, start, end, status) in [
        (None, 0, 9, 200),
        (Some("bytes=0-0"), 0, 0, 206),
        (Some("bytes=2-6"), 2, 6, 206),
        (Some("bytes=4-"), 4, 9, 206),
        (Some("bytes=-4"), 6, 9, 206),
        (Some("bytes=-900"), 0, 9, 206),
        (Some("bytes=8-100000000000000000000"), 8, 9, 206),
        (Some("bytes=0-1, 4-5"), 0, 9, 200),
    ] {
        for method in [Method::GET, Method::HEAD] {
            let mut req = s.req(method.clone(), &route);
            if let Some(value) = range {
                req = req.header("range", value);
            }
            let r = send(req, status).await;
            assert_eq!(r.headers()["etag"], format!("\"{id}\""));
            assert_eq!(r.headers()["accept-ranges"], "bytes");
            assert_eq!(r.headers()["content-type"], "application/octet-stream");
            assert_eq!(r.headers()["content-length"], (end - start + 1).to_string());
            if status == 206 {
                assert_eq!(
                    r.headers()["content-range"],
                    format!("bytes {start}-{end}/10")
                );
            } else {
                assert!(!r.headers().contains_key("content-range"));
            }
            assert_eq!(
                r.bytes().await.unwrap(),
                if method == Method::GET {
                    &data[start..=end]
                } else {
                    &[]
                }
            );
        }
    }
    for value in [
        "bytes=10-",
        "bytes=-0",
        "bytes=8-7",
        "bytes=-",
        "bytes=2-x",
        "bytes=1-2-3",
        "bits=1-2",
    ] {
        let r = send(s.get(&route).header("range", value), 416).await;
        assert_eq!(r.headers()["content-range"], "bytes */10");
        assert_eq!(
            r.json::<Value>().await.unwrap()["error"]["code"],
            "range_not_satisfiable"
        );
    }
    s.stop().await;
}

#[tokio::test]
async fn upload_validation_never_publishes_bad_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    let id = hash(b"unseen");
    let route = format!("blobs/{id}");
    let chunked = reqwest::Body::wrap_stream(stream::iter([Ok::<_, io::Error>(
        Bytes::from_static(b"unseen"),
    )]));
    error(s.put(&route).body(chunked), 411, "length_required").await;
    error(s.put(&route).header("content-length", 0), 413, "too_large").await;
    error(s.put(&route).body(vec![0; 16_781_313]), 413, "too_large").await;
    error(s.put(&route).body("different"), 422, "hash_mismatch").await;
    for invalid in [
        id.to_uppercase(),
        "a".repeat(63),
        "a".repeat(65),
        "g".repeat(64),
    ] {
        error(
            s.put(&format!("blobs/{invalid}")).body("a"),
            400,
            "bad_request",
        )
        .await;
    }
    error(s.get(&route), 404, "not_found").await;
    send(s.req(Method::HEAD, &route), 404).await;
    assert_eq!(
        json_ok(s.post("blobs/missing").json(&json!({"ids":[id]})), 200).await,
        json!({"missing":[id]})
    );
    assert_eq!(json_ok(s.get("stats"), 200).await["blob_count"], 0);
    assert_eq!(fs::read_dir(dir.path().join("blobs")).unwrap().count(), 0);
    assert_eq!(fs::read_dir(dir.path().join("tmp")).unwrap().count(), 0);
    s.stop().await;
}

#[tokio::test]
async fn framed_cap_keeps_legacy_blobs_readable_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    let mut cases = Vec::new();
    for length in [16_777_216, 16_777_217, 16_781_312] {
        let data = vec![0x52; length];
        let route = format!("blobs/{}", hash(&data));
        send(s.put(&route).body(data), 201).await;
        cases.push((route, length));
    }
    s.stop().await;
    let s = Running::start(dir.path()).await;
    for (route, length) in cases {
        let data = send(s.get(&route), 200).await.bytes().await.unwrap();
        assert_eq!(data.len(), length);
        assert!(data.iter().all(|&b| b == 0x52));
        send(s.put(&route).body(data), 200).await;
    }
    s.stop().await;
}

#[tokio::test]
async fn missing_filters_in_order_preserves_duplicates_and_bounds_count() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    let (a, b, c) = (hash(b"a"), hash(b"b"), hash(b"c"));
    send(s.put(&format!("blobs/{b}")).body("b"), 201).await;
    for (ids, missing) in [
        (json!([]), json!([])),
        (json!([c, b, a, c, b]), json!([c, a, c])),
        (json!(vec![&b; 10_000]), json!([])),
    ] {
        assert_eq!(
            json_ok(s.post("blobs/missing").json(&json!({"ids":ids})), 200).await,
            json!({"missing":missing})
        );
    }
    error(
        s.post("blobs/missing").json(&json!({"ids":vec![b;10_001]})),
        413,
        "too_large",
    )
    .await;
    for malformed in [
        "garbage",
        "{}",
        "[[]]",
        "{\"ids\":[],\"ids\":[]}",
        "{\"ids\":[\"bad\"]}",
        "{\"ids\":[]}x",
    ] {
        error(s.post("blobs/missing").body(malformed), 400, "bad_request").await;
    }
    s.stop().await;
}

pub(super) async fn partial_upload(addr: SocketAddr, dir: &Path, id: &str) -> TcpStream {
    let mut socket = TcpStream::connect(addr).await.unwrap();
    socket.write_all(format!("PUT /v1/blobs/{id} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Length: 1000000\r\n\r\n").as_bytes()).await.unwrap();
    socket.write_all(&[7; 4096]).await.unwrap();
    timeout(DEADLINE, async {
        loop {
            if fs::read_dir(dir.join("tmp"))
                .unwrap()
                .any(|entry| entry.unwrap().metadata().is_ok_and(|m| m.len() >= 4096))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    socket
}

#[tokio::test]
async fn disconnect_never_exposes_partial_upload_and_restart_reclaims_tmp() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    let id = hash(&vec![7; 1_000_000]);
    let route = format!("blobs/{id}");
    let socket = partial_upload(s.addr, dir.path(), &id).await;
    error(s.get(&route), 404, "not_found").await;
    send(s.req(Method::HEAD, &route), 404).await;
    assert_eq!(
        json_ok(s.post("blobs/missing").json(&json!({"ids":[id]})), 200).await["missing"],
        json!([id])
    );
    drop(socket);
    s.stop().await;
    // Include a leftover entry as would be present after a crash.
    fs::write(
        dir.path().join("tmp").join(".ssync-interrupted"),
        b"discardable",
    )
    .unwrap();
    let s = Running::start(dir.path()).await;
    assert_eq!(fs::read_dir(dir.path().join("tmp")).unwrap().count(), 0);
    assert_eq!(json_ok(s.get("stats"), 200).await["blob_count"], 0);
    error(s.get(&route), 404, "not_found").await;
    s.stop().await;
}

#[tokio::test]
async fn io_fault_returns_json_internal_without_acknowledging_upload() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    let tmp = dir.path().join("tmp");
    fs::remove_dir(&tmp).unwrap();
    let route = format!("blobs/{}", hash(b"data"));
    error(s.put(&route).body("data"), 500, "internal").await;
    error(s.get(&route), 404, "not_found").await;
    fs::create_dir(&tmp).unwrap();
    send(s.put(&route).body("data"), 201).await;
    s.stop().await;
}
