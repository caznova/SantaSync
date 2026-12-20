//! Reader dispatch for v1 and v2 file entries (FORMAT.md §4.1, §5.4): every production
//! read path (ranges, sequential reads, whole reads, export, thumbnails, pin steps) opens a
//! chunk under the key slot the manifest names and the entry's format version, and the
//! index records the geometry of v2 entries (chunk sizes beyond the v1 range).
use super::*;
use ssync_core::{LocalState, SsyncError};
use ssync_net::CallKind;
use std::fs;

pub(super) const KEYS: [[u8; 32]; 3] = [[0x11; 32], [0x22; 32], [0x33; 32]];
const RAW: u8 = 0;
const ZSTD: u8 = fmt::blob::CHUNK_V2_FLAG_ZSTD;

/// A v2 entry over `plain` with `chunk_size`-byte chunks. Chunk i is sealed under
/// `KEYS[slots[i]]` (0 = the file key, k > 0 = `key_slots[k-1]`) and offered to zstd when
/// `compress[i]` (kept only if it saves at least 10%). Returns the manifest and its blobs.
pub(super) fn v2(
    plain: &[u8],
    chunk_size: u32,
    slots: &[u8],
    compress: &[bool],
    thumb: Option<&[u8]>,
) -> (FileInfo, Vec<(fmt::Hash, Vec<u8>)>) {
    let vault = SECRETS.0.vault_id();
    let mut blobs = Vec::new();
    let mut ids = Vec::new();
    for (i, p) in plain.chunks(chunk_size as usize).enumerate() {
        let blob = fmt::blob::seal_chunk_v2(
            &FileKey::from_bytes(&KEYS[usize::from(slots[i])]),
            vault,
            chunk_size,
            p,
            compress[i],
        )
        .unwrap();
        let id = fmt::blob_id(&blob);
        ids.extend_from_slice(&id);
        blobs.push((id, blob));
    }
    let thumb = thumb.map(|jpeg| {
        // Every version seals the thumbnail under the file key (slot 0).
        let blob = fmt::seal_thumb(&FileKey::from_bytes(&KEYS[0]), jpeg).unwrap();
        let id = fmt::blob_id(&blob);
        blobs.push((id, blob));
        Thumb {
            blob_id: id.to_vec(),
            width: 1,
            height: 1,
        }
    });
    let info = FileInfo {
        format_version: 2,
        key_slots: KEYS[1..].iter().map(|k| k.to_vec()).collect(),
        chunk_key_slots: slots.to_vec(),
        size: plain.len() as u64,
        content_hash: fmt::content_hash(plain).to_vec(),
        file_key: KEYS[0].to_vec(),
        chunk_size,
        chunk_ids: ids,
        thumb,
        media: None,
        chunk_lengths: Vec::new(),
    };
    (info, blobs)
}
pub(super) fn publish(f: &Fixture, blobs: &[(fmt::Hash, Vec<u8>)]) {
    for (id, blob) in blobs {
        f.remote.put_blob(id, blob).unwrap();
    }
}
fn stored(blobs: &[(fmt::Hash, Vec<u8>)]) -> u64 {
    blobs.iter().map(|(_, b)| b.len() as u64).sum()
}
/// Incompressible bytes (zstd keeps none of it): the raw v2 flag stays 0.
pub(super) fn noise(n: usize, seed: u8) -> Vec<u8> {
    let mut out = vec![0u8; n];
    blake3::Hasher::new()
        .update(&[seed])
        .finalize_xof()
        .fill(&mut out);
    out
}
fn auth() -> SsyncError {
    SsyncError::Corrupt("authentication failed".into())
}
fn version() -> SsyncError {
    SsyncError::Corrupt("invalid chunk format version".into())
}
const WHOLE: u32 = 16 << 20;

/// Appends ops as a v2-written record: the v1 writer seal refuses v2 entries outright.
pub(super) fn append_v2(f: &Fixture, ops: Vec<Op>) -> u64 {
    f.append_with(ops, |rid, rec| {
        fmt::seal_record_v2(
            &SECRETS.1.log_key(),
            SECRETS.0.vault_id(),
            rid,
            rec,
            f.remote.framed_blob_reads(),
        )
        .unwrap()
    })
}

