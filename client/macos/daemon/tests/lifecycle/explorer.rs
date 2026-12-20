use super::*;
use data_encoding::BASE64;
use ssync_core::ROOT_ID;
use ssync_net::Remote;

fn invalid(c: &mut Client, method: &str, params: Value) {
    assert_eq!(
        c.request(method, params)["error"]["code"],
        "invalid_argument",
        "{method}"
    );
}
fn children(c: &mut Client, parent: &Value) -> Vec<Value> {
    c.call("list_children", json!({"parent_id":parent}))["items"]
        .as_array()
        .unwrap()
        .clone()
}
fn content(c: &mut Client, id: &Value, bytes: &[u8]) {
    let read = c.call("read_file_preview", json!({"id":id}));
    assert_eq!(read["data_b64"], BASE64.encode(bytes));
}
#[test]
fn conflicts_policies_and_tree_mutations() {
    let tmp = tempdir().unwrap();
    let state = tmp.path().join("state");
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&state);
    c.call("init_vault", config(&server));
    let dest = c.call("create_folder", json!({"name":"Inbox"}))["id"].clone();
    invalid(
        &mut c,
        "create_folder",
        json!({"parent_id":"","name":"Inbox"}),
    );
    let dir = tmp.path().join("Tree");
    fs::create_dir_all(dir.join("nested")).unwrap();
    let path = dir.join("nested/a.txt");
    fs::write(&path, b"first").unwrap();
    std::os::unix::fs::symlink(&state, dir.join("ignored")).unwrap();
    let check = json!({"local_paths":[dir],"remote_dir":"/Inbox"});
    let clean = c.call("check_upload_conflicts", check.clone());
    assert_eq!(clean["parent_id"], dest);
    assert_eq!(clean["total_files"], 1);
    assert_eq!(clean["total_bytes"], 5);
    assert_eq!(clean["items"][0]["relative_path"], "Tree/nested/a.txt");
    assert_eq!(clean["conflicts"], json!([]));
    let missing = c.call(
        "check_upload_conflicts",
        json!({"remote_dir":"/new","local_paths":[dir]}),
    );
    assert!(missing["parent_id"].is_null());
    assert_eq!(missing["items"], clean["items"]);
    invalid(
        &mut c,
        "check_upload_conflicts",
        json!({"local_paths":[state]}),
    );
    invalid(
        &mut c,
        "upload_file",
        json!({"local_path":state.join("header")}),
    );
    invalid(&mut c, "check_upload_conflicts", json!({"local_paths":[]}));
    let mut upload = json!({"local_path":path,"parent_id":dest,"remote_dir":"/ignored","relative_path":"Tree/nested/a.txt"});
    let original = c.call("upload_file", upload.clone());
    let id = &original["node"]["id"];
    let parent = &original["node"]["parent_id"];
    assert_eq!(original["job_id"].as_str().unwrap().len(), 32);
    assert_eq!(original["status"], "uploaded");
    assert_eq!(original["node"]["mime"], "text/plain");
    assert_eq!(original["node"]["mtime_ms"], clean["items"][0]["mtime_ms"]);
    let same = c.call("check_upload_conflicts", check.clone());
    let hit = &same["conflicts"][0];
    assert_eq!(hit["existing"], original["node"]);
    assert_eq!(hit["conflict_kind"], "same_name");
    assert_eq!(hit["likely_identical"], true);
    assert_eq!(hit["local_path"], json!(path));
    assert_eq!(hit["relative_path"], "Tree/nested/a.txt");
    fs::write(&path, b"replacement bytes").unwrap();
    let different = c.call("check_upload_conflicts", check);
    assert_eq!(different["conflicts"][0]["likely_identical"], false);
    let before = server.store().stats().unwrap();
    upload["conflict_policy"] = json!("skip");
    let skipped = c.call("upload_file", upload.clone());
    assert_eq!(skipped["status"], "skipped");
    assert_eq!(skipped["node"], original["node"]);
    assert_eq!(skipped["head_seq"], original["head_seq"]);
    assert_eq!(
        server.store().stats().unwrap().blob_count,
        before.blob_count
    );
    content(&mut c, id, b"first");
    upload["conflict_policy"] = json!("overwrite");
    let overwritten = c.call("upload_file", upload.clone());
    assert_eq!(overwritten["status"], "overwritten");
    assert_eq!(overwritten["node"]["id"], *id);
    assert_eq!(children(&mut c, parent).len(), 1);
    content(&mut c, id, b"replacement bytes");
    upload["conflict_policy"] = json!("keep_both");
    let copy = c.call("upload_file", upload);
    assert_ne!(copy["node"]["id"], *id);
    let rows = children(&mut c, parent);
    assert_eq!(rows.len(), 2);
    assert_ne!(rows[0]["display_name"], rows[1]["display_name"]);
    let rename = json!({"id":id,"new_name":"renamed.txt"});
    assert_eq!(c.call("rename_node", rename.clone())["id"], *id);
    assert_eq!(c.call("rename_node", rename)["name"], "renamed.txt");
    content(&mut c, id, b"replacement bytes");
    invalid(&mut c, "rename_node", json!({"id":id,"new_name":"a.txt"}));
    let tree = children(&mut c, &dest).remove(0);
    c.call(
        "rename_node",
        json!({"id":tree["id"],"new_name":"Moved Tree"}),
    );
    assert_eq!(children(&mut c, &tree["id"])[0]["id"], *parent);
    invalid(
        &mut c,
        "move_nodes",
        json!({"ids":[dest],"target_parent_id":parent}),
    );
    assert_eq!(
        c.call("move_nodes", json!({"ids":[id,id],"target_parent_id":dest}))["moved_count"],
        1
    );
    assert_eq!(
        c.call("move_nodes", json!({"ids":[id],"target_parent_id":dest}))["moved_count"],
        0
    );
    content(&mut c, id, b"replacement bytes");
    invalid(&mut c, "delete_nodes", json!({"ids":[id, ROOT_ID]}));
    let deleted = c.call("delete_nodes", json!({"ids":[id,tree["id"],id]}));
    assert_eq!(deleted["deleted_count"], 2);
    assert!(children(&mut c, &dest).is_empty());
    for gone in [id, parent, &copy["node"]["id"], &tree["id"]] {
        assert_eq!(
            c.request("get_node", json!({"id":gone}))["error"]["code"],
            "not_found"
        );
    }
    assert_eq!(
        c.call("delete_nodes", json!({"id":dest}))["deleted_count"],
        1
    );
}

