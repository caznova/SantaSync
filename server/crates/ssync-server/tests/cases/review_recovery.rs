use super::*;
use std::fs;

#[tokio::test]
async fn duplicate_put_requires_the_claimed_bytes_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = vec![b'u'; 70 * 1024];
    let id = hash(&bytes);
    let route = format!("blobs/{id}");
    let s = Running::start(dir.path()).await;
    send(s.put(&route).body(bytes.clone()), 201).await;
    s.stop().await;

    let path = dir
        .path()
        .join("blobs")
        .join(&id[..2])
        .join(&id[2..4])
        .join(&id);
    fs::write(path, b"Unspoiled").unwrap();
    let s = Running::start(dir.path()).await;
    let retry = s
        .put(&route)
        .body(bytes.clone())
        .send()
        .await
        .unwrap()
        .status();
    if retry.is_success() {
        let got = send(s.get(&route), 200).await.bytes().await.unwrap();
        assert_eq!(
            got,
            bytes.as_slice(),
            "PUT {retry} acknowledged different bytes"
        );
    }
    s.stop().await;
}
