use super::*;
use data_encoding::BASE64;
use ssync_net::Remote;
use std::{
    os::unix::fs::symlink,
    time::{Duration, Instant, UNIX_EPOCH},
};

#[test]
fn random_access_reads_and_live_server_stats() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    assert_eq!(
        c.request("server_stats", json!({}))["error"]["code"],
        "not_configured"
    );
    c.call("init_vault", config(&server));
    let chunk: usize = ssync_format::blob::WRITER_CHUNK_SIZE as usize;
    let bytes: Vec<_> = (0..chunk + 1200).map(|i| (i % 251) as u8).collect();
    let path = tmp.path().join("test.txt");
    fs::write(&path, &bytes).unwrap();
    let r = c.call(
        "upload_file",
        json!({"local_path":path,"remote_dir":"/docs","thumbnails":false}),
    );
    let n = &r["node"];
    for (offset, length) in [
        (0, None),
        (999, Some(15)),
        (chunk - 555, Some(1000)),
        (1, Some(u32::MAX)),
        (chunk + 1000, Some(1024)),
        (bytes.len(), None),
        (bytes.len() + 1, None),
    ] {
        let mut params = json!({"id":n["id"],"offset":offset});
        if offset == 0 {
            params.as_object_mut().unwrap().remove("offset");
        }
        if let Some(len) = length {
            params["length"] = json!(len);
        }
        let r = c.call("read_file_range", params);
        let end = (offset + length.unwrap_or(1 << 20).min(4 << 20) as usize).min(bytes.len());
        assert!(r["data_b64"] == BASE64.encode(&bytes[offset.min(end)..end]));
        assert_eq!(r["offset"], offset);
        assert_eq!(r["mime"], "text/plain");
        assert_eq!(r["size"], bytes.len());
        assert_eq!(r["eof"], end == bytes.len());
    }
    for bad in [
        json!({"id":n["parent_id"]}),
        json!({"id":n["id"],"length":0}),
        json!({"id":""}),
    ] {
        assert_eq!(
            c.request("read_file_range", bad)["error"]["code"],
            "invalid_argument"
        );
    }
    let s = server.store().stats().unwrap();
    assert!(s.blob_count > 0 && s.blob_bytes > 0 && s.log_head > 0 && s.log_bytes > 0);
    let mut live = c.call("server_stats", json!({}));
    assert!(live["last_sync_at_ms"].as_u64().is_some());
    for k in ["last_sync_at_ms", "quota_bytes", "used_bytes"] {
        live.as_object_mut().unwrap().remove(k);
    }
    assert_eq!(
        live,
        json!({"protocol":s.protocol,"server_version":s.server_version,"vault_initialized":true,"blob_count":s.blob_count,"blob_bytes":s.blob_bytes,"log_head":s.log_head,"log_bytes":s.log_bytes,"disk_free_bytes":null,"disk_total_bytes":null,"disk_warning":null,"last_scrub_ms":null,"scrub_corrupt_count":null,"waiting_polls":s.waiting_polls.unwrap()})
    );
    // Force the final blob to be fetched anew and fail after a full chunk
    // has already been written. No partially decrypted file should survive.
    let dest = tmp.path().join("output");
    fs::create_dir(&dest).unwrap();
    c.call("clear_cache", json!({}));
    let store = server.store();
    let last = store
        .blob_ids()
        .into_iter()
        .find(|id| store.stored_blob_len(id).unwrap() < chunk)
        .unwrap();
    store.remove_blob(&last);
    let failed = c.request(
        "export_nodes",
        json!({"ids":[n["id"]],"dest_dir":dest,"job_id":"missing-blob"}),
    );
    assert_eq!(failed["ok"], false);
    assert!(c.events.iter().any(|e| e["event"] == "export_progress"
        && e["data"]["phase"] == "failed"
        && e["data"]["bytes_done"] == chunk));
    assert_eq!(dest.read_dir().unwrap().count(), 0);

    c.call("lock", json!({}));
    for method in ["server_stats", "read_file_range"] {
        assert_eq!(
            c.request(method, json!({"id":n["id"]}))["error"]["code"],
            "locked"
        );
    }
}

