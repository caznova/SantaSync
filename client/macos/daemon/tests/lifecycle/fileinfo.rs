//! FileInfo legacy (v1) / v2 compatibility of the daemon against Core FORMAT.md §5.2 and §5.4.
//! The daemon writes only v1 entries (format_version 0, no key slots). It reads v2 entries
//! written by a v2 writer through Core's version/slot dispatch and reseals them without
//! downgrading the manifest or changing its key slots.
use super::*;
use data_encoding::BASE64;
use ssync_format::{
    FileKey, Id, LogRecord, MasterKey, NodeKind, Op, PutNode, blob, blob_id, content_hash,
    open_record, random_id,
    record::{FileInfo, MAX_OPS_PER_RECORD, op},
    seal_record, seal_record_v2,
};
use ssync_net::Remote;

struct Vault {
    id: Id,
    master: MasterKey,
}
fn open_vault(c: &mut Client, server: &TestServer) -> Vault {
    let id = c.call("init_vault", config(server))["vault_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let key = c.call("export_session_key", json!({}));
    let key = BASE64
        .decode(key["session_key_b64"].as_str().unwrap().as_bytes())
        .unwrap();
    Vault {
        id: hex::decode(id).unwrap().try_into().unwrap(),
        master: MasterKey::from_bytes(key.as_slice().try_into().unwrap()),
    }
}
/// Every authenticated `PutNode` of a file in the server log, in seq order.
fn file_puts(server: &TestServer, v: &Vault) -> Vec<PutNode> {
    let page = server
        .store()
        .read_log(0, 1000, ssync_net::MAX_LOG_PAGE_BYTES)
        .unwrap();
    let mut out = Vec::new();
    for e in page.entries {
        let r = open_record(&v.master.log_key(), &v.id, &e.record_id, &e.payload).unwrap();
        for o in r.ops {
            if let Some(op::Kind::Put(p)) = o.kind
                && p.file.is_some()
            {
                out.push(p);
            }
        }
    }
    out
}
fn head(server: &TestServer) -> u64 {
    server
        .store()
        .read_log(0, 1000, ssync_net::MAX_LOG_PAGE_BYTES)
        .unwrap()
        .head_seq
}
fn read_all(c: &mut Client, id: &Value, len: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while out.len() < len {
        let r = c.call(
            "read_file_range",
            json!({"id":id,"offset":out.len(),"length":1 << 20}),
        );
        let part = BASE64
            .decode(r["data_b64"].as_str().unwrap().as_bytes())
            .unwrap();
        assert!(!part.is_empty());
        out.extend(part);
    }
    out
}
fn export(c: &mut Client, tmp: &Path, id: &Value, job: &str) -> Vec<u8> {
    let dest = tmp.join(job);
    fs::create_dir(&dest).unwrap();
    c.call(
        "export_nodes",
        json!({"ids":[id],"dest_dir":dest,"job_id":job}),
    );
    let mut files: Vec<_> = dest
        .read_dir()
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1);
    fs::read(files.pop().unwrap()).unwrap()
}
/// The FORMAT.md §5.4 v1 contract a daemon-written manifest must meet.
fn assert_v1(server: &TestServer, f: &FileInfo, v: &Vault, plain: &[u8]) {
    assert_eq!(f.format_version, 0);
    assert!(!f.is_v2());
    assert!(f.key_slots.is_empty(), "v1 entries carry no key slots");
    assert!(
        f.chunk_key_slots.is_empty(),
        "v1 entries carry no chunk slots"
    );
    assert_eq!(f.chunk_size, blob::WRITER_CHUNK_SIZE);
    assert_eq!(f.content_hash, content_hash(plain));
    let fk = f.file_key().unwrap();
    let count = f.chunk_id_count() as u64;
    assert_eq!(count, blob::chunk_count(f.size, f.chunk_size).unwrap());
    let mut joined = Vec::new();
    for i in 0..count {
        // Slot 0 (file_key) for every chunk; no slot beyond it resolves.
        assert_eq!(f.key_for_chunk(i).unwrap().as_bytes(), fk.as_bytes());
        let id = f.chunk_id(i).unwrap();
        let bytes = server.store().stored_blob(&id).unwrap();
        // Core's version-dispatching reader opens the daemon's chunks as v1.
        joined.extend(blob::open_file_chunk(f, &v.id, i, &bytes).unwrap());
    }
    assert!(f.key_for_chunk(count).is_none());
    assert_eq!(joined, plain);
}

