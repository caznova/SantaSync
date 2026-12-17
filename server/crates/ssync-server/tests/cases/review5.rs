use super::*;
use std::{fs, os::unix::fs::PermissionsExt};

#[tokio::test]
async fn failed_repair_keeps_positively_hash_bad_blob_absent() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    let data = vec![b'a'; 70 * 1024];
    let id = hash(&data);
    let route = format!("blobs/{id}");
    send(s.put(&route).body(data.clone()), 201).await;
    let leaf = dir.path().join("blobs").join(&id[..2]).join(&id[2..4]);
    fs::write(leaf.join(&id), b"bad").unwrap();
    let perms = fs::metadata(&leaf).unwrap().permissions();
    fs::set_permissions(&leaf, fs::Permissions::from_mode(0o555)).unwrap();
    let refused = s.put(&route).body(data.clone()).send().await;
    fs::set_permissions(&leaf, perms).unwrap();
    assert_eq!(refused.unwrap().status(), 500);
    let before = s.get(&route).send().await.unwrap().status();
    s.stop().await;
    let s = Running::start(dir.path()).await;
    let after = s.get(&route).send().await.unwrap().status();
    s.stop().await;
    assert_eq!(
        (before.as_u16(), after.as_u16()),
        (404, 404),
        "blob remained published after the server disproved its content hash"
    );
}