#[test]
fn export_pages_collisions_and_private_destinations() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let state = tmp.path().join("state");
    let mut c = Client::open(&state);
    c.call("init_vault", config(&server));
    let src = tmp.path().join("src");
    let dest = tmp.path().join("output");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::create_dir(&dest).unwrap();
    let file = src.join("sub/note.txt");
    fs::write(&file, b"first").unwrap();
    for i in 0..201 {
        fs::write(src.join(format!("{i}.txt")), b"x").unwrap();
    }
    c.call(
        "import_folder",
        json!({"local_path":src,"remote_dir":"/folder","jobs":4,"thumbnails":false}),
    );
    fs::write(&file, b"second").unwrap();
    let n = c.call(
        "upload_file",
        json!({"local_path":file,"remote_dir":"/folder/sub","thumbnails":false}),
    )["node"]
        .clone();
    let folder = c.call("list_children", json!({}))["items"][0]["id"].clone();
    let private = state.join("sub");
    fs::create_dir(&private).unwrap();
    let alias = tmp.path().join("alias");
    symlink(&state, &alias).unwrap();
    for bad in [
        state.clone(),
        private.clone(),
        alias.join("sub"),
        file,
        dest.join("missing"),
        "relative".into(),
    ] {
        assert_eq!(
            c.request("export_nodes", json!({"ids":[n["id"]],"dest_dir":bad}))["error"]["code"],
            "invalid_argument"
        );
    }
    let absent = "abababababababababababababababab";
    for bad in [
        json!({"ids":[folder,absent],"dest_dir":dest}),
        json!({"ids":[folder],"dest_dir":dest,"job_id":""}),
        json!({"ids":[],"dest_dir":dest}),
    ] {
        assert_eq!(c.request("export_nodes", bad)["ok"], false);
    }
    assert_eq!(dest.read_dir().unwrap().count(), 0);
    assert!(
        c.events
            .iter()
            .any(|e| e["event"] == "export_progress" && e["data"]["phase"] == "failed")
    );
    // Both a symlink and an existing directory collide; neither is followed or overwritten.
    symlink(&state, dest.join("note.txt")).unwrap();
    fs::create_dir(dest.join("folder")).unwrap();
    let r = c.call(
        "export_nodes",
        json!({"ids":[n["id"],folder],"dest_dir":dest}),
    );
    assert_eq!(r["exported_files"], 204);
    assert_eq!(r["created_dirs"], 2);
    assert_eq!(r["bytes_written"], 218);
    assert_eq!(r["job_id"].as_str().unwrap().len(), 32);
    let single = dest.join("note (2).txt");
    assert_eq!(fs::read(&single).unwrap(), b"second");
    let time = fs::metadata(&single)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap();
    assert_eq!(time.as_millis() as i64, n["mtime_ms"].as_i64().unwrap());
    let tree = dest.join("folder (2)");
    for i in 0..201 {
        assert_eq!(fs::read(tree.join(format!("{i}.txt"))).unwrap(), b"x");
    }
    let mut copies = [
        fs::read(tree.join("sub/note.txt")).unwrap(),
        fs::read(tree.join("sub/note (2).txt")).unwrap(),
    ];
    copies.sort();
    assert_eq!(copies, [b"first".to_vec(), b"second".to_vec()]);
    let phases: Vec<_> = c
        .events
        .iter()
        .filter(|e| e["event"] == "export_progress" && e["data"]["job_id"] == r["job_id"])
        .map(|e| &e["data"])
        .collect();
    assert_eq!(phases.first().unwrap()["phase"], "preparing");
    assert!(phases.iter().any(|p| p["phase"] == "exporting"
        && p["file_name"] == "note.txt"
        && p["bytes_per_second"].as_f64().unwrap() > 0.0));
    let done = phases.last().unwrap();
    assert_eq!(done["phase"], "done");
    assert_eq!(done["files_total"], 204);
    assert_eq!(done["files_done"], 204);
    assert_eq!(done["bytes_done"], 218);
    assert_eq!(done["bytes_total"], 218);
}