#[test]
fn legacy_v1_entries_round_trip_through_write_rename_and_move() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    let v = open_vault(&mut c, &server);
    let chunk = blob::WRITER_CHUNK_SIZE as usize;
    let plain: Vec<u8> = (0..chunk + 777).map(|i| (i % 241) as u8).collect();
    let path = tmp.path().join("legacy.bin");
    fs::write(&path, &plain).unwrap();
    let node = c.call(
        "upload_file",
        json!({"local_path":path,"remote_dir":"/","thumbnails":false}),
    )["node"]
        .clone();
    let puts = file_puts(&server, &v);
    assert_eq!(puts.len(), 1);
    let written = puts[0].file.clone().unwrap();
    assert_v1(&server, &written, &v, &plain);
    assert_eq!(read_all(&mut c, &node["id"], plain.len()), plain);
    assert_eq!(export(&mut c, tmp.path(), &node["id"], "legacy-1"), plain);

    // Rename and move re-publish the authenticated v1 manifest unchanged.
    c.call(
        "rename_node",
        json!({"id":node["id"],"new_name":"renamed.bin"}),
    );
    let dir = c.call("create_folder", json!({"name":"Moved"}))["id"].clone();
    assert_eq!(
        c.call(
            "move_nodes",
            json!({"ids":[node["id"]],"target_parent_id":dir})
        )["moved_count"],
        1
    );
    let puts = file_puts(&server, &v);
    assert_eq!(puts.len(), 3);
    for p in &puts[1..] {
        let f = p.file.as_ref().unwrap();
        assert_eq!(f, &written, "re-publish must not alter the v1 manifest");
        assert_v1(&server, f, &v, &plain);
    }
    assert_eq!(puts[2].name, "renamed.bin");
    c.call("clear_cache", json!({}));
    assert_eq!(read_all(&mut c, &node["id"], plain.len()), plain);
    assert_eq!(export(&mut c, tmp.path(), &node["id"], "legacy-2"), plain);
}

const KEYS: [[u8; 32]; 2] = [[0x5a; 32], [0xa5; 32]];
const V2_CHUNK: u32 = 65_536;

/// Publishes a v2 entry the way a Core v2 writer would (`seal_chunk_v2` + `seal_record_v2`):
/// chunk 1 sits under `key_slots[0]` (slot 1), the others under `file_key` (slot 0).
fn publish_v2(
    server: &TestServer,
    v: &Vault,
    plain: &[u8],
    name: &str,
    parent_id: &[u8],
) -> (Id, FileInfo) {
    publish_v2_with_chunk_size(server, v, plain, name, parent_id, V2_CHUNK)
}

fn publish_v2_with_chunk_size(
    server: &TestServer,
    v: &Vault,
    plain: &[u8],
    name: &str,
    parent_id: &[u8],
    chunk_size: u32,
) -> (Id, FileInfo) {
    let chunks: Vec<&[u8]> = plain.chunks(chunk_size as usize).collect();
    assert!(chunks.len() >= 2, "v2 fixture must span at least 2 chunks");
    let slots: Vec<u8> = (0..chunks.len()).map(|i| (i % 2) as u8).collect();
    let mut ids = Vec::new();
    for (i, part) in chunks.into_iter().enumerate() {
        let key = FileKey::from_bytes(&KEYS[usize::from(slots[i])]);
        let sealed = blob::seal_chunk_v2(
            &key,
            &v.id,
            chunk_size,
            part,
            i == 2 || chunk_size > V2_CHUNK,
        )
        .unwrap();
        let id = blob_id(&sealed);
        server.store().put_blob(&id, &sealed).unwrap();
        ids.extend_from_slice(&id);
    }
    let info = FileInfo {
        format_version: 2,
        key_slots: vec![KEYS[1].to_vec()],
        chunk_key_slots: slots,
        size: plain.len() as u64,
        content_hash: content_hash(plain).to_vec(),
        file_key: KEYS[0].to_vec(),
        chunk_size,
        chunk_ids: ids,
        thumb: None,
        media: None,
     chunk_lengths: Vec::new() };
    let node = random_id().unwrap();
    let record = LogRecord {
        device_id: random_id().unwrap().to_vec(),
        device_counter: 1,
        ops: vec![Op::put(PutNode {
            id: node.to_vec(),
            parent_id: parent_id.to_vec(),
            name: name.into(),
            kind: NodeKind::File as i32,
            mtime_ms: 1,
            base_seq: 0,
            file: Some(info.clone()),
        })],
        ..Default::default()
    };
    // The daemon's v1 seal would refuse this record; only a v2 writer can publish it.
    assert_eq!(
        ssync_format::seal_record(&v.master.log_key(), &v.id, &random_id().unwrap(), &record),
        Err(ssync_format::Error::Invalid("record: v2 writer required"))
    );
    let rid = random_id().unwrap();
    let framed = server.store().framed_blob_reads();
    let bytes = seal_record_v2(&v.master.log_key(), &v.id, &rid, &record, framed).unwrap();
    server.store().append_log(&rid, &bytes, None).unwrap();
    (node, info)
}

