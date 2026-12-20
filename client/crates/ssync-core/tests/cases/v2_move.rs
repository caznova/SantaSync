//! Rename and move re-publish a node's authenticated `FileInfo` under a new name or parent
//! (`rename_node`, `move_nodes`, and folder sync's rename through the same mutation path).
//! FORMAT.md §5.2 rule 1 applies because the content hash is unchanged: the node is replaced,
//! never copied. The resealed entry must be the exact bytes of the entry it replaces —
//! `format_version`, `file_key`, `key_slots`, `chunk_key_slots`, `chunk_size`, `chunk_ids` — so
//! every chunk still opens under the key slot and blob version it was sealed with and the index
//! keeps each chunk's plaintext length. A legacy entry (version 0 or 1) is never relabelled v2
//! and keeps its empty slot fields; a v2 entry is sealed by the v2 writer under the server's
//! `blob_16m_framed` capability and never by the v1 seal, which refuses it, and never downgraded.
//! A refused or failed seal leaves the log head, the node, the writer counter and the blob store
//! untouched.
use super::format_v2::{KEYS, append_v2, noise, publish, v2};
use super::*;
use prost::Message;
use ssync_core::SsyncError;
use ssync_net::{CallKind, RemoteError};

const SIXTEEN_MIB: u32 = fmt::blob::MAX_CHUNK_SIZE_V2;
/// One page holds any single record a writer may seal (FORMAT.md §5).
const PAGE_BYTES: u64 = fmt::record::MAX_RECORD_BYTES as u64;

