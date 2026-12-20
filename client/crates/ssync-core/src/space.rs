use crate::{Result, SsyncError};
use std::{
    path::Path,
    sync::{Mutex, MutexGuard},
};

pub(super) struct Budget {
    pub reserve: u64,
    in_flight: u64,
    available: fn(&Path) -> Result<u64>,
}
impl Default for Budget {
    fn default() -> Self {
        Self {
            reserve: 0,
            in_flight: 0,
            available: free_bytes,
        }
    }
}
#[cfg(unix)]
fn free_bytes(cache: &Path) -> Result<u64> {
    let s = rustix::fs::statvfs(cache).map_err(std::io::Error::from)?;
    Ok(s.f_bavail.saturating_mul(s.f_frsize))
}
#[cfg(windows)]
fn free_bytes(cache: &Path) -> Result<u64> {
    Ok(ssync_win32::free_bytes(cache)?)
}
#[cfg(not(any(unix, windows)))]
fn free_bytes(_: &Path) -> Result<u64> {
    Err(SsyncError::Io("unsupported cache filesystem".into()))
}
fn lock(b: &Mutex<Budget>) -> MutexGuard<'_, Budget> {
    b.lock().unwrap_or_else(|e| e.into_inner())
}
pub(super) fn reset_reserve(b: &Mutex<Budget>) {
    // In-flight calls retain their claims until they unwind, even across lock.
    lock(b).reserve = 0;
}
pub(super) struct Claim<'a>(&'a Mutex<Budget>, u64);
impl Drop for Claim<'_> {
    fn drop(&mut self) {
        lock(self.0).in_flight -= self.1;
    }
}
impl<'a> Claim<'a> {
    pub fn acquire(shared: &'a Mutex<Budget>, cache: &Path, bytes: u64) -> Result<Self> {
        let mut b = lock(shared);
        let required = b
            .in_flight
            .checked_add(bytes)
            .and_then(|n| n.checked_add(b.reserve))
            .ok_or(SsyncError::NoSpace)?;
        if (b.available)(cache)? < required {
            return Err(SsyncError::NoSpace);
        }
        b.in_flight += bytes;
        Ok(Self(shared, bytes))
    }