#[test]
fn v2_entries_read_through_daemon_paths_and_reseal_as_v2() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    let v = open_vault(&mut c, &server);
    let mut plain: Vec<u8> = (0..V2_CHUNK as usize * 2)
        .map(|i| (i * 7 % 253) as u8)
        .collect();
    plain.extend(vec![0u8; 5_000]); // compressible tail exercises the zstd flag
    let (node, info) = publish_v2(&server, &v, &plain, "v2.bin", &ssync_format::ROOT_ID);
    // Same manifest semantics a reader derives (FORMAT.md §5.4).
    assert_eq!(info.key_for_chunk(0).unwrap().as_bytes(), &KEYS[0]);
    assert_eq!(info.key_for_chunk(1).unwrap().as_bytes(), &KEYS[1]);
    assert_eq!(info.key_for_chunk(2).unwrap().as_bytes(), &KEYS[0]);
    c.call("sync_now", json!({}));
    let id = json!(hex::encode(node));
    let listed = c.call("get_node", json!({"id":id}));
    assert_eq!(listed["size"], plain.len());
    // Range reads, export and preview all go through Core's v2-aware readers.
    assert_eq!(read_all(&mut c, &id, plain.len()), plain);
    assert_eq!(export(&mut c, tmp.path(), &id, "v2-1"), plain);
    let preview = c.call("read_file_preview", json!({"id":id}));
    let preview = BASE64
        .decode(preview["data_b64"].as_str().unwrap().as_bytes())
        .unwrap();
    assert!(!preview.is_empty());
    assert_eq!(preview, plain[..preview.len()]);

    // Rename and move go through Core's version-aware mutation lane: the entry is re-sealed
    // with a v2 writer and its manifest (version, key slots, chunk slots) is preserved.
    let before = head(&server);
    let rename = c.call("rename_node", json!({"id":id,"new_name":"other.bin"}));
    assert_eq!(rename["name"], "other.bin");
    let dir = c.call("create_folder", json!({"name":"Dest"}))["id"].clone();
    let moved = c.call("move_nodes", json!({"ids":[id],"target_parent_id":dir}));
    assert_eq!(moved["moved_count"], 1);
    assert_eq!(head(&server), before + 3);
    let puts = file_puts(&server, &v);
    assert_eq!(puts.len(), 3);
    for p in &puts {
        assert_eq!(
            p.file.as_ref().unwrap(),
            &info,
            "metadata and key slots preserved"
        );
    }
    assert_eq!(
        puts[2].parent_id,
        hex::decode(dir.as_str().unwrap()).unwrap()
    );
    assert_eq!(c.call("get_node", json!({"id":id}))["name"], "other.bin");
    c.call("clear_cache", json!({}));
    assert_eq!(read_all(&mut c, &id, plain.len()), plain);

    // Removing a v2 entry carries no FileInfo and stays available.
    assert_eq!(
        c.call("delete_nodes", json!({"ids":[id]}))["deleted_count"],
        1
    );
}

