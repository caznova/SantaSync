use super::*;
use ssync_core::{LocalState, SsyncError};
use ssync_net::{CallKind, RemoteError};
use std::fs;

#[test]
fn range_reads_fetch_only_covering_chunks_even_at_boundaries_and_eof() {
    let (f, v) = Fixture::configured();
    let bytes: Vec<_> = (0..CS * 3 + 11).map(|i| (i % 251) as u8).collect();
    f.append(vec![file(1, 0, "video", f.info(&bytes, None))]);
    v.sync_now().unwrap();
    for (offset, len, want_gets) in [
        (CS as u64, 3, 1),
        (CS as u64 - 2, 7, 2),
        (CS as u64 * 2, 0, 2),
        (u64::MAX, 42, 2),
        ((CS * 3 + 7) as u64, 100, 3),
        (CS as u64 * 2, CS as u32, 4),
    ] {
        let got = v.read_file(text(1), offset, len).unwrap();
        let start = offset.min(bytes.len() as u64) as usize;
        let end = offset.saturating_add(len as u64).min(bytes.len() as u64) as usize;
        assert_eq!(got, &bytes[start..end]);
        assert_eq!(f.remote.call_count(CallKind::GetBlob), want_gets);
    }
    assert_eq!(v.get_node(text(1)).unwrap().local, LocalState::Full);
    assert_eq!(v.read_file(text(1), 0, 16 << 20).unwrap(), bytes);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 4);
    let dest = f.tmp.path().join("my video");
    v.export_file(text(1), dest.to_str().unwrap().into())
        .unwrap();
    assert_eq!(fs::read(dest).unwrap(), bytes);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 4);
}
#[test]
fn authenticated_range_does_not_excuse_a_bad_content_hash_on_whole_read_or_export() {
    let (f, v) = Fixture::configured();
    let mut info = f.info(b"authenticated chunk", None);
    info.content_hash[0] ^= 1;
    let mut empty = f.info(&[], None);
    empty.content_hash[0] ^= 1;
    f.append(vec![
        file(1, 0, "bad hash", info),
        file(2, 0, "empty", empty),
    ]);
    v.sync_now().unwrap();
    assert_eq!(v.read_file(text(1), 1, 1).unwrap(), b"u");
    assert!(matches!(
        v.read_file(text(1), 0, 99),
        Err(SsyncError::Corrupt(_))
    ));
    assert!(matches!(
        v.read_file(text(2), 0, 0),
        Err(SsyncError::Corrupt(_))
    ));
    let dest = f.tmp.path().join("valuable");
    fs::write(&dest, b"original").unwrap();
    assert!(matches!(
        v.export_file(text(1), dest.to_str().unwrap().into()),
        Err(SsyncError::InvalidArgument(_))
    ));
    assert_eq!(fs::read(&dest).unwrap(), b"original");
    fs::remove_file(&dest).unwrap();
    assert!(matches!(
        v.export_file(text(1), dest.to_str().unwrap().into()),
        Err(SsyncError::Corrupt(_))
    ));
    assert!(!dest.exists());
    v.set_pinned(text(1), true).unwrap();
    let progress = v.pin_download_step(999).unwrap();
    assert_eq!(progress.failed_files, 1);
    assert_eq!(progress.remaining_files, 1);
    assert!(!progress.done);
}
#[test]
fn hash_and_aead_and_length_fail_closed_before_publication() {
    let (f, v) = Fixture::configured();
    let info = f.info(b"1234", None);
    let id = info.chunk_id(0).unwrap();
    let good = f.remote.get_blob(&id).unwrap();
    let mut corrupt = good.clone();
    *corrupt.last_mut().unwrap() ^= 1;
    let mut wrong_tag = info.clone();
    let bad_id = fmt::blob_id(&corrupt);
    f.remote.put_blob(&bad_id, &corrupt).unwrap();
    wrong_tag.chunk_ids = bad_id.to_vec();
    let mut wrong_len = info.clone();
    wrong_len.size = 3;
    f.append(vec![
        file(1, 0, "hash", info),
        file(2, 0, "tag", wrong_tag),
        file(3, 0, "len", wrong_len),
    ]);
    v.sync_now().unwrap();
    f.remote.store_blob_unchecked(id, corrupt);
    for n in [1, 2] {
        assert!(matches!(
            v.read_file(text(n), 0, 1),
            Err(SsyncError::Corrupt(_))
        ));
    }
    assert!(!f.blob_path(bad_id).exists());
    assert!(!f.blob_path(id).exists());
    f.remote.store_blob_unchecked(id, good);
    assert!(matches!(
        v.read_file(text(3), 0, 1),
        Err(SsyncError::Corrupt(_))
    ));
    assert_eq!(v.storage_stats().unwrap().cache_bytes, 0);
    assert_eq!(v.read_file(text(1), 0, 1).unwrap(), b"1");
    // Ciphertext in cache is not trusted just because this process previously verified it.
    fs::write(f.blob_path(id), b"truncated").unwrap();
    assert!(matches!(
        v.read_file(text(1), 0, 1),
        Err(SsyncError::Corrupt(_))
    ));
    assert_eq!(v.get_node(text(1)).unwrap().local, LocalState::None);
    assert_eq!(v.read_file(text(1), 0, 99).unwrap(), b"1234");
}
#[test]
fn mid_read_disconnect_preserves_only_complete_encrypted_blobs_and_retry_reuses_them() {
    let (f, v) = Fixture::configured();
    let plain = vec![8; CS + 20];
    let info = f.info(&plain, None);
    let first = info.chunk_id(0).unwrap();
    let second = info.chunk_id(1).unwrap();
    f.append(vec![file(1, 0, "photo", info)]);
    v.sync_now().unwrap();
    f.remote
        .fail_after(1, 1, RemoteError::Network("connection lost".into()));
    assert!(matches!(
        v.read_file(text(1), 0, (CS + 20) as u32),
        Err(SsyncError::Network(_))
    ));
    assert_eq!(v.get_node(text(1)).unwrap().local, LocalState::Partial);
    assert_eq!(
        v.folder_stats(ROOT_ID.into()).unwrap().local_bytes,
        CS as u64
    );
    assert_eq!(fmt::blob_id(&fs::read(f.blob_path(first)).unwrap()), first);
    assert!(!f.blob_path(second).exists());
    let session = v.export_session_key().unwrap();
    drop(v);
    let v = f.open();
    v.unlock_with_session_key(session).unwrap();
    assert_eq!(v.read_file(text(1), 0, 16 << 20).unwrap(), plain);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 3);
}
#[test]
fn export_refuses_the_index_and_live_blob_store() {
    let (f, v) = Fixture::configured();
    let info = f.info(b"image", None);
    let blob = f.blob_path(info.chunk_id(0).unwrap());
    f.append(vec![file(1, 0, "photo", info)]);
    v.sync_now().unwrap();
    assert_eq!(v.read_file(text(1), 0, 10).unwrap(), b"image");
    let data = f.tmp.path().join("data");
    let cache = f.tmp.path().join("cache");
    for root in [&data, &cache] {
        fs::create_dir_all(root.join("nested/subdir")).unwrap();
        for name in [
            "ordinary",
            "nested/subdir/output",
            "missing/output",
            "writer.db",
            "writer.db-wal",
        ] {
            assert!(matches!(
                v.export_file(text(1), root.join(name).display().to_string()),
                Err(SsyncError::InvalidArgument(_))
            ));
        }
        #[cfg(unix)]
        {
            let link = f.tmp.path().join("via_link");
            std::os::unix::fs::symlink(root.join("nested"), &link).unwrap();
            assert!(matches!(
                v.export_file(text(1), link.join("subdir/out").display().to_string()),
                Err(SsyncError::InvalidArgument(_))
            ));
            fs::remove_file(&link).unwrap();
            // The final parent is ordinary and writable; only the route to it is forbidden.
            let exit = root.join("exit");
            std::os::unix::fs::symlink(f.tmp.path(), &exit).unwrap();
            std::os::unix::fs::symlink(&exit, &link).unwrap();
            for route in [&exit, &link] {
                assert!(matches!(
                    v.export_file(text(1), route.join("out").display().to_string()),
                    Err(SsyncError::InvalidArgument(_))
                ));
                assert!(!f.tmp.path().join("out").exists());
            }
            fs::remove_file(link).unwrap();
            let alias = root
                .with_file_name(root.file_name().unwrap().to_ascii_uppercase())
                .join("nested");
            if alias.is_dir() {
                assert!(matches!(
                    v.export_file(text(1), alias.join("output").display().to_string()),
                    Err(SsyncError::InvalidArgument(_))
                ));
            }
        }
    }
    #[cfg(unix)]
    {
        let link = f.tmp.path().join("dangling");
        std::os::unix::fs::symlink(data.join("not_a_file"), &link).unwrap();
        assert!(matches!(
            v.export_file(text(1), link.display().to_string()),
            Err(SsyncError::InvalidArgument(_))
        ));
        assert!(link.is_symlink());
    }
    for path in [
        data.join("INDEX.SQLITE"),
        data.join("Store.DB"),
        data.join("store.db-wal"),
        data.join("header"),
        blob,
    ] {
        assert!(matches!(
            v.export_file(text(1), path.to_str().unwrap().into()),
            Err(SsyncError::InvalidArgument(_))
        ));
    }
    assert_eq!(v.read_file(text(1), 0, 10).unwrap(), b"image");
}
#[test]
fn reopen_accounts_for_complete_files_without_catalog_rows() {
    let (f, v) = Fixture::configured();
    let info = f.info(b"image", Some(JPEG));
    let content = info.chunk_id(0).unwrap();
    let thumb = info
        .thumb
        .as_ref()
        .unwrap()
        .blob_id
        .as_slice()
        .try_into()
        .unwrap();
    f.append(vec![file(1, 0, "photo", info)]);
    v.sync_now().unwrap();
    let key = v.export_session_key().unwrap();
    drop(v);
    // Post-rename/pre-catalog crash image; no consumer has touched either file.
    for hash in [content, thumb] {
        let path = f.blob_path(hash);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, f.remote.get_blob(&hash).unwrap()).unwrap();
    }
    let v = f.open();
    v.unlock_with_session_key(key).unwrap();
    let stats = v.storage_stats().unwrap();
    assert_eq!(
        (stats.cache_bytes, stats.thumb_bytes),
        (46, JPEG.len() as u64 + 41)
    );
    assert_eq!(v.folder_stats(ROOT_ID.into()).unwrap().local_bytes, 5);
    assert_eq!(v.clear_cache().unwrap(), 46 + stats.thumb_bytes);
    assert!(!f.blob_path(thumb).exists());
    assert_eq!(v.storage_stats().unwrap().thumb_bytes, 0);
}

#[test]
fn thumbnails_are_authenticated_and_retained_separately() {
    let (f, v) = Fixture::configured();
    let info = f.info(b"image", Some(JPEG));
    let bad = f.info(b"other", None);
    let mut forged = bad.clone();
    forged.thumb = info.thumb.clone();
    f.append(vec![
        file(1, 0, "photo", info),
        file(2, 0, "none", bad),
        file(3, 0, "forged", forged),
    ]);
    v.sync_now().unwrap();
    assert_eq!(v.thumbnail(text(2)).unwrap(), None);
    assert_eq!(v.thumbnail(text(1)).unwrap().unwrap(), JPEG);
    assert!(matches!(v.thumbnail(text(3)), Err(SsyncError::Corrupt(_))));
    assert_eq!(v.thumbnail(text(1)).unwrap().unwrap(), JPEG);
    // The forged context cannot evict a digest-valid thumbnail.
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 1);
    assert_eq!(v.clear_cache().unwrap(), JPEG.len() as u64 + 41);
    assert_eq!(v.thumbnail(text(1)).unwrap().unwrap(), JPEG);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 2);
    assert_eq!(
        v.storage_stats().unwrap().thumb_bytes,
        JPEG.len() as u64 + 41
    );
}