fn wait_progress(c: &mut Client, event: &str, phase: &str, bytes: u64) {
    loop {
        let v = c.next();
        assert!(v.get("event").is_some(), "unexpected transfer reply");
        let p = &v["data"];
        if v["event"] == event
            && p["phase"] == phase
            && p["bytes_done"] == bytes
            && p["file_name"].is_string()
        {
            return;
        }
    }
}
fn cancel(c: &mut Client, method: &str, params: Value, transfer: u64) {
    let start = Instant::now();
    let id = c.send(method, params);
    let mut ack = false;
    let mut done = false;
    let mut terminal = false;
    while !ack || !done {
        let v = c.next();
        if v["id"] == id {
            assert_eq!(v["result"], json!({"cancelled":true}));
            ack = true;
        } else if v["id"] == transfer {
            assert_eq!(v["error"]["code"], "cancelled");
            done = true;
        } else {
            terminal |= v["data"]["phase"] == "cancelled";
        }
    }
    assert!(terminal && start.elapsed() < Duration::from_secs(2));
}

#[test]
fn live_transfer_limits_and_interruptible_cancellation() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    let chunk = ssync_format::blob::WRITER_CHUNK_SIZE;
    let limits = json!({"max_upload_bps":chunk,"max_download_bps":1<<19});
    assert_eq!(c.call("set_transfer_limits", limits.clone()), limits);
    for bad in [
        json!({"max_upload_bps":-1}),
        json!({"max_download_bps":null}),
        json!({"max_upload_bps":"1"}),
    ] {
        assert_eq!(
            c.request("set_transfer_limits", bad)["error"]["code"],
            "invalid_argument"
        );
    }
    let status = c.call("status", json!({}));
    for field in ["max_upload_bps", "max_download_bps"] {
        assert_eq!(status[field], limits[field]);
    }
    c.call("init_vault", config(&server));
    let src = tmp.path().join("large.txt");
    let f = fs::File::create(&src).unwrap();
    f.set_len(2 * u64::from(chunk)).unwrap();
    let start = Instant::now();
    let upload = c.send(
        "upload_file",
        json!({"local_path":src,"job_id":"up","thumbnails":false}),
    );
    wait_progress(&mut c, "upload_progress", "uploading", chunk.into());
    assert!(start.elapsed() >= Duration::from_millis(950));
    c.call("set_transfer_limits", json!({"max_upload_bps":chunk / 8}));
    std::thread::sleep(Duration::from_millis(125));
    cancel(&mut c, "cancel_upload", json!({"job_id":"up"}), upload);
    assert_eq!(c.call("list_children", json!({}))["total"], 0);

    c.call("set_transfer_limits", json!({"max_download_bps":1<<19}));
    f.set_len(1 << 20).unwrap();
    let n = c.call("upload_file", json!({"local_path":src,"thumbnails":false}))["node"].clone();
    let dest = tmp.path().join("dest");
    fs::create_dir(&dest).unwrap();
    let params = json!({"ids":[n["id"]],"dest_dir":dest,"job_id":"down"});
    let start = Instant::now();
    let export = c.send("export_nodes", params.clone());
    wait_progress(&mut c, "export_progress", "exporting", 1 << 18);
    assert!(start.elapsed() >= Duration::from_millis(475));
    c.call("set_transfer_limits", json!({"max_download_bps":32 << 10}));
    std::thread::sleep(Duration::from_millis(125));
    assert_eq!(fs::metadata(dest.join("large.txt")).unwrap().len(), 1 << 18);
    cancel(&mut c, "cancel_export", json!({"job_id":null}), export);
    assert_eq!(dest.read_dir().unwrap().count(), 0);
    assert_eq!(
        c.call("cancel_export", json!({})),
        json!({"cancelled":false})
    );

    let export = c.send("export_nodes", params.clone());
    wait_progress(&mut c, "export_progress", "exporting", 0);
    std::thread::sleep(Duration::from_millis(125));
    let start = Instant::now();
    assert_eq!(
        c.call("set_transfer_limits", json!({})),
        json!({"max_upload_bps":0,"max_download_bps":0})
    );
    loop {
        let r = c.next();
        if r["id"] == export {
            assert_eq!(
                r["result"],
                json!({"job_id":"down","exported_files":1,"created_dirs":0,"bytes_written":1<<20})
            );
            break;
        }
    }
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(fs::read(src).unwrap() == fs::read(dest.join("large.txt")).unwrap());

    // EOF must clean up even if the worker never gets to run a destructor.
    c.call("set_transfer_limits", json!({"max_download_bps":1<<19}));
    c.send("export_nodes", params);
    wait_progress(&mut c, "export_progress", "exporting", 1 << 18);
    c.eof();
    assert_eq!(dest.read_dir().unwrap().count(), 1);
}