fn late_v2_fixture(
    c: &mut Client,
    server: &TestServer,
    v: &Vault,
) -> (Vec<Value>, Value, FileInfo, Vec<u8>) {
    let mut ids = Vec::new();
    let ops = (0..MAX_OPS_PER_RECORD)
        .map(|i| {
            let id = random_id().unwrap();
            ids.push(json!(hex::encode(id)));
            Op::put(PutNode {
                id: id.to_vec(),
                parent_id: ssync_format::ROOT_ID.to_vec(),
                name: format!("legacy-{i:04}"),
                kind: NodeKind::Dir as i32,
                mtime_ms: 1,
                base_seq: 0,
                file: None,
            })
        })
        .collect();
    let rid = random_id().unwrap();
    let record = LogRecord {
        device_id: random_id().unwrap().to_vec(),
        device_counter: 1,
        ops,
        ..Default::default()
    };
    let bytes = seal_record(&v.master.log_key(), &v.id, &rid, &record).unwrap();
    server.store().append_log(&rid, &bytes, None).unwrap();
    // Chunk geometry requires framed support even when the stored blobs are compressed.
    // A second short chunk exercises a different key slot without another large allocation.
    let mut plain = vec![0x5a; blob::MAX_CHUNK_SIZE_V2 as usize];
    plain.extend([0xa5; 777]);
    let (node, info) = publish_v2_with_chunk_size(
        server,
        v,
        &plain,
        "late-v2.bin",
        &ssync_format::ROOT_ID,
        blob::MAX_CHUNK_SIZE_V2,
    );
    ids.push(json!(hex::encode(node)));
    c.call("sync_now", json!({}));
    let dest = c.call("create_folder", json!({"name":"Dest"}))["id"].clone();
    // Establish Core's lazy writer identity so the snapshot includes its reservation counter.
    c.call("rename_node", json!({"id":dest,"new_name":"Destination"}));
    assert_eq!(ids.len(), 1001);
    (ids, dest, info, plain)
}

fn persisted_index(state: &Path, v: &Vault) -> Vec<Vec<rusqlite::types::Value>> {
    let db = ssync_core::open_store_read_only(state, &v.master.local_key()).unwrap();
    let mut snapshot = Vec::new();
    for sql in [
        "SELECT * FROM config",
        "SELECT * FROM counters ORDER BY device",
        "SELECT * FROM writer_identity",
        "SELECT * FROM nodes ORDER BY id",
        "SELECT * FROM chunks ORDER BY node, idx",
        "SELECT * FROM seen ORDER BY seq",
    ] {
        let mut stmt = db.prepare(sql).unwrap();
        let columns = stmt.column_count();
        snapshot.extend(
            stmt.query_map([], |row| {
                (0..columns)
                    .map(|i| row.get(i))
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap()
            .map(Result::unwrap),
        );
    }
    snapshot
}

#[test]
fn late_v2_capability_refusal_preserves_persisted_index_after_daemon_reopen() {
    let tmp = tempdir().unwrap();
    let state = tmp.path().join("state");
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&state);
    let v = open_vault(&mut c, &server);
    let (ids, dest, _, _) = late_v2_fixture(&mut c, &server, &v);
    let before = persisted_index(&state, &v);
    let before_head = head(&server);
    server.store().set_framed_blob_reads(false);
    let refused = c.request("move_nodes", json!({"ids":ids,"target_parent_id":dest}));
    assert_eq!(refused["error"]["code"], "invalid_argument", "{refused}");
    assert_eq!(refused["ok"], false);
    c.eof();
    assert!(
        before == persisted_index(&state, &v),
        "refusal changed the persisted index"
    );
    assert_eq!(head(&server), before_head, "refusal published a record");
    let mut reopened = Client::open(&state);
    reopened.call("unlock_password", config(&server));
    let root = hex::encode(ssync_format::ROOT_ID);
    for id in &ids {
        assert_eq!(
            reopened.call("get_node", json!({"id":id}))["parent_id"],
            root
        );
    }
    assert!(
        before == persisted_index(&state, &v),
        "index changed after reopen"
    );
    // The exact same selection and destination are admitted once framing is restored.
    server.store().set_framed_blob_reads(true);
    assert_eq!(
        reopened.call("move_nodes", json!({"ids":ids,"target_parent_id":dest}))["moved_count"],
        1001
    );
}

#[test]
fn supported_late_v2_move_and_rename_preserve_slots_and_bytes_after_daemon_reopen() {
    let tmp = tempdir().unwrap();
    let state = tmp.path().join("state");
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&state);
    let v = open_vault(&mut c, &server);
    let (ids, dest, info, plain) = late_v2_fixture(&mut c, &server, &v);
    let before = head(&server);
    let file = ids.last().unwrap();
    let moved = c.call("move_nodes", json!({"ids":ids,"target_parent_id":dest}));
    assert_eq!(moved["moved_count"], 1001);
    assert_eq!(head(&server), before + 2);
    c.call(
        "rename_node",
        json!({"id":ids[0],"new_name":"renamed-legacy"}),
    );
    c.call(
        "rename_node",
        json!({"id":file,"new_name":"renamed-v2.bin"}),
    );
    assert_eq!(head(&server), before + 4);
    let puts = file_puts(&server, &v);
    assert_eq!(puts.len(), 3);
    assert!(
        puts.iter().all(|p| p.file.as_ref() == Some(&info)),
        "manifest or slots changed"
    );
    assert_eq!(info.chunk_key_slots, [0, 1]);
    assert_eq!(
        puts[2].parent_id,
        hex::decode(dest.as_str().unwrap()).unwrap()
    );
    assert_eq!(puts[2].name, "renamed-v2.bin");
    c.eof();
    let mut reopened = Client::open(&state);
    reopened.call("unlock_password", config(&server));
    for id in &ids {
        assert_eq!(
            reopened.call("get_node", json!({"id":id}))["parent_id"],
            dest
        );
    }
    assert_eq!(
        reopened.call("get_node", json!({"id":ids[0]}))["name"],
        "renamed-legacy"
    );
    assert_eq!(
        reopened.call("get_node", json!({"id":file}))["name"],
        "renamed-v2.bin"
    );
    assert_eq!(read_all(&mut reopened, file, plain.len()), plain);
}