#[test]
fn empty_directories_mismatches_and_move_collisions() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    c.call("init_vault", config(&server));
    let path = tmp.path().join("empty");
    fs::create_dir(&path).unwrap();
    let base = json!({"local_path":path,"remote_dir":"/new/dest"});
    let folder = c.call("upload_file", base.clone());
    assert_eq!(folder["node"]["kind"], "dir");
    let parent = &folder["node"]["parent_id"];
    let mut overwrite = base.clone();
    overwrite["conflict_policy"] = json!("overwrite");
    assert_eq!(
        c.call("upload_file", overwrite.clone())["status"],
        "skipped"
    );
    let check = json!({"local_paths":[path],"parent_id":parent,"sync":true});
    let r = c.call("check_upload_conflicts", check.clone());
    assert_eq!(r["items"][0]["kind"], "dir");
    assert_eq!(r["items"][0]["size"], 0);
    fs::remove_dir(&path).unwrap();
    fs::write(&path, b"file").unwrap();
    let mismatch = c.call("check_upload_conflicts", check);
    assert_eq!(mismatch["conflicts"][0]["conflict_kind"], "kind_mismatch");
    invalid(&mut c, "upload_file", overwrite);
    let second = c.call("upload_file", base);
    assert_ne!(second["node"]["id"], folder["node"]["id"]);
    invalid(
        &mut c,
        "move_nodes",
        json!({"ids":[folder["node"]["id"],second["node"]["id"]],"target_parent_id":ROOT_ID}),
    );
    assert_eq!(children(&mut c, parent).len(), 2);
    let collision = c.call("create_folder", json!({"name":"empty"}));
    invalid(
        &mut c,
        "move_nodes",
        json!({"ids":[second["node"]["id"]],"target_parent_id":ROOT_ID}),
    );
    assert_eq!(collision["kind"], "dir");
}

