use super::*;
use axum::body::Bytes;
use futures_util::stream;
use std::{fs, io};

fn copy_tree(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let path = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &path)?;
        } else {
            fs::copy(entry.path(), path)?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn stopped_directory_copy_is_a_complete_independent_backup() {
    let root = tempfile::tempdir().unwrap();
    let original = root.path().join("original");
    let restored = root.path().join("restored");
    let blob = format!("blobs/{}", hash(b"photo"));
    let record = "ab".repeat(16);
    let a = Running::start(&original).await;
    send(a.put(&blob).body("photo"), 201).await;
    send(
        a.put("vault").header("if-none-match", "*").body("wrapped"),
        201,
    )
    .await;
    send(
        a.post("log")
            .header("x-ssync-record-id", &record)
            .body("record"),
        201,
    )
    .await;
    let stats = json_ok(a.get("stats"), 200).await;
    let page = send(a.get("log"), 200).await.bytes().await.unwrap();
    a.stop().await;
    copy_tree(&original, &restored).unwrap();
    let a = Running::start(&original).await;
    let b = Running::start(&restored).await;
    assert_eq!(json_ok(b.get("stats"), 200).await, stats);
    assert_eq!(send(b.get("log"), 200).await.bytes().await.unwrap(), page);
    assert_eq!(
        send(b.get("vault"), 200).await.bytes().await.unwrap(),
        "wrapped"
    );
    assert_eq!(
        send(b.get(&blob), 200).await.bytes().await.unwrap(),
        "photo"
    );
    assert_eq!(
        json_ok(
            b.post("log")
                .header("x-ssync-record-id", "aa".repeat(16))
                .body("new record"),
            201
        )
        .await,
        json!({"seq":2})
    );
    assert_eq!(json_ok(a.get("log/head"), 200).await, json!({"seq":1}));
    b.stop().await;
    a.stop().await;
}

fn chunks(data: Bytes, n: usize) -> reqwest::Body {
    reqwest::Body::wrap_stream(stream::iter(
        (0..n).map(move |_| Ok::<_, io::Error>(data.clone())),
    ))
}

#[tokio::test]
async fn append_before_header_is_not_stored() {
    let root = tempfile::tempdir().unwrap();
    let s = Running::start(root.path()).await;
    let record = || {
        s.post("log")
            .header("x-ssync-record-id", "cd".repeat(16))
            .body("record")
    };
    error(record(), 404, "not_found").await;
    assert_eq!(json_ok(s.get("log/head"), 200).await, json!({"seq":0}));
    create_header(s.addr).await;
    assert_eq!(json_ok(record(), 201).await, json!({"seq":1}));
    s.stop().await;
}

#[tokio::test]
async fn transfer_and_content_codings_rejected_without_storage() {
    let root = tempfile::tempdir().unwrap();
    let s = Running::start(root.path()).await;
    let chunk = Bytes::from(vec![0x9e; 64 * 1024]);
    let vault = || s.put("vault").header("if-none-match", "*");
    let log = || s.post("log").header("x-ssync-record-id", "cd".repeat(16));
    for req in [
        vault().body(chunks(chunk.clone(), 17)),
        log().body(chunks(chunk.clone(), 129)),
        vault().body(chunks(chunk.clone(), 1)),
    ] {
        error(req, 411, "length_required").await;
    }
    for req in [vault(), log()] {
        error(
            req.header("Content-Encoding", "gzip").body("x"),
            400,
            "bad_request",
        )
        .await;
    }
    error(log().body("record"), 404, "not_found").await;
    assert_eq!(
        json_ok(s.get("stats"), 200).await["vault_initialized"],
        false
    );
    assert_eq!(json_ok(s.get("log/head"), 200).await, json!({"seq":0}));
    let bytes = vec![0x9e; 1_048_576];
    send(
        vault()
            .header("Content-Encoding", "identity")
            .body(bytes.clone()),
        201,
    )
    .await;
    assert_eq!(
        send(s.get("vault"), 200).await.bytes().await.unwrap(),
        bytes
    );
    error(log().body(chunks(chunk, 1)), 411, "length_required").await;
    assert_eq!(json_ok(log().body("record"), 201).await, json!({"seq":1}));
    s.stop().await;
}