/// `upload_file` with `conflict_policy: "overwrite"` on a v2 entry replaces it with a clean
/// v1 manifest: no lingering `key_slots` or `chunk_key_slots`.
#[test]
fn upload_overwrite_replaces_v2_with_clean_v1() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    let v = open_vault(&mut c, &server);
    let plain_v2: Vec<u8> = (0..V2_CHUNK as usize * 2)
        .map(|i| (i * 11 % 253) as u8)
        .collect();
    let (node_v2, info_v2) = publish_v2(
        &server,
        &v,
        &plain_v2,
        "replace.bin",
        &ssync_format::ROOT_ID,
    );
    c.call("sync_now", json!({}));
    let id_v2 = json!(hex::encode(node_v2));
    assert!(info_v2.is_v2());
    // Overwrite with a fresh local file.
    let plain_new: Vec<u8> = (0..2_000).map(|i| (i % 241) as u8).collect();
    let path = tmp.path().join("replace.bin");
    fs::write(&path, &plain_new).unwrap();
    let result = c.call(
        "upload_file",
        json!({"local_path":path,"remote_dir":"/","conflict_policy":"overwrite","thumbnails":false}),
    );
    assert_eq!(result["status"], "overwritten", "{result}");
    assert_eq!(result["node"]["id"], id_v2);
    // The replacement manifest is a clean v1 entry.
    let puts = file_puts(&server, &v);
    let last = puts.last().expect("overwrite must publish a file PutNode");
    let f = last.file.as_ref().unwrap();
    assert_v1(&server, f, &v, &plain_new);
    c.call("clear_cache", json!({}));
    assert_eq!(read_all(&mut c, &id_v2, plain_new.len()), plain_new);
}

/// Moving a parent directory whose child is v2 only re-publishes the dir `PutNode`
/// (`file: None`), so it succeeds and the v2 child stays intact and readable.
#[test]
fn move_directory_containing_v2_child_preserves_child() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    let v = open_vault(&mut c, &server);
    // Source directory.
    let src = c.call("create_folder", json!({"name":"Source"}))["id"].clone();
    let src_bytes: Vec<u8> = hex::decode(src.as_str().unwrap()).unwrap();
    // v2 child inside the source directory.
    let plain: Vec<u8> = (0..V2_CHUNK as usize * 2)
        .map(|i| (i * 13 % 253) as u8)
        .collect();
    let (child, info) = publish_v2(&server, &v, &plain, "child.bin", &src_bytes);
    c.call("sync_now", json!({}));
    let child_id = json!(hex::encode(child));
    assert!(info.is_v2());
    // Target directory.
    let tgt = c.call("create_folder", json!({"name":"Target"}))["id"].clone();
    // Move the source directory: only the dir PutNode (file: None) is re-published.
    let moved = c.call("move_nodes", json!({"ids":[src],"target_parent_id":tgt}));
    assert_eq!(moved["moved_count"], 1, "{moved}");
    // The v2 child is untouched and still reads through the daemon.
    c.call("clear_cache", json!({}));
    assert_eq!(read_all(&mut c, &child_id, plain.len()), plain);
    assert_eq!(c.call("get_node", json!({"id":child_id}))["parent_id"], src);
    assert_eq!(c.call("get_node", json!({"id":src}))["parent_id"], tgt);
    let puts = file_puts(&server, &v);
    assert_eq!(
        puts.len(),
        1,
        "the dir move must not re-publish the v2 child"
    );
    assert_eq!(puts[0].file.as_ref().unwrap(), &info);
}