#[test]
fn compressed_pin_accounts_physical_bytes_and_survives_clear_without_refetch() {
    let (f, v) = Fixture::configured();
    // Same shape as the Android synthetic large file, not 105 MiB of physical cache.
    let plain = vec![0; 105 * 1024 * 1024];
    f.remote.set_framed_blob_reads(true);
    let count = plain.len().div_ceil(WHOLE as usize);
    let (info, blobs) = v2(
        &plain,
        WHOLE,
        &vec![0; count],
        &vec![true; count],
        Some(JPEG),
    );
    publish(&f, &blobs);
    let cold = f.info(b"unpinned cache content", None);
    append_v2(&f, vec![file(1, 0, "compressed pin", info)]);
    f.append(vec![file(2, 0, "cold", cold)]);
    v.sync_now().unwrap();
    v.set_pinned(text(1), true).unwrap();
    assert!(v.pin_download_step(u64::MAX).unwrap().done);
    v.read_file(text(2), 0, 100).unwrap();
    let before = v.storage_stats().unwrap();
    let content = stored(&blobs[..count]);
    assert!(content < 1024 * 1024);
    assert_eq!(before.pinned_bytes, content);
    assert_eq!(
        before.cache_bytes,
        b"unpinned cache content".len() as u64 + 41
    );
    assert_eq!(before.thumb_bytes, stored(&blobs[count..]));
    assert_eq!(v.clear_cache().unwrap(), before.cache_bytes);
    let after = v.storage_stats().unwrap();
    assert_eq!(after.cache_bytes, 0);
    assert_eq!(after.pinned_bytes, content);
    assert_eq!(after.thumb_bytes, before.thumb_bytes);
    let gets = f.remote.call_count(CallKind::GetBlob);
    for (id, _) in &blobs {
        f.remote.remove_blob(id);
    }
    let reader = v.open_file(text(1)).unwrap();
    let mut read = 0;
    loop {
        let bytes = reader.read_next(WHOLE).unwrap();
        if bytes.is_empty() {
            break;
        }
        assert!(bytes.iter().all(|b| *b == 0));
        read += bytes.len();
    }
    assert_eq!(read, plain.len());
    assert_eq!(v.thumbnail(text(1)).unwrap().unwrap(), JPEG);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), gets);
}

#[test]
fn full_raw_frame_remains_readable_offline() {
    let (f, v) = Fixture::configured();
    let plain = vec![42; WHOLE as usize];
    let (info, blobs) = v2(&plain, WHOLE, &[0], &[false], None);
    let (id, bytes) = blobs.into_iter().next().unwrap();
    assert_eq!(bytes.len(), WHOLE as usize + 46);
    f.remote.set_framed_blob_reads(true);
    f.remote.store_blob_unchecked(id, bytes);
    append_v2(&f, vec![file(1, 0, "full", info)]);
    v.sync_now().unwrap();
    assert_eq!(v.read_file(text(1), 0, WHOLE).unwrap(), plain);
    f.remote.remove_blob(&id);
    assert_eq!(v.read_file(text(1), 0, WHOLE).unwrap(), plain);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 1);
}

