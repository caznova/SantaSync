use super::*;
use ssync_core::{
    CancelToken,
    folder_sync::{Selection, sync_two_way},
};

#[test]
fn two_way_sync_between_two_devices() {
    let f = Fixture::new();
    let v_a = f.open();
    v_a.configure(URL.into(), TOKEN.into(), "device-a".to_string())
        .unwrap();
    v_a.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    let tmp_b = tempfile::tempdir().unwrap();
    let v_b = Vault::open_with_remote(
        tmp_b.path().join("data").to_str().unwrap().into(),
        tmp_b.path().join("cache").to_str().unwrap().into(),
        Box::new(f.remote.clone()),
    )
    .unwrap();
    v_b.configure(URL.into(), TOKEN.into(), "device-b".to_string())
        .unwrap();
    v_b.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();

    f.append(vec![
        dir(1, 0, "sync"),
        file(2, 1, "seed.txt", f.info(b"seed", None)),
    ]);

    let la = tempfile::tempdir().unwrap();
    let lb = tempfile::tempdir().unwrap();
    let sel = Selection::new(&[], &[]).unwrap();
    let cancel = CancelToken::new();
    let remote_dir = text(1);

    // A downloads the seeded file.
    let r = sync_two_way(&v_a, la.path(), &remote_dir, &sel, &cancel).unwrap();
    assert_eq!(r.downloaded_added, 1);
    assert_eq!(std::fs::read(la.path().join("seed.txt")).unwrap(), b"seed");

    // A edits the seed, adds one file, and ignores *.log.
    std::fs::write(la.path().join("seed.txt"), b"seed v2").unwrap();
    std::fs::write(la.path().join("note.txt"), b"note").unwrap();
    std::fs::write(la.path().join("debug.log"), b"ignored").unwrap();
    std::fs::write(la.path().join(".ssyncignore"), b"*.log\n").unwrap();
    let r = sync_two_way(&v_a, la.path(), &remote_dir, &sel, &cancel).unwrap();
    assert_eq!(r.uploaded_edited, 1);
    assert_eq!(r.uploaded_added, 2); // note.txt and .ssyncignore

    // B picks everything up; the ignored file never travels.
    let r = sync_two_way(&v_b, lb.path(), &remote_dir, &sel, &cancel).unwrap();
    assert_eq!(r.downloaded_added, 3);
    assert!(!lb.path().join("debug.log").exists());
    assert_eq!(
        std::fs::read(lb.path().join("seed.txt")).unwrap(),
        b"seed v2"
    );

    // B deletes the seed; it trashes the remote copy and A drops its local one.
    std::fs::remove_file(lb.path().join("seed.txt")).unwrap();
    let r = sync_two_way(&v_b, lb.path(), &remote_dir, &sel, &cancel).unwrap();
    assert_eq!(r.remote_trashed, 1);
    let r = sync_two_way(&v_a, la.path(), &remote_dir, &sel, &cancel).unwrap();
    assert_eq!(r.local_deleted, 1);
    assert!(!la.path().join("seed.txt").exists());

    // Divergent edits of note.txt are preserved as a conflict copy on B.
    std::fs::write(la.path().join("note.txt"), b"from a").unwrap();
    let r = sync_two_way(&v_a, la.path(), &remote_dir, &sel, &cancel).unwrap();
    assert_eq!(r.uploaded_edited, 1);
    std::fs::write(lb.path().join("note.txt"), b"from b").unwrap();
    let r = sync_two_way(&v_b, lb.path(), &remote_dir, &sel, &cancel).unwrap();
    assert_eq!(r.conflicts_preserved, 1);
    let conflict = std::fs::read_dir(lb.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .find(|n| n.starts_with("note (conflict device-b ") && n.ends_with(".txt"))
        .expect("conflict copy exists");
    assert_eq!(std::fs::read(lb.path().join(&conflict)).unwrap(), b"from b");
    // conflict() downloads the remote head as the main name in the same run.
    assert_eq!(
        std::fs::read(lb.path().join("note.txt")).unwrap(),
        b"from a"
    );
}

#[cfg(unix)]
#[test]
fn two_way_sync_refuses_ancestor_symlink_escape() {
    let f = Fixture::new();
    let v = f.open();
    v.configure(URL.into(), TOKEN.into(), "device-a".to_string())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();

    f.append(vec![
        dir(1, 0, "sync"),
        dir(2, 1, "sub"),
        file(3, 2, "secret.txt", f.info(b"inside-vault", None)),
    ]);

    let local = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), local.path().join("sub")).unwrap();

    let sel = Selection::new(&[], &[]).unwrap();
    let err = sync_two_way(&v, local.path(), &text(1), &sel, &CancelToken::new()).unwrap_err();
    assert!(
        matches!(err, ssync_core::SsyncError::Conflict(_)),
        "{err:?}"
    );
    assert!(!outside.path().join("secret.txt").exists());
}
