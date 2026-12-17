use super::*;
use std::{fs, io::Write, os::unix::fs::PermissionsExt};

#[tokio::test]
async fn recover_does_not_require_write_access_to_an_accepted_journal() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    Running::start(root).await.stop().await;
    let path = root.join("journal");
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"torn")
        .unwrap();
    let before = fs::read(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
    ssync_server::recover(root).unwrap();
    assert_eq!(before, fs::read(&path).unwrap());
    assert_eq!(fs::read_dir(root).unwrap().count(), 5);
}

#[tokio::test]
async fn damage_to_stored_etag_is_not_served_even_if_payload_is_intact() {
    use std::os::unix::fs::FileExt;
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    send(
        s.put("vault").header("if-none-match", "*").body("opaque"),
        201,
    )
    .await;
    let path = dir.path().join("journal");
    let f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let off = f.metadata().unwrap().len() - 32 - 6 - 32;
    let mut byte = [0; 1];
    f.read_exact_at(&mut byte, off).unwrap();
    byte[0] ^= 1;
    f.write_all_at(&byte, off).unwrap();
    error(s.get("vault"), 500, "internal").await;
    s.stop().await;
}

#[tokio::test]
async fn refusal_does_not_clean_tmp_and_bad_header_recovery_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    Running::start(root).await.stop().await;
    let tmp = root.join("tmp/.ssync-interrupted");
    fs::write(&tmp, b"keep").unwrap();
    let journal = root.join("journal");
    fs::write(&journal, b"truncated header").unwrap();
    let err = Server::bind(
        root,
        "127.0.0.1:0".parse().unwrap(),
        Tokens::new([TOKEN]).unwrap(),
    )
    .await
    .err()
    .unwrap();
    assert!(format!("{err:#}").contains("journal at offset 0"));
    assert!(
        ssync_server::recover(root)
            .unwrap_err()
            .to_string()
            .contains("offset 0")
    );
    assert_eq!(fs::read(tmp).unwrap(), b"keep");
    assert_eq!(fs::read(journal).unwrap(), b"truncated header");
    assert_eq!(fs::read_dir(root).unwrap().count(), 5);
}