#[test]
fn v1_and_v2_entries_read_through_every_production_path() {
    let (f, v) = Fixture::configured();
    // Control: a v1 entry written by the v1 writer path.
    let v1_plain: Vec<_> = (0..CS * 2 + 10).map(|n| (n % 123) as u8).collect();
    let v1 = f.info(&v1_plain, Some(JPEG));
    // A delta-shaped v2 entry: chunk 1 under the extra slot; chunk 1 and the tail compressed.
    let mut delta_plain = noise(CS, 2);
    delta_plain.extend(vec![0u8; CS]);
    delta_plain.extend(vec![0xab; 100]);
    let (delta, delta_blobs) = v2(&delta_plain, CS as u32, &[0, 1, 0], &[true; 3], Some(JPEG));
    assert_eq!(delta_blobs[0].1[1], RAW, "incompressible chunk stays raw");
    assert_eq!(delta_blobs[0].1.len(), CS + 46);
    assert_eq!(delta_blobs[1].1[1], ZSTD);
    assert!(delta_blobs[1].1.len() < CS / 4, "zeros compress");
    assert_eq!(delta_blobs[2].1[1], ZSTD);
    // A fresh v2 entry without slots at the largest chunk size readers accept, which the
    // v1-only geometry helpers refuse.
    let fresh_plain: Vec<_> = (0..100_000).map(|n| (n % 123) as u8).collect();
    let (fresh, fresh_blobs) = v2(
        &fresh_plain,
        fmt::blob::MAX_CHUNK_SIZE_V2,
        &[0],
        &[false],
        None,
    );
    assert_eq!(
        fmt::chunk_len(100_000, fresh.chunk_size, 0),
        Err(fmt::Error::Invalid("chunk size"))
    );
    assert_eq!(
        fmt::blob::chunk_len_for_version(100_000, fresh.chunk_size, 0, 2),
        Ok(100_000)
    );
    publish(&f, &delta_blobs);
    publish(&f, &fresh_blobs);
    // The v1 writer seal refuses v2 entries outright; this suite only reads what a v2
    // writer (seal_record_v2) would publish.
    let v1_only = LogRecord {
        device_id: id(99).to_vec(),
        device_counter: 1,
        ops: vec![file(1, 0, "delta", delta.clone())],
        ..Default::default()
    };
    assert_eq!(
        fmt::seal_record(&SECRETS.1.log_key(), SECRETS.0.vault_id(), &id(1), &v1_only),
        Err(fmt::Error::Invalid("record: v2 writer required"))
    );
    append_v2(
        &f,
        vec![
            file(1, 0, "v1", v1),
            file(2, 0, "delta", delta),
            file(3, 0, "fresh", fresh),
        ],
    );
    v.sync_now().unwrap();
    // The index stores each v2 chunk's plaintext length from the versioned geometry.
    let rows: Vec<(u64, i64)> = f
        .db()
        .prepare("SELECT idx,plain_len FROM chunks WHERE node=? ORDER BY idx")
        .unwrap()
        .query_map([id(2)], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(rows, vec![(0, CS as i64), (1, CS as i64), (2, 100)]);
    let fresh_len: i64 = f
        .db()
        .query_row(
            "SELECT plain_len FROM chunks WHERE node=? AND idx=0",
            [id(3)],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fresh_len, 100_000);
    let stats = v.folder_stats(ROOT_ID.into()).unwrap();
    assert_eq!((stats.file_count, stats.local_bytes), (3, 0));

    // Whole reads verify the content hash of either version.
    let whole = |n: u64| v.read_file(text(n), 0, 16 << 20).unwrap();
    assert_eq!(whole(1), v1_plain);
    assert_eq!(whole(3), fresh_plain);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 4);
    // Range reads across slot, compression and version boundaries fetch exactly the
    // covering chunks: chunk 0+1 of delta, then only its tail.
    assert_eq!(
        v.read_file(text(2), CS as u64 - 5, 10).unwrap(),
        &delta_plain[CS - 5..CS + 5]
    );
    assert_eq!(
        v.read_file(text(2), 2 * CS as u64 - 1, 3).unwrap(),
        &delta_plain[2 * CS - 1..2 * CS + 2]
    );
    assert_eq!(v.read_file(text(2), u64::MAX, 5).unwrap(), b"");
    assert_eq!(
        v.read_file(text(3), 99_990, 100).unwrap(),
        &fresh_plain[99_990..]
    );
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 7);
    // Every chunk of the three files is now local; later reads are cache hits.
    assert_eq!(whole(2), delta_plain);
    assert_eq!(whole(3), fresh_plain);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 7);
    assert_eq!(v.get_node(text(1)).unwrap().local, LocalState::Full);
    assert_eq!(v.get_node(text(2)).unwrap().local, LocalState::Full);
    assert_eq!(v.get_node(text(3)).unwrap().local, LocalState::Full);
    // Local plaintext bytes sum the per-chunk lengths recorded for each version.
    let stats = v.folder_stats(ROOT_ID.into()).unwrap();
    assert_eq!(
        stats.local_bytes,
        v1_plain.len() as u64 + delta_plain.len() as u64 + 100_000
    );

    // Sequential reads authenticate the whole stream before the final bytes are released.
    let reader = v.open_file(text(2)).unwrap();
    assert_eq!(reader.size().unwrap(), delta_plain.len() as u64);
    let mut streamed = Vec::new();
    loop {
        let chunk = reader.read_next(100_000).unwrap();
        if chunk.is_empty() {
            break;
        }
        assert!(chunk.len() <= 100_000);
        streamed.extend_from_slice(&chunk);
    }
    assert_eq!(streamed, delta_plain);
    let reader = v.open_file(text(3)).unwrap();
    assert_eq!(reader.read_next(16 << 20).unwrap(), fresh_plain);
    assert!(reader.read_next(1).unwrap().is_empty());

    // Export streams a whole v2 file of either shape and verifies its content hash.
    for (n, plain) in [(2, &delta_plain), (3, &fresh_plain)] {
        let dest = f.tmp.path().join(format!("out{n}"));
        v.export_file(text(n), dest.to_str().unwrap().into())
            .unwrap();
        assert_eq!(fs::read(&dest).unwrap(), *plain);
    }
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 7);

    // Thumbnails of v2 entries open under the file key.
    assert_eq!(v.thumbnail(text(2)).unwrap().unwrap(), JPEG);
    assert_eq!(v.thumbnail(text(3)).unwrap(), None);
    assert_eq!(v.thumbnail(text(1)).unwrap().unwrap(), JPEG);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 9);
    assert_eq!(
        v.storage_stats().unwrap().thumb_bytes,
        2 * (JPEG.len() as u64 + 41)
    );

    // A pin step finds nothing missing and every file verified.
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    let progress = v.pin_download_step(u64::MAX).unwrap();
    assert!(progress.done);
    assert_eq!((progress.failed_files, progress.remaining_files), (0, 0));
    assert_eq!(progress.downloaded_bytes, 0);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 9);
    let stats = v.storage_stats().unwrap();
    assert_eq!(stats.cache_bytes, 0);
    assert_eq!(
        stats.pinned_bytes,
        (2 * (CS + 41) + 10 + 41) as u64 + stored(&delta_blobs[..3]) + stored(&fresh_blobs)
    );
}