/// The authenticated entry of node `n` as `node_source` returns it, keys included.
fn entry(v: &Vault, n: u64) -> FileInfo {
    v.node_source(&text(n)).unwrap().file.unwrap()
}
/// `(idx, blob id, plain_len)` of every chunk the index holds for node `n`.
fn geometry(f: &Fixture, n: u64) -> Vec<(u64, Vec<u8>, i64)> {
    f.db()
        .prepare("SELECT idx,blob,plain_len FROM chunks WHERE node=? ORDER BY idx")
        .unwrap()
        .query_map([id(n)], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}
/// The single `PutNode` of record `seq`, opened with the log key as any device would.
fn sole_put(f: &Fixture, seq: u64) -> PutNode {
    let page = f.remote.read_log(seq - 1, 1, PAGE_BYTES).unwrap();
    assert_eq!(page.entries.len(), 1);
    let e = &page.entries[0];
    let rec = fmt::open_record(
        &SECRETS.1.log_key(),
        SECRETS.0.vault_id(),
        &e.record_id,
        &e.payload,
    )
    .unwrap();
    assert_eq!(rec.ops.len(), 1);
    match &rec.ops[0].kind {
        Some(fmt::record::op::Kind::Put(p)) => p.clone(),
        _ => panic!("not a put"),
    }
}
/// The writer counter, which a refused or failed mutation must not consume.
fn reserved_counter(f: &Fixture) -> i64 {
    f.db()
        .query_row(
            "SELECT counter FROM writer_identity WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .unwrap()
}
fn calls(f: &Fixture, k: CallKind) -> usize {
    f.remote.call_count(k)
}
fn bytes(hex: &str) -> Vec<u8> {
    hex::decode(hex).unwrap()
}
/// Record `seq` re-publishes node `n` (last written at `base_seq`) under `parent`/`name` with the
/// exact original entry, and the index serves the same entry.
fn resealed(
    f: &Fixture,
    v: &Vault,
    seq: u64,
    n: u64,
    original: &FileInfo,
    under: (&[u8], &str, u64),
) {
    let (parent, name, base_seq) = under;
    let put = sole_put(f, seq);
    assert_eq!(
        (
            put.id.as_slice(),
            put.parent_id.as_slice(),
            put.name.as_str(),
            put.kind,
            put.base_seq,
        ),
        (
            id(n).as_slice(),
            parent,
            name,
            fmt::NodeKind::File as i32,
            base_seq,
        )
    );
    let wire = put.file.as_ref().expect("file put").encode_to_vec();
    assert_eq!(
        wire,
        original.encode_to_vec(),
        "the resealed entry is the exact original bytes"
    );
    assert_eq!(put.file.as_ref(), Some(original));
    assert_eq!(entry(v, n).encode_to_vec(), original.encode_to_vec());
}

#[test]
fn rename_and_move_reseal_legacy_and_v2_entries_exactly() {
    let (f, v) = Fixture::configured();
    // Legacy entries as the v1 writer spells them: version 0 (with a thumbnail), and the other
    // v1 spelling, version 1.
    let v0_plain: Vec<u8> = (0..CS * 2 + 10).map(|n| (n % 251) as u8).collect();
    let v0 = f.info(&v0_plain, Some(JPEG));
    let v1_plain = noise(CS + 777, 9);
    let mut v1 = f.info(&v1_plain, None);
    v1.format_version = 1;
    // A delta-shaped v2 entry: chunk 1 under the extra key slot, chunks 1 and 2 compressed,
    // with a thumbnail, all sealed under vault-bound v2 frames.
    let mut v2_plain = noise(CS, 2);
    v2_plain.extend(vec![0u8; CS]);
    v2_plain.extend(vec![0xab; 100]);
    let (v2, v2_blobs) = v2(&v2_plain, CS as u32, &[0, 1, 0], &[true; 3], Some(JPEG));
    publish(&f, &v2_blobs);
    let legacy_seq = f.append(vec![
        file(1, 0, "v0", v0.clone()),
        file(2, 0, "v1", v1.clone()),
    ]);
    f.remote.set_framed_blob_reads(true);
    let v2_seq = append_v2(&f, vec![file(3, 0, "v2", v2.clone())]);
    v.sync_now().unwrap();
    let folder = v.create_folder(ROOT_ID.into(), "dest".into()).unwrap();
    let cases = [
        (1u64, "v0", &v0, &v0_plain, 3usize, legacy_seq),
        (2, "v1", &v1, &v1_plain, 2, legacy_seq),
        (3, "v2", &v2, &v2_plain, 3, v2_seq),
    ];
    let mut head = v.node_source(&folder.id).unwrap().seq;
    let puts0 = calls(&f, CallKind::PutBlob);
    assert_eq!(puts0, 10, "published by the fixture: 4 + 2 + 4 blobs");
    for (n, name, original, plain, chunks, published) in cases {
        assert_eq!(entry(&v, n).encode_to_vec(), original.encode_to_vec());
        let shape = geometry(&f, n);
        assert_eq!(shape.len(), chunks);
        assert_eq!(shape.iter().map(|g| g.2).sum::<i64>(), plain.len() as i64);
        assert_eq!(
            (
                original.key_slots.len(),
                original.chunk_key_slots.len(),
                original.is_v2()
            ),
            (
                usize::from(original.is_v2()) * 2,
                usize::from(original.is_v2()) * chunks,
                n == 3
            )
        );
        let base = v.node_source(&text(n)).unwrap().seq;
        assert_eq!(base, published);
        // Nothing is local yet: a whole-file read after each reseal fetches every chunk once.
        assert_eq!(
            v.get_node(text(n)).unwrap().local,
            ssync_core::LocalState::None
        );
        let (gets, appends, puts, stats) = (
            calls(&f, CallKind::GetBlob),
            calls(&f, CallKind::AppendLog),
            calls(&f, CallKind::PutBlob),
            calls(&f, CallKind::Stats),
        );
        // Rename: one record; the node is replaced under rule 1 with the identical entry.
        let renamed = format!("renamed-{name}");
        let node = v.rename_node(text(n), renamed.clone()).unwrap();
        head += 1;
        assert_eq!(
            (node.name.as_str(), node.parent_id.as_str()),
            (renamed.as_str(), text(0).as_str())
        );
        assert_eq!(f.remote.log_head().unwrap(), head);
        assert_eq!(calls(&f, CallKind::AppendLog), appends + 1);
        assert_eq!(
            calls(&f, CallKind::PutBlob),
            puts,
            "a reseal uploads nothing"
        );
        resealed(&f, &v, head, n, original, (&id(0), renamed.as_str(), base));
        assert_eq!(geometry(&f, n), shape);
        // Byte readback: every chunk is fetched once and opens under its preserved slot and
        // version; the whole file verifies against content_hash.
        assert_eq!(v.read_file(text(n), 0, plain.len() as u32).unwrap(), *plain);
        assert_eq!(calls(&f, CallKind::GetBlob), gets + chunks);
        assert_eq!(
            v.get_node(text(n)).unwrap().local,
            ssync_core::LocalState::Full
        );
        // Move: the same entry under the new parent; the cached chunks still open.
        let moved = v.move_nodes(vec![text(n)], folder.id.clone()).unwrap();
        head += 1;
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].parent_id, folder.id);
        assert_eq!(f.remote.log_head().unwrap(), head);
        assert_eq!(calls(&f, CallKind::AppendLog), appends + 2);
        assert_eq!(calls(&f, CallKind::PutBlob), puts);
        resealed(
            &f,
            &v,
            head,
            n,
            original,
            (&bytes(&folder.id), renamed.as_str(), head - 1),
        );
        assert_eq!(geometry(&f, n), shape);
        assert_eq!(v.read_file(text(n), 0, plain.len() as u32).unwrap(), *plain);
        assert_eq!(
            calls(&f, CallKind::GetBlob),
            gets + chunks,
            "served from the cache"
        );
        // A v2 reseal probes `blob_16m_framed` once per mutation; a legacy one never does.
        assert_eq!(
            calls(&f, CallKind::Stats),
            stats + if original.is_v2() { 2 } else { 0 }
        );
    }
    // Every chunk of every file was fetched exactly once across its rename and move.
    assert_eq!(calls(&f, CallKind::GetBlob), 3 + 2 + 3);
    // Thumbnails of either version still open under the preserved file key.
    assert_eq!(v.thumbnail(text(1)).unwrap().unwrap(), JPEG);
    assert_eq!(v.thumbnail(text(3)).unwrap().unwrap(), JPEG);
    assert_eq!(v.thumbnail(text(2)).unwrap(), None);
    assert_eq!(calls(&f, CallKind::GetBlob), 3 + 2 + 3 + 2);
    // Two publishing records, one folder, three renames and three moves: nothing else, and
    // no blob traffic of any kind beyond what the fixture published.
    assert_eq!(f.remote.log_head().unwrap(), 9);
    assert_eq!(calls(&f, CallKind::AppendLog), 9);
    assert_eq!(calls(&f, CallKind::PutBlob), puts0);
}

