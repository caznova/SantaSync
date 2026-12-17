use super::*;
use std::fs;

#[tokio::test]
async fn restarting_does_not_republish_a_known_bad_blob() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let bytes = vec![b'o'; 70 * 1024];
    let id = hash(&bytes);
    let route = format!("blobs/{id}");
    let file = root.join("blobs").join(&id[..2]).join(&id[2..4]).join(&id);
    let s = Running::start(root).await;
    send(s.put(&route).body(bytes.clone()), 201).await;
    fs::write(&file, b"short").unwrap();
    send(s.req(Method::HEAD, &route), 404).await;
    s.stop().await;
    let s = Running::start(root).await;
    let r = s.get(&route).send().await.unwrap();
    let status = r.status();
    let body = r.bytes().await.unwrap();
    let stats = json_ok(s.get("stats"), 200).await;
    let missing = json_ok(s.post("blobs/missing").json(&json!({"ids":[id]})), 200).await;
    s.stop().await;
    assert_eq!(
        status.as_u16(),
        404,
        "got {body:?} stats={stats} missing={missing}"
    );
}

#[tokio::test]
async fn missing_database_in_a_used_metadata_only_vault_is_not_a_first_start() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let s = Running::start(root).await;
    create_header(s.addr).await;
    let receipt = json_ok(
        s.post("log")
            .header("x-ssync-record-id", "12".repeat(16))
            .body("encrypted directory entry"),
        201,
    )
    .await;
    assert_eq!(receipt["seq"], 1);
    s.stop().await;
    fs::remove_file(root.join("journal")).unwrap();
    let result = Server::bind(
        root,
        "127.0.0.1:0".parse().unwrap(),
        Tokens::new([TOKEN]).unwrap(),
    )
    .await;
    assert!(
        result.is_err(),
        "recreated the log after acknowledging seq 1"
    );
}

// A power cut tears the last sector of an in-flight commit: the contract's
// acceptable torn tail, and the server starts. One more acknowledged append and
// an ordinary crash must not turn that into a refusal: SQLite recovers both.