#[test]
fn v2_slot_and_version_mismatches_fail_closed_before_publication() {
    let (f, v) = Fixture::configured();
    let a = noise(CS + 700, 4);
    let (right, right_blobs) = v2(&a, CS as u32, &[0, 1], &[false, false], None);
    // Distinct bytes: chunk 0 was sealed under the extra slot, but the manifest names slot 0.
    let b = noise(CS + 700, 5);
    let (mut wrong_slot, wrong_blobs) = v2(&b, CS as u32, &[1, 0], &[false, false], None);
    wrong_slot.chunk_key_slots = vec![0, 0];
    // The whole-file hash still binds v2 plaintext.
    let mut bad_hash = right.clone();
    bad_hash.content_hash[0] ^= 1;
    // A slot index past key_slots never reaches a reader: no writer seals the record
    // (the v1 seal refuses every v2 entry; the v2 seal validates slots).
    let mut slot_out_of_range = right.clone();
    assert_eq!(right.key_slots.len(), 2);
    slot_out_of_range.chunk_key_slots = vec![0, 3];
    let out_of_range = LogRecord {
        device_id: id(99).to_vec(),
        device_counter: 1,
        ops: vec![file(5, 0, "slot out of range", slot_out_of_range)],
        ..Default::default()
    };
    assert_eq!(
        fmt::seal_record_v2(
            &SECRETS.1.log_key(),
            SECRETS.0.vault_id(),
            &id(1),
            &out_of_range,
            false
        ),
        Err(fmt::Error::InvalidOp(fmt::index::InvalidOp::ChunkKeySlots))
    );
    // A v1 frame and a v2 frame of the same plaintext: each opens only under its own version.
    let v1_key = FileKey::from_bytes(&KEYS[0]);
    let v1_frame = fmt::seal_chunk(&v1_key, 0, 3, CS as u32, b"abc").unwrap();
    let v2_frame =
        fmt::blob::seal_chunk_v2(&v1_key, SECRETS.0.vault_id(), CS as u32, b"abc", true).unwrap();
    // Both frames are sealed under KEYS[0]; only the entry version decides which opens.
    // Version 1 is the other v1 spelling (the control above writes 0): readers route both.
    let v1_ok = FileInfo {
        format_version: 1,
        key_slots: vec![],
        chunk_key_slots: vec![],
        size: 3,
        content_hash: fmt::content_hash(b"abc").to_vec(),
        file_key: KEYS[0].to_vec(),
        chunk_size: CS as u32,
        chunk_ids: fmt::blob_id(&v1_frame).to_vec(),
        thumb: None,
        media: None,
     chunk_lengths: Vec::new() };
    let mut v1_entry = v1_ok.clone();
    v1_entry.chunk_ids = fmt::blob_id(&v2_frame).to_vec();
    let (mut v2_entry, _) = v2(b"abc", CS as u32, &[0], &[true], None);
    v2_entry.chunk_ids = fmt::blob_id(&v1_frame).to_vec();
    let mut v2_ok = v2_entry.clone();
    v2_ok.chunk_ids = fmt::blob_id(&v2_frame).to_vec();
    // The right blobs under the wrong slot map, sharing node 1's cache entries.
    let mut shared = right.clone();
    shared.chunk_key_slots = vec![0, 0];
    publish(&f, &right_blobs);
    publish(&f, &wrong_blobs);
    f.remote
        .put_blob(&fmt::blob_id(&v1_frame), &v1_frame)
        .unwrap();
    f.remote
        .put_blob(&fmt::blob_id(&v2_frame), &v2_frame)
        .unwrap();
    append_v2(
        &f,
        vec![
            file(1, 0, "right", right),
            file(2, 0, "wrong slot", wrong_slot),
            file(3, 0, "v1 entry, v2 frame", v1_entry),
            file(4, 0, "v2 entry, v1 frame", v2_entry),
            file(6, 0, "bad hash", bad_hash),
            file(7, 0, "v1 entry, v1 frame", v1_ok),
            file(8, 0, "v2 entry, v2 frame", v2_ok),
            file(9, 0, "wrong slot, shared blobs", shared),
        ],
    );
    v.sync_now().unwrap();
    assert_eq!(v.child_count(ROOT_ID.into()).unwrap(), 8);
    assert!(matches!(v.open_file(text(5)), Err(SsyncError::NotFound)));
    let gets = || f.remote.call_count(CallKind::GetBlob);
    let local = |n: u64| v.get_node(text(n)).unwrap().local;
    assert_eq!(v.read_file(text(1), 0, WHOLE).unwrap(), a);
    assert_eq!(gets(), 2);
    // Wrong slot key, v1 entry naming a v2 frame, v2 entry naming a v1 frame: each
    // fetches its blob and refuses it before publication or plaintext.
    assert_eq!(v.read_file(text(2), 0, 1), Err(auth()));
    assert_eq!(v.read_file(text(3), 0, 1), Err(version()));
    assert_eq!(v.read_file(text(4), 0, 1), Err(version()));
    assert_eq!(gets(), 5);
    assert_eq!(
        (local(2), local(3), local(4)),
        (LocalState::None, LocalState::None, LocalState::None)
    );
    assert_eq!(
        v.storage_stats().unwrap().cache_bytes,
        (CS + 46 + 700 + 46) as u64
    );
    // The same frames open under the entry version matching their version byte.
    assert_eq!(v.read_file(text(7), 0, 3).unwrap(), b"abc");
    assert_eq!(v.read_file(text(8), 0, 3).unwrap(), b"abc");
    assert_eq!(gets(), 7);
    // Neither version nor slot mismatches may evict shared, digest-valid ciphertext.
    f.remote.remove_blob(&right_blobs[1].0);
    assert_eq!(v.read_file(text(4), 0, 1), Err(version()));
    assert_eq!(local(7), LocalState::Full);
    assert_eq!(v.read_file(text(7), 0, 3).unwrap(), b"abc");
    assert_eq!(v.read_file(text(9), CS as u64, 1), Err(auth()));
    assert_eq!(local(1), LocalState::Full);
    assert_eq!(gets(), 7);
    assert_eq!(v.read_file(text(1), 0, WHOLE).unwrap(), a);
    assert_eq!(gets(), 7);
    assert_eq!(local(1), LocalState::Full);
    // Chunk 1 of the wrong-slot entry names slot 0, which is the key it was sealed under.
    assert_eq!(v.read_file(text(2), CS as u64, 1).unwrap(), &b[CS..CS + 1]);
    assert_eq!(local(2), LocalState::Partial);
    assert_eq!(v.read_file(text(2), 0, WHOLE), Err(auth()));
    // Chunk 0 opens; chunk 1 still fails under the wrong slot.
    assert_eq!(v.read_file(text(9), 0, WHOLE), Err(auth()));
    assert_eq!(gets(), 9);
    assert_eq!(local(1), LocalState::Full);
    // Even with valid shared chunks, the whole-file hash must match.
    assert_eq!(
        v.read_file(text(6), 0, WHOLE),
        Err(SsyncError::Corrupt("BLAKE3 digest mismatch".into()))
    );
    assert_eq!(gets(), 9);
    assert_eq!(v.read_file(text(6), 5, 10).unwrap(), &a[5..15]);
    assert_eq!(local(6), LocalState::Full);
    // Export and a pin step refuse the entry without writing plaintext or marking it done.
    let dest = f.tmp.path().join("out");
    assert_eq!(
        v.export_file(text(2), dest.to_str().unwrap().into()),
        Err(auth())
    );
    assert!(!dest.exists());
    assert_eq!(gets(), 10);
    v.set_pinned(text(2), true).unwrap();
    let progress = v.pin_download_step(u64::MAX).unwrap();
    assert_eq!((progress.failed_files, progress.remaining_files), (1, 1));
    assert!(!progress.done);
    assert_eq!(progress.downloaded_bytes, CS as u64 + 46);
    assert_eq!(gets(), 11);
}