#[test]
fn v2_reseal_refuses_without_framed_support_and_leaves_nothing_behind() {
    let (f, v) = Fixture::configured();
    // A v2 entry at the 16 MiB tier (above 1 TiB). Its chunk blobs exceed the legacy single-blob
    // limit, so a v2 writer may publish the entry only against a server that advertises
    // `blob_16m_framed` (FORMAT.md §4.1). No blob is stored: this entry is never read.
    let chunks = 65_537usize;
    let size = chunks as u64 * u64::from(SIXTEEN_MIB);
    assert!(size > fmt::blob::MAX_FILE_SIZE_V2_1T);
    let mut ids = Vec::with_capacity(chunks * 32);
    let mut slots = vec![0u8; chunks];
    slots[chunks - 1] = 1;
    for i in 0..chunks {
        ids.extend_from_slice(blake3::hash(&(i as u64).to_be_bytes()).as_bytes());
    }
    let big = FileInfo {
        format_version: 2,
        key_slots: vec![KEYS[1].to_vec()],
        chunk_key_slots: slots,
        size,
        content_hash: fmt::content_hash(b"never read").to_vec(),
        file_key: KEYS[0].to_vec(),
        chunk_size: SIXTEEN_MIB,
        chunk_ids: ids,
        thumb: None,
        media: None,
     chunk_lengths: Vec::new() };
    f.remote.set_framed_blob_reads(true);
    let published = append_v2(&f, vec![file(1, 0, "big", big.clone())]);
    v.sync_now().unwrap();
    // A successful legacy mutation first: it creates the writer identity the refusals must keep.
    let folder = v.create_folder(ROOT_ID.into(), "dest".into()).unwrap();
    assert_eq!(entry(&v, 1).encode_to_vec(), big.encode_to_vec());
    let shape = geometry(&f, 1);
    assert_eq!(shape.len(), chunks);
    assert!(shape.iter().all(|(_, _, len)| *len == SIXTEEN_MIB as i64));

    // Without framed support the v2 writer refuses this entry, before any append.
    f.remote.set_framed_blob_reads(false);
    let untouched = |head: u64, appends: usize, reserved: i64| {
        assert_eq!(f.remote.log_head().unwrap(), head);
        assert_eq!(calls(&f, CallKind::AppendLog), appends);
        let node = v.get_node(text(1)).unwrap();
        assert_eq!(
            (node.name.as_str(), node.parent_id.as_str()),
            ("big", text(0).as_str())
        );
        assert_eq!(v.node_source(&text(1)).unwrap().seq, published);
        assert_eq!(entry(&v, 1).encode_to_vec(), big.encode_to_vec());
        assert_eq!(geometry(&f, 1), shape);
        assert_eq!(
            reserved_counter(&f),
            reserved,
            "a refused seal reserves nothing"
        );
    };
    let (head, appends, puts, reserved, stats) = (
        f.remote.log_head().unwrap(),
        calls(&f, CallKind::AppendLog),
        calls(&f, CallKind::PutBlob),
        reserved_counter(&f),
        calls(&f, CallKind::Stats),
    );
    for name in ["renamed", "renamed-again"] {
        let err = v.rename_node(text(1), name.into()).unwrap_err();
        assert!(matches!(err, SsyncError::InvalidArgument(_)), "{err:?}");
        untouched(head, appends, reserved);
        let err = v.move_nodes(vec![text(1)], folder.id.clone()).unwrap_err();
        assert!(matches!(err, SsyncError::InvalidArgument(_)), "{err:?}");
        untouched(head, appends, reserved);
    }
    assert_eq!(calls(&f, CallKind::PutBlob), puts);
    assert_eq!(
        calls(&f, CallKind::Stats),
        stats + 4,
        "one probe per refused reseal"
    );
    // A probe that cannot reach the server fails the mutation the same way.
    f.remote
        .fail_after(2, 1, RemoteError::Network("offline".into())); // header, log page, probe
    assert!(matches!(
        v.rename_node(text(1), "x".into()),
        Err(SsyncError::Network(_))
    ));
    untouched(head, appends, reserved);
    f.remote
        .fail_after(0, 0, RemoteError::Network(String::new()));
    assert_eq!(calls(&f, CallKind::Stats), stats + 5);

    // With framed support the same reseal goes through: exact bytes, geometry and counter kept.
    f.remote.set_framed_blob_reads(true);
    let node = v.rename_node(text(1), "renamed".into()).unwrap();
    assert_eq!(node.name, "renamed");
    resealed(&f, &v, head + 1, 1, &big, (&id(0), "renamed", published));
    assert_eq!(
        reserved_counter(&f),
        reserved + 1,
        "the refusals left no counter gap"
    );
    let moved = v.move_nodes(vec![text(1)], folder.id.clone()).unwrap();
    assert_eq!(moved[0].parent_id, folder.id);
    resealed(
        &f,
        &v,
        head + 2,
        1,
        &big,
        (&bytes(&folder.id), "renamed", head + 1),
    );
    assert_eq!(reserved_counter(&f), reserved + 2);
    assert_eq!(geometry(&f, 1), shape);
    assert_eq!(calls(&f, CallKind::PutBlob), puts);
    assert_eq!(calls(&f, CallKind::GetBlob), 0);
    assert_eq!(calls(&f, CallKind::Stats), stats + 7);
}