#[test]
fn delete_splits_at_the_log_record_limit() {
    use ssync_format::{LogRecord, MasterKey, Op, PutNode, random_id, seal_record};
    use zeroize::Zeroizing;
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    let vault = c.call("init_vault", config(&server))["vault_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let vault = hex::decode(vault).unwrap().try_into().unwrap();
    let exported = c.call("export_session_key", json!({}));
    let key = Zeroizing::new(
        BASE64
            .decode(exported["session_key_b64"].as_str().unwrap().as_bytes())
            .unwrap(),
    );
    let log_key = MasterKey::from_bytes(key.as_slice().try_into().unwrap()).log_key();
    let ids: Vec<_> = (0..1001).map(|_| random_id().unwrap()).collect();
    let device = random_id().unwrap();
    for (i, batch) in ids.chunks(1000).enumerate() {
        let record_id = random_id().unwrap();
        let record = LogRecord {
            device_id: device.to_vec(),
            device_counter: i as u64 + 1,
            ops: batch
                .iter()
                .map(|id| {
                    Op::put(PutNode {
                        id: id.to_vec(),
                        parent_id: ssync_format::ROOT_ID.to_vec(),
                        name: hex::encode(id),
                        kind: ssync_format::NodeKind::Dir as i32,
                        ..Default::default()
                    })
                })
                .collect(),
            ..Default::default()
        };
        let bytes = seal_record(&log_key, &vault, &record_id, &record).unwrap();
        server.store().append_log(&record_id, &bytes, None).unwrap();
    }
    let head = c.call("sync_now", json!({}))["head_seq"].as_u64().unwrap();
    let ids: Vec<_> = ids.iter().map(hex::encode).collect();
    assert_eq!(
        c.call("delete_nodes", json!({"ids":ids})),
        json!({"deleted_count":1001,"head_seq":head+2})
    );
    assert!(children(&mut c, &json!(ROOT_ID)).is_empty());
}

#[test]
fn cancel_after_first_chunk_bypasses_worker() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    c.call("init_vault", config(&server));
    let path = tmp.path().join("large.bin");
    fs::File::create(&path).unwrap().set_len(64 << 20).unwrap();
    writeln!(
        c.input.as_mut().unwrap(),
        "{}",
        json!({"id":100,"method":"upload_file","params":{"local_path":path,"job_id":"active"}})
    )
    .unwrap();
    let mut signalled = false;
    let mut cancelled = false;
    let mut ack = false;
    let mut ended = false;
    while !ack || !ended {
        let v = c.next();
        if v["event"] == "upload_progress" {
            let p = &v["data"];
            assert_eq!(p["job_id"], "active");
            assert_eq!(p["file_name"], "large.bin");
            assert_eq!(p["message"], p["file_name"]);
            if !signalled && p["phase"] == "uploading" {
                assert_eq!(p["bytes_done"], 4 << 20);
                assert_eq!(p["bytes_total"], 64 << 20);
                writeln!(
                    c.input.as_mut().unwrap(),
                    "{}",
                    json!({"id":101,"method":"cancel_upload","params":{"job_id":"active"}})
                )
                .unwrap();
                signalled = true;
            }
            cancelled |= p["phase"] == "cancelled";
        } else if v["id"] == 101 {
            assert_eq!(v["result"], json!({"cancelled":true}));
            ack = true;
        } else if v["id"] == 100 {
            assert_eq!(v["error"]["code"], "cancelled");
            ended = true;
        }
    }
    assert!(signalled && cancelled);
    assert!(children(&mut c, &json!(ROOT_ID)).is_empty());
    assert_eq!(
        c.call("cancel_upload", json!({})),
        json!({"cancelled":false})
    );
}

#[cfg(target_os = "macos")]
#[test]
fn encrypted_thumbnail_is_optional() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    c.call("init_vault", config(&server));
    let path = tmp.path().join("photo.png");
    fs::write(&path,BASE64.decode(b"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC").unwrap()).unwrap();
    let without = c.call("upload_file", json!({"local_path":path,"thumbnails":false}));
    assert_eq!(without["node"]["has_thumb"], false);
    let with = c.call(
        "upload_file",
        json!({"local_path":path,"conflict_policy":"overwrite"}),
    );
    assert_eq!(with["node"]["has_thumb"], true);
    let thumb = c.call("thumbnail", json!({"id":with["node"]["id"]}));
    assert!(
        BASE64
            .decode(thumb["data_b64"].as_str().unwrap().as_bytes())
            .unwrap()
            .starts_with(b"\xff\xd8")
    );
}

