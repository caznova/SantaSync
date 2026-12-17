use super::*;
use std::{fs, os::unix::fs::PermissionsExt};

#[tokio::test]
async fn missing_leaf_needs_no_mark_and_zero_length_is_absent() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let bytes = vec![b'v'; 70 * 1024];
    let id = hash(&bytes);
    let route = format!("blobs/{id}");
    let leaf = root.join("blobs").join(&id[..2]).join(&id[2..4]);
    let s = Running::start(root).await;
    send(s.put(&route).body(bytes.clone()), 201).await;
    s.stop().await;
    let s = Running::start(root).await;
    fs::remove_dir_all(&leaf).unwrap();
    assert_eq!(
        json_ok(s.post("blobs/missing").json(&json!({"ids":[id,id]})), 200).await,
        json!({"missing":[id,id]})
    );
    s.stop().await;
    assert!(ssync_server::verify(root)); // no file and no separate membership table
    fs::create_dir(&leaf).unwrap();
    fs::write(leaf.join(&id), b"").unwrap();
    let s = Running::start(root).await;
    send(s.get(&route), 404).await;
    s.stop().await;
    assert!(!ssync_server::verify(root)); // zero-length canonical file
    let s = Running::start(root).await;
    send(s.get(&route), 404).await;
    send(s.put(&route).body(bytes.clone()), 200).await;
    s.stop().await;
    let s = Running::start(root).await;
    assert_eq!(
        send(s.get(&route), 200).await.bytes().await.unwrap(),
        bytes.as_slice()
    );
    s.stop().await;
}

#[tokio::test]
async fn destination_is_writable_and_lockless_copy_is_checked_without_writes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    Running::start(root).await.stop().await;
    fs::remove_file(root.join("LOCK")).unwrap();
    assert!(!ssync_server::verify(root));
    assert!(ssync_server::verify_with_options(root, true));
    assert!(!root.join("LOCK").exists());
    fs::File::create_new(root.join("LOCK")).unwrap();
    if !rustix::process::geteuid().is_root() {
        let blobs = root.join("blobs");
        fs::set_permissions(&blobs, fs::Permissions::from_mode(0o555)).unwrap();
        let res = Server::bind(
            root,
            "127.0.0.1:0".parse().unwrap(),
            Tokens::new([TOKEN]).unwrap(),
        )
        .await;
        fs::set_permissions(&blobs, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            format!("{:#}", res.err().expect("announced unwritable blob store")).contains("blobs/")
        );
        assert_eq!(fs::read_dir(blobs).unwrap().count(), 0);
    }
}