/// All blobs are real and local to this disposable MemoryRemote/SQLCipher fixture.
/// The unsupported entry is strictly AFTER the first MAX_OPS_PER_RECORD batch.
fn late_capability_fixture() -> (
    Fixture,
    Vault,
    Vec<String>,
    String,
    FileInfo,
    FileInfo,
    Vec<u8>,
) {
    let (f, v) = Fixture::configured();
    let legacy = f.info(b"legacy late-move content", None);
    let count = fmt::record::MAX_OPS_PER_RECORD as u64;
    f.append(
        (1..=count)
            .map(|n| file(n, 0, &format!("legacy-{n}"), legacy.clone()))
            .collect(),
    );
    let plain = vec![0x5a; SIXTEEN_MIB as usize];
    let (large, blobs) = v2(&plain, SIXTEEN_MIB, &[1], &[true], Some(JPEG));
    f.remote.set_framed_blob_reads(true);
    publish(&f, &blobs);
    append_v2(&f, vec![file(count + 1, 0, "late-v2", large.clone())]);
    v.sync_now().unwrap();
    let dest = v.create_folder(ROOT_ID.into(), "dest".into()).unwrap();
    let ids = (1..=count + 1).map(text).collect();
    (f, v, ids, dest.id, legacy, large, plain)
}