#[test]
fn trash_name_guard_filtered_deleted_total_nested_batch_delete_and_pipe_burst() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    c.call("init_vault", config(&server));

    // 1. Reject `.ssync-trash` at ROOT_ID in create_folder, rename_node, and move_nodes.
    invalid(
        &mut c,
        "create_folder",
        json!({"parent_id": ROOT_ID, "name": ".ssync-trash"}),
    );
    let sub = c.call("create_folder", json!({"name": "Sub"}))["id"].clone();
    invalid(
        &mut c,
        "rename_node",
        json!({"id": sub, "new_name": ".ssync-trash"}),
    );
    let inner_trash_named = c.call(
        "create_folder",
        json!({"parent_id": sub, "name": ".ssync-trash"}),
    )["id"]
        .clone();
    invalid(
        &mut c,
        "move_nodes",
        json!({"ids": [inner_trash_named], "target_parent_id": ROOT_ID}),
    );
    c.call("delete_nodes", json!({"ids": [inner_trash_named, sub]}));

    // 2. Filtered `list_deleted_nodes` reports exact total across pages (not offset + len + 1).
    let mut match_ids = Vec::new();
    for i in 0..5 {
        let id = c.call("create_folder", json!({"name": format!("report-{i}")}))["id"]
            .as_str()
            .unwrap()
            .to_owned();
        match_ids.push(id);
    }
    let other_id = c.call("create_folder", json!({"name": "other-item"}))["id"].clone();
    c.call("delete_nodes", json!({"ids": match_ids}));
    c.call("delete_nodes", json!({"ids": [other_id]}));

    let page1 = c.call(
        "list_deleted_nodes",
        json!({"query": "report", "offset": 0, "limit": 2}),
    );
    assert_eq!(page1["items"].as_array().unwrap().len(), 2);
    assert_eq!(page1["total"], 5);

    let out_of_range = c.call(
        "list_deleted_nodes",
        json!({"query": "report", "offset": 50, "limit": 2}),
    );
    assert!(out_of_range["items"].as_array().unwrap().is_empty());
    assert_eq!(out_of_range["total"], 5);

    // 3. Stdin burst > 32 queued requests must not trigger fake-EOF self-exit.
    let mut burst_ids = Vec::new();
    for _ in 0..80 {
        burst_ids.push(c.send("status", json!({})));
    }
    for id in burst_ids {
        assert_eq!(c.reply_to(id)["ok"], true);
    }

    // 4. Multi-batch parent-before-child `delete_nodes` (1001 items, parent first, child last).
    let exported = c.call("export_session_key", json!({}));
    let key = zeroize::Zeroizing::new(
        BASE64
            .decode(exported["session_key_b64"].as_str().unwrap().as_bytes())
            .unwrap(),
    );
    let log_key = ssync_format::MasterKey::from_bytes(key.as_slice().try_into().unwrap()).log_key();
    let vault = *ssync_format::VaultHeader::from_json(
        &server.store().get_vault().unwrap().unwrap().bytes,
    )
    .unwrap()
    .vault_id();
    let parent_dir = ssync_format::random_id().unwrap();
    let filler: Vec<_> = (0..999).map(|_| ssync_format::random_id().unwrap()).collect();
    let nested_child = ssync_format::random_id().unwrap();
    let device = ssync_format::random_id().unwrap();

    let mut batch1_ops = vec![ssync_format::Op::put(ssync_format::PutNode {
        id: parent_dir.to_vec(),
        parent_id: ssync_format::ROOT_ID.to_vec(),
        name: "parent-dir".into(),
        kind: ssync_format::NodeKind::Dir as i32,
        ..Default::default()
    })];
    for f in &filler {
        batch1_ops.push(ssync_format::Op::put(ssync_format::PutNode {
            id: f.to_vec(),
            parent_id: ssync_format::ROOT_ID.to_vec(),
            name: hex::encode(f),
            kind: ssync_format::NodeKind::Dir as i32,
            ..Default::default()
        }));
    }
    let rec1_id = ssync_format::random_id().unwrap();
    let rec1 = ssync_format::LogRecord {
        device_id: device.to_vec(),
        device_counter: 1,
        ops: batch1_ops,
        ..Default::default()
    };
    server
        .store()
        .append_log(
            &rec1_id,
            &ssync_format::seal_record(&log_key, &vault, &rec1_id, &rec1).unwrap(),
            None,
        )
        .unwrap();

    let rec2_id = ssync_format::random_id().unwrap();
    let rec2 = ssync_format::LogRecord {
        device_id: device.to_vec(),
        device_counter: 2,
        ops: vec![ssync_format::Op::put(ssync_format::PutNode {
            id: nested_child.to_vec(),
            parent_id: parent_dir.to_vec(),
            name: "nested-child".into(),
            kind: ssync_format::NodeKind::Dir as i32,
            ..Default::default()
        })],
        ..Default::default()
    };
    server
        .store()
        .append_log(
            &rec2_id,
            &ssync_format::seal_record(&log_key, &vault, &rec2_id, &rec2).unwrap(),
            None,
        )
        .unwrap();

    c.call("sync_now", json!({}));
    let mut del_ids = vec![hex::encode(parent_dir)];
    del_ids.extend(filler.iter().map(hex::encode));
    del_ids.push(hex::encode(nested_child));
    let deleted = c.call("delete_nodes", json!({"ids": del_ids}));
    assert_eq!(deleted["deleted_count"], 1001);
    assert!(children(&mut c, &json!(ROOT_ID)).is_empty());
}