    pub fn resize(&mut self, cache: &Path, bytes: u64) -> Result<()> {
        let mut b = lock(self.0);
        let in_flight = (b.in_flight - self.1)
            .checked_add(bytes)
            .ok_or(SsyncError::NoSpace)?;
        if bytes > self.1
            && (b.available)(cache)?
                < in_flight
                    .checked_add(b.reserve)
                    .ok_or(SsyncError::NoSpace)?
        {
            return Err(SsyncError::NoSpace);
        }
        b.in_flight = in_flight;
        self.1 = bytes;
        Ok(())
    }
}
/// Bytes a new claim may reserve without touching the reserve. A later
/// `Claim::acquire` still decides under the lock; this only sizes a window.
pub(super) fn headroom(shared: &Mutex<Budget>, cache: &Path) -> Result<u64> {
    let b = lock(shared);
    Ok((b.available)(cache)?.saturating_sub(b.in_flight.saturating_add(b.reserve)))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unknown_thumbnail_reserves_full_envelope_after_each_unlock() {
        use ssync_format::{
            self as fmt, FileKey, LogRecord, Op, PutNode, VaultHeader,
            record::{FileInfo, Thumb},
        };
        use ssync_net::{MemoryRemote, Remote};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().display().to_string();
        let remote = MemoryRemote::new();
        let (h, mk, rk) = VaultHeader::create("pw").unwrap();
        remote.create_vault(&h.to_json().unwrap()).unwrap();
        let v =
            crate::Vault::open_with_remote(path.clone(), path, Box::new(remote.clone())).unwrap();
        v.configure("memory".into(), "token".into(), "d".into())
            .unwrap();
        v.unlock_with_recovery_key(rk.to_text().to_string())
            .unwrap();
        let key = FileKey::generate().unwrap();
        let blob = fmt::seal_thumb(&key, b"t").unwrap();
        let id = fmt::blob_id(&blob);
        remote.put_blob(&id, &blob).unwrap();
        let rid = fmt::random_id().unwrap();
        let rec = LogRecord {
            device_id: rid.to_vec(),
            device_counter: 1,
            ops: vec![Op::put(PutNode {
                id: rid.to_vec(),
                parent_id: vec![0; 16],
                kind: 2,
                name: "image".into(),
                file: Some(FileInfo {
                    format_version: 0,
                    key_slots: Vec::new(),
                    chunk_key_slots: Vec::new(),
                    size: 0,
                    chunk_size: 65536,
                    chunk_ids: vec![],
                    content_hash: fmt::content_hash(b"").to_vec(),
                    file_key: key.as_bytes().to_vec(),
                    media: None,
                    thumb: Some(Thumb {
                        blob_id: id.to_vec(),
                        width: 1,
                        height: 1,
                    }),
                 chunk_lengths: Vec::new() }),
                ..Default::default()
            })],
            ..Default::default()
        };
        remote
            .append_log(
                &rid,
                &fmt::seal_record(&mk.log_key(), h.vault_id(), &rid, &rec).unwrap(),
                None,
            )
            .unwrap();
        v.sync_now().unwrap();
        lock(&v.space).available = |_| Ok(crate::focus::THUMB_STORED);
        v.set_space_reserve(1).unwrap();
        assert_eq!(v.thumbnail(hex::encode(rid)), Err(SsyncError::NoSpace));
        v.lock().unwrap();
        v.unlock_with_session_key(mk.as_bytes().to_vec()).unwrap();
        assert_eq!(lock(&v.space).reserve, 0);
        assert_eq!(v.thumbnail(hex::encode(rid)).unwrap(), Some(b"t".to_vec()));
    }
    #[test]
    fn overlapping_claims_cannot_spend_the_same_free_bytes() {
        let b = Mutex::new(Budget {
            reserve: 20,
            in_flight: 0,
            available: |_| Ok(100),
        });
        let p = Path::new("cache");
        let first = Claim::acquire(&b, p, 60).unwrap();
        assert!(matches!(
            Claim::acquire(&b, p, 21),
            Err(SsyncError::NoSpace)
        ));
        drop(Claim::acquire(&b, p, 20).unwrap());
        drop(first);
        assert!(Claim::acquire(&b, p, 80).is_ok());
    }

    mod constrained_thumbnails {
        use super::*;
        use ssync_format::{
            self as fmt, FileKey, Id, LogRecord, Op, PutNode, VaultHeader,
            record::{FileInfo, Thumb},
        };
        use ssync_net::{MemoryRemote, Remote};
        use std::{collections::HashMap, fs, path::PathBuf, sync::LazyLock};

        static TEST_CAPACITIES: LazyLock<Mutex<HashMap<PathBuf, u64>>> =
            LazyLock::new(|| Mutex::new(HashMap::new()));

        fn cache_blob_files(cache: &Path) -> Vec<(PathBuf, u64)> {
            let mut out = Vec::new();
            let blobs = cache.join("blobs");
            let Ok(shards) = fs::read_dir(&blobs) else {
                return out;
            };
            for shard in shards.flatten() {
                if !shard.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    continue;
                }
                if let Ok(entries) = fs::read_dir(shard.path()) {
                    for entry in entries.flatten() {
                        if let Ok(meta) = entry.metadata()
                            && meta.is_file()
                        {
                            out.push((entry.path(), meta.len()));
                        }
                    }
                }
            }
            out
        }

        fn capped_available(cache: &Path) -> Result<u64> {
            let cap = *TEST_CAPACITIES
                .lock()
                .unwrap()
                .get(cache)
                .expect("test capacity registered");
            let used: u64 = cache_blob_files(cache)
                .into_iter()
                .map(|(_, len)| len)
                .sum();
            Ok(cap.saturating_sub(used))
        }

        struct CapGuard(PathBuf);
        impl CapGuard {
            fn new(cache: PathBuf, cap: u64) -> Self {
                TEST_CAPACITIES.lock().unwrap().insert(cache.clone(), cap);
                Self(cache)
            }
            fn set(&self, cap: u64) {
                TEST_CAPACITIES.lock().unwrap().insert(self.0.clone(), cap);
            }
        }
        impl Drop for CapGuard {
            fn drop(&mut self) {
                TEST_CAPACITIES.lock().unwrap().remove(&self.0);
            }
        }

        fn assert_no_corrupt_cache_entries(cache: &Path) {
            for (path, len) in cache_blob_files(cache) {
                let name = path.file_name().unwrap().to_str().unwrap();
                assert_eq!(
                    name.len(),
                    64,
                    "unexpected non-blob entry in cache: {path:?}"
                );
                assert!(
                    len <= crate::focus::THUMB_STORED,
                    "oversize entry cached on disk: {path:?} ({len} bytes)"
                );
                let expected: [u8; 32] = hex::decode(name).unwrap().try_into().unwrap();
                let bytes = fs::read(&path).unwrap();
                fmt::verify_blob_id(&bytes, &expected).expect("cached blob matches digest");
            }
        }

        fn file_op(
            node_id: Id,
            name: &str,
            remote: &MemoryRemote,
            thumb_plain: &[u8],
            raw_override: Option<Vec<u8>>,
        ) -> (Op, u64) {
            let key = FileKey::generate().unwrap();
            let blob = raw_override.unwrap_or_else(|| fmt::seal_thumb(&key, thumb_plain).unwrap());
            let stored_len = blob.len() as u64;
            let blob_id = fmt::blob_id(&blob);
            remote.put_blob(&blob_id, &blob).unwrap();
            let op = Op::put(PutNode {
                id: node_id.to_vec(),
                parent_id: vec![0; 16],
                kind: 2,
                name: name.into(),
                file: Some(FileInfo {
                    format_version: 0,
                    key_slots: Vec::new(),
                    chunk_key_slots: Vec::new(),
                    size: 0,
                    chunk_size: 65536,
                    chunk_ids: vec![],
                    content_hash: fmt::content_hash(b"").to_vec(),
                    file_key: key.as_bytes().to_vec(),
                    media: None,
                    thumb: Some(Thumb {
                        blob_id: blob_id.to_vec(),
                        width: 1,
                        height: 1,
                    }),
                 chunk_lengths: Vec::new() }),
                ..Default::default()
            });
            (op, stored_len)
        }

        fn setup_vault() -> (
            tempfile::TempDir,
            PathBuf,
            MemoryRemote,
            crate::Vault,
            VaultHeader,
            fmt::MasterKey,
        ) {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().display().to_string();
            let canon = fs::canonicalize(tmp.path()).unwrap();
            let remote = MemoryRemote::new();
            let (h, mk, rk) = VaultHeader::create("pw").unwrap();
            remote.create_vault(&h.to_json().unwrap()).unwrap();
            let v = crate::Vault::open_with_remote(path.clone(), path, Box::new(remote.clone()))
                .unwrap();
            v.configure("memory".into(), "token".into(), "d".into())
                .unwrap();
            v.unlock_with_recovery_key(rk.to_text().to_string())
                .unwrap();
            (tmp, canon, remote, v, h, mk)
        }

        fn append_ops(remote: &MemoryRemote, h: &VaultHeader, mk: &fmt::MasterKey, ops: Vec<Op>) {
            let rid = fmt::random_id().unwrap();
            let rec = LogRecord {
                device_id: rid.to_vec(),
                device_counter: 1,
                ops,
                ..Default::default()
            };
            remote
                .append_log(
                    &rid,
                    &fmt::seal_record(&mk.log_key(), h.vault_id(), &rid, &rec).unwrap(),
                    None,
                )
                .unwrap();
        }

        #[test]
        fn mixed_fit_and_large_thumbnail_batch_refuses_atomically_then_contracts_and_progresses() {
            let (_tmp, cache, remote, v, h, mk) = setup_vault();
            let small_plain = vec![0x11; 1024];
            let large_plain = vec![0x22; 700 * 1024];

            let ids: Vec<Id> = (1u8..=6).map(|n| [n; 16]).collect();
            let (op_w1, small_stored) = file_op(ids[0], "w1", &remote, &small_plain, None);
            let (op_w2, _) = file_op(ids[1], "w2", &remote, &small_plain, None);
            let (op_s1, _) = file_op(ids[2], "s1", &remote, &small_plain, None);
            let (op_l1, large_stored) = file_op(ids[3], "l1", &remote, &large_plain, None);
            let (op_l2, _) = file_op(ids[4], "l2", &remote, &large_plain, None);
            let (op_s2, _) = file_op(ids[5], "s2", &remote, &small_plain, None);
            append_ops(
                &remote,
                &h,
                &mk,
                vec![op_w1, op_w2, op_s1, op_l1, op_l2, op_s2],
            );
            v.sync_now().unwrap();

            // Warm up fetch_batch=Some(true) and thumb_seen=small_stored with plenty of space.
            let cap = CapGuard::new(cache.clone(), 16 << 20);
            lock(&v.space).available = capped_available;
            let owner = v.begin_focus().unwrap();
            v.replace_focus(
                owner.clone(),
                1,
                Some(fmt::ROOT_ID),
                vec![hex::encode(ids[0]), hex::encode(ids[1])],
            )
            .unwrap();
            let warm = v.thumbnail_step_budgeted(owner.clone(), 16 << 20).unwrap();
            assert_eq!(warm.len(), 2);
            assert!(
                warm.iter()
                    .all(|r| r.bytes.as_deref() == Some(small_plain.as_slice()) && !r.failed)
            );
            assert_eq!(v.unlocked().unwrap().focus.fetch_batch, Some(true));
            assert_eq!(v.unlocked().unwrap().focus.thumb_seen, small_stored);

            let warm_bytes = v.storage_stats().unwrap().thumb_bytes;
            assert_eq!(warm_bytes, 2 * small_stored);

            // Constrain headroom to THUMB_STORED + 200 KiB (~1.25 MiB): fits any single thumbnail
            // (including full-envelope claim), but NOT the 4-item mixed batch (~1.4 MiB actual).
            let headroom = crate::focus::THUMB_STORED + 200 * 1024;
            cap.set(warm_bytes + headroom);

            v.replace_focus(
                owner.clone(),
                2,
                Some(fmt::ROOT_ID),
                vec![
                    hex::encode(ids[2]), // small_1
                    hex::encode(ids[3]), // large_1
                    hex::encode(ids[4]), // large_2
                    hex::encode(ids[5]), // small_2
                ],
            )
            .unwrap();

            // Call 1: batch overshoots constrained headroom -> atomic NoSpace at blobs.rs:1042.
            assert_eq!(
                v.thumbnail_step_budgeted(owner.clone(), 16 << 20),
                Err(SsyncError::NoSpace)
            );
            assert_eq!(v.storage_stats().unwrap().thumb_bytes, warm_bytes);
            assert_no_corrupt_cache_entries(&cache);
            // Observing largest_thumb before resize lets the next window contract.
            assert_eq!(v.unlocked().unwrap().focus.thumb_seen, large_stored);

            // Call 2 (no eviction needed): window contracts to 1 at blobs.rs:1127-1138 and
            // immediately progresses on small_1.
            let step2 = v.thumbnail_step_budgeted(owner.clone(), 16 << 20).unwrap();
            assert_eq!(step2.len(), 1);
            assert_eq!(step2[0].id, hex::encode(ids[2]));
            assert_eq!(step2[0].bytes.as_deref(), Some(small_plain.as_slice()));
            assert!(!step2[0].failed);
            assert_no_corrupt_cache_entries(&cache);

            // Call 3: large_1 also fits above the reserve.
            let step3 = v.thumbnail_step_budgeted(owner.clone(), 16 << 20).unwrap();
            assert_eq!(step3.len(), 1);
            assert_eq!(step3[0].id, hex::encode(ids[3]));
            assert_eq!(step3[0].bytes.as_deref(), Some(large_plain.as_slice()));
            assert!(!step3[0].failed);

            // Call 4: remaining headroom (~550 KiB) < THUMB_STORED -> documented NoSpace refusal.
            assert_eq!(
                v.thumbnail_step_budgeted(owner.clone(), 16 << 20),
                Err(SsyncError::NoSpace)
            );
            assert_no_corrupt_cache_entries(&cache);

            // Host evicts cache per documented low-space protocol, then retries to drain large_2 & small_2.
            assert!(v.evict_cache(large_stored).unwrap() >= large_stored);
            let step5 = v.thumbnail_step_budgeted(owner.clone(), 16 << 20).unwrap();
            assert_eq!(step5.len(), 1);
            assert_eq!(step5[0].id, hex::encode(ids[4]));
            assert_eq!(step5[0].bytes.as_deref(), Some(large_plain.as_slice()));

            assert!(v.evict_cache(large_stored).unwrap() >= large_stored);
            let step6 = v.thumbnail_step_budgeted(owner.clone(), 16 << 20).unwrap();
            assert_eq!(step6.len(), 1);
            assert_eq!(step6[0].id, hex::encode(ids[5]));
            assert_eq!(step6[0].bytes.as_deref(), Some(small_plain.as_slice()));

            assert!(
                v.thumbnail_step_budgeted(owner, 16 << 20)
                    .unwrap()
                    .is_empty()
            );
            assert_no_corrupt_cache_entries(&cache);
        }

        #[test]
        fn constrained_headroom_below_envelope_refuses_single_thumbnail_until_space_freed() {
            let (_tmp, cache, remote, v, h, mk) = setup_vault();
            let small_plain = vec![0x33; 1024];
            let large_plain = vec![0x44; 700 * 1024];

            let ids: Vec<Id> = (11u8..=16).map(|n| [n; 16]).collect();
            let (op_w1, small_stored) = file_op(ids[0], "w1", &remote, &small_plain, None);
            let (op_w2, _) = file_op(ids[1], "w2", &remote, &small_plain, None);
            let (op_s1, _) = file_op(ids[2], "s1", &remote, &small_plain, None);
            let (op_s2, _) = file_op(ids[3], "s2", &remote, &small_plain, None);
            let (op_l1, large_stored) = file_op(ids[4], "l1", &remote, &large_plain, None);
            let (op_s3, _) = file_op(ids[5], "s3", &remote, &small_plain, None);
            append_ops(
                &remote,
                &h,
                &mk,
                vec![op_w1, op_w2, op_s1, op_s2, op_l1, op_s3],
            );
            v.sync_now().unwrap();

            let cap = CapGuard::new(cache.clone(), 16 << 20);
            lock(&v.space).available = capped_available;
            let owner = v.begin_focus().unwrap();
            v.replace_focus(
                owner.clone(),
                1,
                Some(fmt::ROOT_ID),
                vec![hex::encode(ids[0]), hex::encode(ids[1])],
            )
            .unwrap();
            assert_eq!(
                v.thumbnail_step_budgeted(owner.clone(), 16 << 20)
                    .unwrap()
                    .len(),
                2
            );
            let warm_bytes = v.storage_stats().unwrap().thumb_bytes;
            assert_eq!(warm_bytes, 2 * small_stored);

            // Headroom of 400 KiB is below both large_stored (700 KiB) and THUMB_STORED (1 MiB + 41 B).
            cap.set(warm_bytes + 400 * 1024);
            v.replace_focus(
                owner.clone(),
                2,
                Some(fmt::ROOT_ID),
                vec![
                    hex::encode(ids[2]), // small_1
                    hex::encode(ids[3]), // small_2
                    hex::encode(ids[4]), // large_1
                    hex::encode(ids[5]), // small_3
                ],
            )
            .unwrap();

            // Call 1: batch overshoots 400 KiB headroom -> atomic NoSpace at blobs.rs:1042.
            assert_eq!(
                v.thumbnail_step_budgeted(owner.clone(), 16 << 20),
                Err(SsyncError::NoSpace)
            );
            assert_eq!(v.storage_stats().unwrap().thumb_bytes, warm_bytes);
            assert_eq!(v.unlocked().unwrap().focus.thumb_seen, large_stored);

            // Call 2: window contracts to 1, and singleton fallback reserves THUMB_STORED per
            // documented reserve policy -> NoSpace while headroom stays below THUMB_STORED.
            assert_eq!(
                v.thumbnail_step_budgeted(owner.clone(), 16 << 20),
                Err(SsyncError::NoSpace)
            );
            assert_eq!(v.storage_stats().unwrap().thumb_bytes, warm_bytes);
            assert_no_corrupt_cache_entries(&cache);

            // Once headroom is restored above THUMB_STORED, all previews drain cleanly.
            cap.set(warm_bytes + crate::focus::THUMB_STORED + large_stored + 4 * small_stored);
            let mut drained = Vec::new();
            loop {
                let step = v.thumbnail_step_budgeted(owner.clone(), 16 << 20).unwrap();
                if step.is_empty() {
                    break;
                }
                drained.extend(step);
            }
            assert_eq!(drained.len(), 4);
            assert_eq!(drained[0].bytes.as_deref(), Some(small_plain.as_slice()));
            assert_eq!(drained[1].bytes.as_deref(), Some(small_plain.as_slice()));
            assert_eq!(drained[2].bytes.as_deref(), Some(large_plain.as_slice()));
            assert_eq!(drained[3].bytes.as_deref(), Some(small_plain.as_slice()));
            assert_no_corrupt_cache_entries(&cache);
        }

        #[test]
        fn protocol_oversize_batch_item_under_constrained_headroom_leaves_no_corrupt_entry_and_serves_small_previews()
         {
            let (_tmp, cache, remote, v, h, mk) = setup_vault();
            let small_plain = vec![0x55; 1024];
            let oversize_raw = vec![0xAB; (crate::focus::THUMB_STORED as usize) + 1024];

            let ids: Vec<Id> = (21u8..=26).map(|n| [n; 16]).collect();
            let (op_w1, small_stored) = file_op(ids[0], "w1", &remote, &small_plain, None);
            let (op_w2, _) = file_op(ids[1], "w2", &remote, &small_plain, None);
            let (op_bad, _) = file_op(ids[2], "bad", &remote, &[], Some(oversize_raw));
            let (op_s1, _) = file_op(ids[3], "s1", &remote, &small_plain, None);
            let (op_s2, _) = file_op(ids[4], "s2", &remote, &small_plain, None);
            let (op_s3, _) = file_op(ids[5], "s3", &remote, &small_plain, None);
            append_ops(
                &remote,
                &h,
                &mk,
                vec![op_w1, op_w2, op_bad, op_s1, op_s2, op_s3],
            );
            v.sync_now().unwrap();

            let cap = CapGuard::new(cache.clone(), 16 << 20);
            lock(&v.space).available = capped_available;
            let owner = v.begin_focus().unwrap();
            v.replace_focus(
                owner.clone(),
                1,
                Some(fmt::ROOT_ID),
                vec![hex::encode(ids[0]), hex::encode(ids[1])],
            )
            .unwrap();
            assert_eq!(
                v.thumbnail_step_budgeted(owner.clone(), 16 << 20)
                    .unwrap()
                    .len(),
                2
            );
            let warm_bytes = v.storage_stats().unwrap().thumb_bytes;

            // Constrained headroom: THUMB_STORED + 64 KiB.
            cap.set(warm_bytes + crate::focus::THUMB_STORED + 64 * 1024);
            v.replace_focus(
                owner.clone(),
                2,
                Some(fmt::ROOT_ID),
                vec![
                    hex::encode(ids[2]), // protocol-oversize (> THUMB_STORED)
                    hex::encode(ids[3]), // small_1
                    hex::encode(ids[4]), // small_2
                    hex::encode(ids[5]), // small_3
                ],
            )
            .unwrap();

            let step = v.thumbnail_step_budgeted(owner.clone(), 16 << 20).unwrap();
            assert_eq!(step.len(), 4);
            assert_eq!(step[0].id, hex::encode(ids[2]));
            assert_eq!(step[0].bytes, None);
            assert!(step[0].failed);
            for (res, expected_id) in step[1..].iter().zip(&ids[3..6]) {
                assert_eq!(res.id, hex::encode(expected_id));
                assert_eq!(res.bytes.as_deref(), Some(small_plain.as_slice()));
                assert!(!res.failed);
            }
            // Oversize corrupt item must not poison thumb_seen or leave corrupt cache files.
            assert_eq!(v.unlocked().unwrap().focus.thumb_seen, small_stored);
            assert_eq!(
                v.storage_stats().unwrap().thumb_bytes,
                warm_bytes + 3 * small_stored
            );
            assert_no_corrupt_cache_entries(&cache);
            assert!(
                v.thumbnail_step_budgeted(owner, 16 << 20)
                    .unwrap()
                    .is_empty()
            );
        }
    }
}