// Include authenticated manifests (all keys, slots and content hashes), node metadata,
// source sequences, chunk geometry, persisted cursor, identity and counters. Never print keys.
fn late_snapshot(f: &Fixture, v: &Vault, ids: &[String]) -> Vec<u8> {
    let db = f.db();
    let mut out = Vec::new();
    for sql in [
        "SELECT * FROM config",
        "SELECT * FROM writer_identity",
        "SELECT * FROM counters ORDER BY device",
        "SELECT * FROM nodes ORDER BY id",
        "SELECT * FROM chunks ORDER BY node,idx",
    ] {
        let mut stmt = db.prepare(sql).unwrap();
        let columns = stmt.column_count();
        let rows = stmt
            .query_map([], |r| {
                (0..columns)
                    .map(|i| r.get::<_, rusqlite::types::Value>(i))
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap();
        for row in rows {
            out.extend_from_slice(format!("{:?}\n", row.unwrap()).as_bytes());
        }
    }
    for id in ids {
        let src = v.node_source(id).unwrap();
        out.extend_from_slice(&src.seq.to_be_bytes());
        out.extend_from_slice(&src.file.unwrap().encode_to_vec());
    }
    out
}

#[test]
fn late_v2_capability_refusal_is_atomic_after_reopen() {
    let (f, v, ids, dest, legacy, large, plain) = late_capability_fixture();
    f.remote.set_framed_blob_reads(false);
    let before = late_snapshot(&f, &v, &ids);
    let head = f.remote.log_head().unwrap();
    let counter = reserved_counter(&f);
    let appends = calls(&f, CallKind::AppendLog);
    let puts = calls(&f, CallKind::PutBlob);
    let err = v.move_nodes(ids.clone(), dest.clone()).unwrap_err();
    assert!(matches!(err, SsyncError::InvalidArgument(_)), "{err:?}");
    drop(v);
    let v = f.open();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    let after = late_snapshot(&f, &v, &ids);
    let moved = ids
        .iter()
        .filter(|id| v.get_node((*id).clone()).unwrap().parent_id == dest)
        .count();
    eprintln!(
        "late refusal after reopen: error={err:?}, head={head}->{}, counter={counter}->{}, moved={moved}/{}, append_delta={}, persisted_equal={}",
        f.remote.log_head().unwrap(),
        reserved_counter(&f),
        ids.len(),
        calls(&f, CallKind::AppendLog) - appends,
        before == after
    );
    // Even the old partial-publication bug preserves file bytes; check these before the
    // atomicity assertion so the red run records that distinction.
    assert_eq!(entry(&v, 1), legacy);
    assert_eq!(entry(&v, ids.len() as u64), large);
    assert_eq!(
        v.read_file(text(1), 0, 24).unwrap(),
        b"legacy late-move content"
    );
    assert_eq!(
        v.read_file(ids.last().unwrap().clone(), 0, SIXTEEN_MIB)
            .unwrap(),
        plain
    );
    assert_eq!(
        v.thumbnail(ids.last().unwrap().clone()).unwrap().unwrap(),
        JPEG
    );
    assert_eq!(calls(&f, CallKind::PutBlob), puts);
    assert!(
        before == after,
        "refusal changed persisted nodes/cursor/counters/manifests"
    );
    assert_eq!(f.remote.log_head().unwrap(), head);
    assert_eq!(calls(&f, CallKind::AppendLog), appends);
    assert_eq!(reserved_counter(&f), counter);
    assert_eq!(moved, 0);
}

#[test]
fn late_v2_supported_multibatch_move_and_rename_survive_reopen() {
    let (f, v, ids, dest, legacy, large, plain) = late_capability_fixture();
    let head = f.remote.log_head().unwrap();
    let counter = reserved_counter(&f);
    let appends = calls(&f, CallKind::AppendLog);
    let puts = calls(&f, CallKind::PutBlob);
    let moved = v.move_nodes(ids.clone(), dest.clone()).unwrap();
    assert_eq!(moved.len(), ids.len());
    assert!(moved.iter().all(|n| n.parent_id == dest));
    assert_eq!(f.remote.log_head().unwrap(), head + 2);
    v.rename_node(text(1), "renamed-legacy".into()).unwrap();
    v.rename_node(ids.last().unwrap().clone(), "renamed-v2".into())
        .unwrap();
    let before = late_snapshot(&f, &v, &ids);
    drop(v);
    let v = f.open();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    assert!(before == late_snapshot(&f, &v, &ids));
    for (i, id) in ids.iter().enumerate() {
        let src = v.node_source(id).unwrap();
        assert_eq!(src.parent_id, bytes(&dest).as_slice());
        assert_eq!(
            src.file.as_ref(),
            Some(if i + 1 == ids.len() { &large } else { &legacy })
        );
        let expected_seq = if i == 0 {
            head + 3
        } else if i + 1 == ids.len() {
            head + 4
        } else {
            head + 1
        };
        assert_eq!(src.seq, expected_seq);
    }
    assert_eq!(v.get_node(text(1)).unwrap().name, "renamed-legacy");
    assert_eq!(
        v.get_node(ids.last().unwrap().clone()).unwrap().name,
        "renamed-v2"
    );
    assert_eq!(
        v.read_file(text(1), 0, 24).unwrap(),
        b"legacy late-move content"
    );
    assert_eq!(
        v.read_file(ids.last().unwrap().clone(), 0, SIXTEEN_MIB)
            .unwrap(),
        plain
    );
    assert_eq!(
        v.thumbnail(ids.last().unwrap().clone()).unwrap().unwrap(),
        JPEG
    );
    assert_eq!(f.remote.log_head().unwrap(), head + 4);
    assert_eq!(reserved_counter(&f), counter + 4);
    assert_eq!(calls(&f, CallKind::AppendLog), appends + 4);
    assert_eq!(calls(&f, CallKind::PutBlob), puts);
    eprintln!(
        "supported after reopen: {} nodes moved in 2 batches; legacy/v2 renames, exact keys/manifests, content, head and counter verified",
        ids.len()
    );
}

#[test]
fn move_batches_take_the_v2_budget_only_from_a_v2_entry_on() {
    let len = |op: &Op| prost::encoding::message::encoded_len(5, op);
    let put = |n: u64, name: &str, info: FileInfo| file(n, 0, name, info);
    let (f, v) = Fixture::configured();
    // A v2 entry whose manifest alone exceeds the v1 record budget (4 MiB of chunk ids plus its
    // slot map), as the v2 writer publishes it: 131,072 chunks of 8 MiB, one slot byte each.
    let chunks = fmt::blob::MAX_FILE_CHUNKS_V2;
    let size = chunks as u64 * u64::from(fmt::blob::WRITER_CHUNK_SIZE_8M);
    assert!(size > 256 << 20 && size <= fmt::blob::MAX_FILE_SIZE_V2_1T);
    let mut ids = Vec::with_capacity(chunks * 32);
    let mut slots = Vec::with_capacity(chunks);
    for i in 0..chunks {
        ids.extend_from_slice(blake3::hash(&(i as u64).to_be_bytes()).as_bytes());
        slots.push((i % 2) as u8);
    }
    let wide = FileInfo {
        format_version: 2,
        key_slots: vec![KEYS[1].to_vec()],
        chunk_key_slots: slots,
        size,
        content_hash: fmt::content_hash(b"wide").to_vec(),
        file_key: KEYS[0].to_vec(),
        chunk_size: fmt::blob::WRITER_CHUNK_SIZE_8M,
        chunk_ids: ids,
        thumb: None,
        media: None,
     chunk_lengths: Vec::new() };
    let small = f.info(b"small", None);
    let (wide_op, small_op) = (put(1, "wide", wide.clone()), put(2, "small", small.clone()));
    // The pair fits one record only under the v2 writer budget.
    assert!(len(&wide_op) > fmt::record::MAX_RECORD_PLAINTEXT_V1);
    assert!(len(&wide_op) + len(&small_op) > fmt::record::MAX_RECORD_PLAINTEXT_V1);
    assert!(len(&wide_op) + len(&small_op) < fmt::record::MAX_RECORD_PLAINTEXT_V2 - 4096);
    f.remote.set_framed_blob_reads(true);
    append_v2(&f, vec![wide_op, small_op]);
    v.sync_now().unwrap();
    assert_eq!(entry(&v, 1).encode_to_vec(), wide.encode_to_vec());
    let shapes = (geometry(&f, 1), geometry(&f, 2));
    let folder = v.create_folder(ROOT_ID.into(), "dest".into()).unwrap();
    let head = f.remote.log_head().unwrap();
    let appends = calls(&f, CallKind::AppendLog);
    let (stats0, puts0) = (calls(&f, CallKind::Stats), calls(&f, CallKind::PutBlob));
    // Both nodes travel in one record, which the v1 writer could not have sealed; the legacy
    // sibling keeps its exact legacy entry inside the v2-sealed record.
    let moved = v
        .move_nodes(vec![text(2), text(1)], folder.id.clone())
        .unwrap();
    assert_eq!(moved.len(), 2);
    assert_eq!(f.remote.log_head().unwrap(), head + 1);
    assert_eq!(calls(&f, CallKind::AppendLog), appends + 1);
    let page = f.remote.read_log(head, 1, PAGE_BYTES).unwrap();
    let rec = fmt::open_record(
        &SECRETS.1.log_key(),
        SECRETS.0.vault_id(),
        &page.entries[0].record_id,
        &page.entries[0].payload,
    )
    .unwrap();
    let files: Vec<Vec<u8>> = rec
        .ops
        .iter()
        .map(|op| match &op.kind {
            Some(fmt::record::op::Kind::Put(p)) => {
                assert_eq!(p.parent_id, bytes(&folder.id));
                p.file.as_ref().unwrap().encode_to_vec()
            }
            _ => panic!("not a put"),
        })
        .collect();
    assert_eq!(
        files,
        [small.encode_to_vec(), wide.encode_to_vec()],
        "selection order"
    );
    assert_eq!((geometry(&f, 1), geometry(&f, 2)), shapes);
    assert_eq!(v.node_source(&text(1)).unwrap().seq, head + 1);
    assert_eq!(v.node_source(&text(2)).unwrap().seq, head + 1);
    assert_eq!(v.read_file(text(2), 0, 5).unwrap(), b"small");
    assert_eq!(
        calls(&f, CallKind::Stats),
        stats0 + 1,
        "probed once for the one v2 mutation"
    );
    assert_eq!(calls(&f, CallKind::PutBlob), puts0);
    assert_eq!(calls(&f, CallKind::GetBlob), 1);

    // A legacy-only pair of the same weight never shares a record: without a v2 entry the
    // batch planner keeps the v1 budget, and each manifest travels alone.
    let mut heavy = f.info(b"heavy", None);
    let heavy_chunks = 66_000usize;
    heavy.chunk_ids = vec![7; 32 * heavy_chunks];
    heavy.chunk_size = fmt::blob::WRITER_CHUNK_SIZE;
    heavy.size = heavy_chunks as u64 * u64::from(heavy.chunk_size);
    let heavy_ops = [
        put(3, "heavy", heavy.clone()),
        put(4, "heavy2", heavy.clone()),
    ];
    let l = len(&heavy_ops[0]);
    assert!(l < fmt::record::MAX_RECORD_PLAINTEXT_V1);
    assert!(2 * l > fmt::record::MAX_RECORD_PLAINTEXT_V1);
    for op in &heavy_ops {
        f.append(vec![op.clone()]);
    }
    v.sync_now().unwrap();
    let folder2 = v.create_folder(ROOT_ID.into(), "dest2".into()).unwrap();
    let head = f.remote.log_head().unwrap();
    let (appends, puts1) = (calls(&f, CallKind::AppendLog), calls(&f, CallKind::PutBlob));
    let moved = v
        .move_nodes(vec![text(3), text(4)], folder2.id.clone())
        .unwrap();
    assert_eq!(moved.len(), 2);
    assert_eq!(calls(&f, CallKind::AppendLog), appends + 2);
    assert_eq!(f.remote.log_head().unwrap(), head + 2);
    for (n, seq) in [(3u64, head + 1), (4, head + 2)] {
        let put = sole_put(&f, seq);
        assert_eq!(
            (put.id.as_slice(), put.parent_id.as_slice()),
            (id(n).as_slice(), bytes(&folder2.id).as_slice())
        );
        assert_eq!(
            put.file.as_ref().unwrap().encode_to_vec(),
            heavy.encode_to_vec()
        );
    }
    assert_eq!(
        calls(&f, CallKind::Stats),
        stats0 + 1,
        "legacy reseals make no probe"
    );
    assert_eq!(calls(&f, CallKind::PutBlob), puts1);
}
