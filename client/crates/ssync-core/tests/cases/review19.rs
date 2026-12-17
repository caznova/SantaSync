use super::*;
use ssync_core::{SsyncError, VaultState};

#[test]
fn lone_damaged_header_does_not_prevent_explicit_reconfiguration() {
    let f = Fixture::new();
    let data = f.tmp.path().join("data");
    std::fs::create_dir(&data).unwrap();
    std::fs::write(data.join("header"), vec![b' '; 4097]).unwrap();
    assert!(!data.join("store.db").exists());
    let v = Vault::open_with_remote(
        data.display().to_string(),
        f.tmp.path().join("cache").display().to_string(),
        Box::new(f.remote.clone()),
    )
    .expect("no encrypted store exists to unlock");
    assert_eq!(v.state(), VaultState::NotConfigured);
    v.configure(URL.into(), TOKEN.into(), "device".into())
        .unwrap();
    assert!(!data.join("header").exists());
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    assert_eq!(v.state(), VaultState::Unlocked);
}

#[test]
fn orphan_store_is_not_opened_to_identify_replayable_use_receipts() {
    use std::{fs, os::unix::fs::PermissionsExt};

    let f = Fixture::new();
    let data = f.tmp.path().join("data");
    fs::create_dir(&data).unwrap();
    let store = data.join("store.db");
    let salt = [9; 16];
    fs::write(&store, salt).unwrap();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o000)).unwrap();
    let orphan = data.join(format!(".ssync-uses-{}", hex::encode(salt)));
    fs::write(&orphan, []).unwrap();

    let v = f.open();
    assert_eq!(v.state(), VaultState::NotConfigured);
    assert!(store.exists(), "only explicit configure removes the store");
    assert!(
        !orphan.exists(),
        "no configured pair can replay the receipt"
    );
}

#[test]
fn retired_reader_reports_locked_even_after_cache_root_replacement() {
    let (f, v) = Fixture::configured();
    f.append(vec![file(1, 0, "photo", f.info(b"image", None))]);
    v.sync_now().unwrap();
    let old = v.open_file(text(1)).unwrap();
    v.lock().unwrap();

    // No call is running. Model a cache cleaner that replaced the root, not
    // an external writer racing inside a read or deleting a core lock file.
    let cache = f.tmp.path().join("cache");
    std::fs::rename(&cache, f.tmp.path().join("retired-cache")).unwrap();
    std::fs::create_dir(cache).unwrap();
    assert_eq!(v.clear_cache(), Err(SsyncError::Locked));
    assert!(matches!(v.reset(), Err(SsyncError::Io(_))));
    assert_eq!(
        (old.size(), old.read(0, 1), old.read_next(1)),
        (
            Err(SsyncError::Locked),
            Err(SsyncError::Locked),
            Err(SsyncError::Locked)
        )
    );
}
