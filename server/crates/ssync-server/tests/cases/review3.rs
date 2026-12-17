use super::*;
use std::fs;

async fn must_refuse(root: &Path, why: &str) {
    if let Ok(server) = Server::bind(
        root,
        "127.0.0.1:0".parse().unwrap(),
        Tokens::new([TOKEN]).unwrap(),
    )
    .await
    {
        server.serve(async {}).await.unwrap();
        panic!("started on {why}");
    }
}

#[tokio::test]
async fn startup_must_not_recreate_a_lost_blob_tree_in_an_initialized_vault() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("data");
    let s = Running::start(&root).await;
    create_header(s.addr).await;
    send(s.put(&format!("blobs/{}", hash(b"abc"))).body("abc"), 201).await;
    s.stop().await;
    fs::rename(root.join("blobs"), dir.path().join("not-in-restore")).unwrap();
    assert!(!ssync_server::verify(&root));
    must_refuse(&root, "a partial restore missing the entire blob tree").await;
    assert!(!root.join("blobs").exists());
}

#[tokio::test]
async fn put_must_repair_a_blob_file_that_vanished_while_serving() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    let data = vec![b'a'; 70 * 1024];
    let id = hash(&data);
    let route = format!("blobs/{id}");
    send(s.put(&route).body(data.clone()), 201).await;
    fs::remove_file(
        dir.path()
            .join("blobs")
            .join(&id[..2])
            .join(&id[2..4])
            .join(&id),
    )
    .unwrap();
    // The resume check itself must notice the loss, without a preceding GET.
    let missing = json_ok(
        s.post("blobs/missing")
            .body(format!(r#"{{"ids":["{id}"]}}"#)),
        200,
    )
    .await;
    assert_eq!(missing, json!({"missing":[id]}));
    // Re-uploading the verified bytes must restore the blob, as for a truncated file.
    let status = s
        .put(&route)
        .body(data.clone())
        .send()
        .await
        .unwrap()
        .status();
    assert!(
        status.is_success(),
        "re-upload of the exact bytes got {status}"
    );
    assert_eq!(
        send(s.get(&route), 200).await.bytes().await.unwrap(),
        data.as_slice()
    );
    s.stop().await;
}
