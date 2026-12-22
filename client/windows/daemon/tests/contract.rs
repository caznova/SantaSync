use serde_json::{Value, json};
use ssync_testserver::{TEST_TOKEN, TestServer};
use std::{
    collections::BTreeSet,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    time::Duration,
};

struct Client {
    child: Child,
    input: Option<ChildStdin>,
    output: Receiver<Value>,
    next: u64,
    events: Vec<Value>,
    replies: Vec<Value>,
}
impl Client {
    fn open(dir: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ssync-win-daemon"))
            .arg("--state-dir")
            .arg(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (tx, output) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let line = line.unwrap();
                if tx.send(serde_json::from_str(&line).unwrap()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            input,
            output,
            next: 0,
            events: Vec::new(),
            replies: Vec::new(),
        }
    }
    fn send(&mut self, method: &str, params: Value) -> u64 {
        self.next += 1;
        writeln!(
            self.input.as_mut().unwrap(),
            "{}",
            json!({"id":self.next,"method":method,"params":params})
        )
        .unwrap();
        self.next
    }
    fn receive(&mut self, id: u64, timeout: Duration) -> Value {
        if let Some(i) = self.replies.iter().position(|v| v["id"] == id) {
            return self.replies.remove(i);
        }
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let line = self
                .output
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .unwrap();
            if line.get("event").is_some() {
                self.events.push(line);
            } else if line["id"] == id {
                return line;
            } else {
                self.replies.push(line);
            }
        }
    }
    fn request(&mut self, method: &str, p: Value) -> Value {
        let id = self.send(method, p);
        self.receive(id, Duration::from_secs(25))
    }
    fn call(&mut self, method: &str, p: Value) -> Value {
        let r = self.request(method, p);
        assert_eq!(r["ok"], true, "{method}: {:?}", r["error"]);
        r["result"].clone()
    }
    fn err(&mut self, method: &str, p: Value, code: &str) {
        let r = self.request(method, p);
        assert_eq!(r["ok"], false, "{method}");
        assert_eq!(r["error"]["code"], code, "{method}");
    }
    fn event(&self, name: &str) -> bool {
        self.events.iter().any(|e| e["event"] == name)
    }
    fn close(&mut self) {
        self.input.take();
        let end = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success());
                break;
            }
            assert!(
                std::time::Instant::now() < end,
                "daemon did not exit after stdin EOF"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        if self.child.try_wait().unwrap().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn config(s: &TestServer, password: &str) -> Value {
    json!({"url":s.url(),"token":TEST_TOKEN,"device_name":"contract device","password":password})
}

#[test]
fn csharp_methods_dispatch() {
    let codec = include_str!("../../SsyncWinApp/src/SsyncWinCore/NdjsonCodec.cs");
    let list = codec
        .split_once("AllMethods =")
        .unwrap()
        .1
        .split_once("};")
        .unwrap()
        .0;
    let methods: BTreeSet<_> = list.split('"').skip(1).step_by(2).collect();
    let client = include_str!("../../SsyncWinApp/src/SsyncWinCore/DaemonClient.cs");
    let calls: BTreeSet<_> = client
        .lines()
        .filter_map(|line| {
            if line.contains("NdjsonCodec.EncodeSessionKeyRequest(") {
                return Some(
                    codec
                        .split_once("w.WriteString(\"method\", \"")?
                        .1
                        .split_once('"')?
                        .0,
                );
            }
            let (prefix, rest) = line.split_once("(\"")?;
            if !prefix.ends_with("RawAsync")
                && !prefix.contains("CallAsync<")
                && !prefix.ends_with("new DaemonRequest")
            {
                return None;
            }
            Some(rest.split_once('"')?.0)
        })
        .collect();
    assert_eq!(calls, methods);
    let dir = tempfile::tempdir().unwrap();
    let mut c = Client::open(&dir.path().join("state"));
    for method in methods {
        if method == "shutdown" {
            continue;
        }
        let r = c.request(method, json!({}));
        assert_ne!(r["error"]["code"], "unknown_method", "{method}");
        assert_ne!(r["error"]["code"], "internal", "{method}");
    }
    c.err("not_a_method", json!({}), "unknown_method");
    assert_eq!(c.call("shutdown", json!({}))["ok"], true);
    c.close();
}

#[test]
fn pairing_status_and_quota_over_stdio() {
    let server = TestServer::start().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let pw = "pairing passphrase";
    let mut owner = Client::open(&tmp.path().join("owner"));
    let mut joiner = Client::open(&tmp.path().join("joiner"));
    owner.call("init_vault", config(&server, pw));
    assert!(owner.call("server_stats", json!({}))["quota_bytes"].is_null());
    server.set_quota(Some((2048, 512)));
    let stats = owner.call("server_stats", json!({}));
    assert_eq!(stats["quota_bytes"], 2048);
    assert_eq!(stats["used_bytes"], 512);
    owner.err(
        "create_device_pairing",
        json!({"ttl_seconds":0}),
        "invalid_argument",
    );
    let pairing = owner.call(
        "create_device_pairing",
        json!({"role":"ro","ttl_seconds":60}),
    );
    let width = pairing["width"].as_u64().unwrap() as usize;
    let modules = pairing["modules"].as_array().unwrap();
    assert_eq!(modules.len(), width * width);
    assert!(modules.iter().any(|m| m == true) && modules.iter().any(|m| m == false));
    assert!(
        pairing["uri"]
            .as_str()
            .unwrap()
            .starts_with("ssync://pair?")
    );
    let params = json!({"pairing_uri":pairing["uri"],"device_name":"another PC"});
    owner.err("join_with_pairing_uri", params.clone(), "invalid_argument");
    let claimed = joiner.call("join_with_pairing_uri", params);
    let id = &claimed["device_id"];
    assert_eq!(claimed["role"], "ro");
    assert!(claimed.get("token").is_none());
    assert_eq!(joiner.call("status", json!({}))["vault_state"], "locked");
    joiner.err(
        "unlock_password",
        json!({"password":"wrong"}),
        "wrong_password",
    );
    joiner.call("unlock_password", json!({"password":pw}));
    joiner.call("sync_now", json!({}));
    assert!(
        joiner.call("status", json!({}))["last_sync_at_ms"]
            .as_i64()
            .unwrap()
            > 0
    );
    let list = joiner.call("list_devices", json!({}));
    let dev = &list["devices"][0];
    assert_eq!(&dev["device_id"], id);
    assert_eq!(dev["name"], "another PC");
    assert_eq!(dev["is_current"], true);
    assert_eq!(dev["revocable"], false);
    assert!(dev["last_sync_at_ms"].as_u64().unwrap() > 0);
    joiner.err("revoke_device", json!({"device_id":id}), "invalid_argument");
    joiner.call("lock", json!({}));
    assert!(joiner.call("status", json!({}))["last_sync_at_ms"].is_null());
    joiner.call("unlock_password", json!({"password":pw}));
    assert!(joiner.call("status", json!({}))["last_sync_at_ms"].is_u64());
    assert_eq!(
        owner.call("revoke_device", json!({"device_id":id}))["revoked"],
        true
    );
    assert_eq!(owner.call("list_devices", json!({}))["devices"], json!([]));
    joiner.err("list_devices", json!({}), "unauthorized");
    owner.close();
    joiner.close();
}

#[test]
fn configured_two_way_folders_run_manually_and_only_tick_unlocked() {
    let server = TestServer::start().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().canonicalize().unwrap();
    let state = path.join("state");
    let local = path.join("local");
    std::fs::create_dir(&local).unwrap();
    let pw = "folder passphrase";
    let mut c = Client::open(&state);
    c.err("list_sync_folders", json!({}), "not_configured");
    c.call("init_vault", config(&server, pw));
    let remote = c.call(
        "create_folder",
        json!({"parent_id":ssync_core::ROOT_ID,"name":"work"}),
    )["id"]
        .clone();
    c.err(
        "upsert_sync_folder",
        json!({"id":"private","local_path":path,"remote_path":"/work"}),
        "invalid_argument",
    );
    let pair = json!({"id":"work","local_path":local,"remote_path":"/work","interval_secs":1,"enabled":false});
    c.call("upsert_sync_folder", pair);
    c.err(
        "upsert_sync_folder",
        json!({"id":"overlap","local_path":local,"remote_path":"/"}),
        "folder_sync_overlap",
    );
    let list = c.call("list_sync_folders", json!({}));
    let folder = &list["folders"][0];
    assert_eq!(folder["id"], "work");
    assert_eq!(folder["remote_path"], "/work");
    assert_eq!(folder["two_way"], true);
    assert_eq!(folder["interval_secs"], 1);
    assert_eq!(folder["enabled"], false);
    c.err("run_sync_folder", json!({"id":"work"}), "invalid_argument");
    std::fs::write(local.join("upload.txt"), b"local payload").unwrap();
    std::fs::write(local.join(".ssyncignore"), b".ssyncignore\nignored.txt\n").unwrap();
    std::fs::write(local.join("ignored.txt"), b"ignore me").unwrap();
    let source = path.join("remote.txt");
    std::fs::write(&source, b"remote payload").unwrap();
    c.call(
        "upload_file",
        json!({"local_path":source,"parent_id":remote,"job_id":"remote"}),
    );
    c.call(
        "set_sync_folder_enabled",
        json!({"id":"work","enabled":true}),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    let result = loop {
        let r = c.request("run_sync_folder", json!({"id":"work"}));
        if r["ok"] == true {
            break r["result"].clone();
        }
        assert_eq!(r["error"]["code"], "folder_sync_busy");
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(result["downloaded_added"].as_u64().unwrap() <= 1);
    assert!(result["uploaded_added"].as_u64().unwrap() <= 1);
    assert_eq!(
        std::fs::read(local.join("remote.txt")).unwrap(),
        b"remote payload"
    );
    assert_eq!(
        c.call("list_children", json!({"parent_id":remote}))["total"],
        2
    );
    let list = c.call("list_sync_folders", json!({}));
    assert!(list["folders"][0]["last_sync_at_ms"].is_u64());
    assert!(list["folders"][0]["last_status"].is_string());
    c.call("lock", json!({}));
    c.err("run_sync_folder", json!({"id":"work"}), "locked");

    let mut peer = Client::open(&path.join("peer"));
    peer.call("configure_and_join", config(&server, pw));
    std::fs::write(&source, b"during lock").unwrap();
    peer.call(
        "upload_file",
        json!({"local_path":source,"parent_id":remote,"relative_path":"next.txt","job_id":"next"}),
    );
    std::thread::sleep(Duration::from_millis(1200));
    assert!(!local.join("next.txt").exists());
    c.call("unlock_password", json!({"password":pw}));
    wait_for_folder_file(&local.join("next.txt"));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let r = c.request("remove_sync_folder", json!({"id":"work"}));
        if r["ok"] == true {
            break;
        }
        assert_eq!(r["error"]["code"], "folder_sync_busy");
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(c.call("list_sync_folders", json!({}))["folders"], json!([]));
    assert_eq!(
        std::fs::read(local.join("next.txt")).unwrap(),
        b"during lock"
    );
    peer.close();
    c.close();
}

fn wait_for_folder_file(path: &Path) {
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    while !path.is_file() {
        assert!(
            std::time::Instant::now() < deadline,
            "folder sync did not produce {path:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn lifecycle_and_operations_over_stdio() {
    let server = TestServer::start().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().canonicalize().unwrap();
    let state = path.join("state");
    let source = path.join("note.txt");
    let output = path.join("out");
    let import = path.join("input");
    std::fs::write(&source, b"contract plaintext marker").unwrap();
    std::fs::create_dir(&output).unwrap();
    std::fs::create_dir(&import).unwrap();
    std::fs::write(import.join("other.txt"), b"folder import").unwrap();
    let empty = path.join("empty");
    std::fs::create_dir(&empty).unwrap();
    let pw = "first passphrase";
    let next = "changed passphrase";
    let root = ssync_core::ROOT_ID;
    let mut c = Client::open(&state);
    assert_eq!(c.call("status", json!({}))["vault_state"], "not_configured");
    assert_eq!(
        c.call("probe_server", config(&server, pw))["vault_initialized"],
        false
    );
    let init = c.call("init_vault", config(&server, pw));
    assert_eq!(init["unconfirmed"], false);
    assert!(ssync_format::RecoveryKey::parse(init["recovery_key"].as_str().unwrap()).is_ok());
    assert_eq!(
        c.call("status", json!({}))["device_name"],
        "contract device"
    );
    assert!(c.event("state_changed"));
    let sub = c.call("create_folder", json!({"parent_id":root,"name":"sub"}))["id"].clone();
    let empty_check = c.call(
        "check_upload_conflicts",
        json!({"local_paths":[empty],"parent_id":root}),
    );
    assert_eq!(empty_check["items"][0]["kind"], "dir");
    let empty_result = c.call(
        "upload_file",
        json!({"local_path":empty,"relative_path":"empty","parent_id":root,"job_id":"directory"}),
    );
    assert_eq!(empty_result["node"]["kind"], "dir");
    let up = c.call(
        "upload_file",
        json!({"local_path":source,"parent_id":root,"job_id":"direct","thumbnails":false}),
    );
    assert_eq!(up["status"], "uploaded");
    let id = up["node"]["id"].clone();
    assert_eq!(
        c.call("read_file_range", json!({"id":id,"offset":0,"length":8}))["data_b64"],
        "Y29udHJhY3Q="
    );
    let check = c.call(
        "check_upload_conflicts",
        json!({"local_paths":[source],"parent_id":root,"sync":true}),
    );
    assert_eq!(check["conflicts"][0]["existing"]["id"], id);
    assert_eq!(
        c.call("move_nodes", json!({"ids":[id],"target_parent_id":sub}))["moved_count"],
        1
    );
    assert_eq!(
        c.call("rename_node", json!({"id":id,"new_name":"renamed.txt"}))["name"],
        "renamed.txt"
    );
    c.call("set_pinned", json!({"id":id,"pinned":true}));
    assert_eq!(c.call("list_pins", json!({}))["total"], 1);
    c.call("pin_download_step", json!({"max_bytes":1048576}));
    assert_eq!(
        c.call(
            "export_nodes",
            json!({"ids":[sub],"dest_dir":output,"job_id":"copy"})
        )["exported_files"],
        1
    );
    assert_eq!(
        std::fs::read(output.join("sub/renamed.txt")).unwrap(),
        b"contract plaintext marker"
    );
    assert_eq!(
        c.call(
            "import_folder",
            json!({"local_path":import,"remote_dir":"/imported","jobs":2,"thumbnails":false})
        )["imported_files"],
        1
    );
    assert!(c.event("upload_progress") && c.event("export_progress") && c.event("sync_update"));
    assert_eq!(c.call("gc_capabilities", json!({}))["exact_discard"], true);
    assert_eq!(
        c.call("gc_declare_pending", json!({}))["pending"],
        Value::Null
    );
    c.call("gc_live_preview", json!({}));
    server
        .store()
        .set_storage_features(Some(ssync_net::StorageFeatures {
            checkpoint: true,
            max_checkpoint_bytes: Some(16 << 20),
            gc: Some(ssync_net::GcMode::Plan),
        }));
    assert_eq!(c.call("storage_features", json!({}))["gc"], "plan");
    assert_eq!(
        c.call("publish_checkpoint", json!({}))["outcome"],
        "published"
    );
    assert_eq!(c.call("gc_declare_fresh", json!({}))["state"], "report");
    c.err(
        "gc_declare_discard_exact",
        json!({"scope":"missing"}),
        "invalid_argument",
    );
    assert_eq!(
        c.call("gc_declare_inspect_mismatch_v1", json!({}))["record"],
        Value::Null
    );
    assert_eq!(
        c.call("managed_sweep_preview", json!({}))["supported"],
        false
    );
    let manifest = json!({"manifest":"aa".repeat(32)});
    assert_eq!(
        c.call("managed_sweep_confirm", manifest.clone())["outcome"],
        "unsupported"
    );
    assert_eq!(
        c.call("managed_sweep_pending", json!({}))["items"][0]["manifest"],
        manifest["manifest"]
    );
    assert_eq!(c.call("managed_sweep_cancel", manifest)["cancelled"], true);
    assert_eq!(c.call("server_stats", json!({}))["vault_initialized"], true);
    assert_eq!(
        c.call("update_connection", config(&server, pw))["device_name"],
        "contract device"
    );
    c.call(
        "change_password",
        json!({"current_password":pw,"new_password":next}),
    );
    let recovery =
        c.call("rotate_recovery_key", json!({"current_password":next}))["recovery_key"].clone();
    let session = c.call("export_session_key", json!({}))["session_key_b64"].clone();
    let job = c.call(
        "transfer_enqueue",
        json!({"local_path":source,"parent_id":sub,"name":"queued.txt"}),
    );
    let job_id = job["id"].clone();
    c.call("set_active_folder", json!({"folder_id":sub}));
    assert_eq!(c.call("active_folder", json!({}))["folder_id"], sub);
    c.call(
        "set_transfer_policy",
        json!({"paused":true,"wifi_lan_only":false,"windows":[]}),
    );
    assert_eq!(
        c.call("transfer_policy_block", json!({}))["block"],
        "paused"
    );
    assert_eq!(c.call("lock", json!({}))["locked"], true);
    let locked = c.call("status", json!({}));
    assert_eq!(locked["vault_state"], "locked");
    assert_eq!(locked["mounted"], false);
    assert!(locked["server_url"].is_null() && locked["storage"].is_null());
    c.err("list_children", json!({"parent_id":root}), "locked");
    c.close();
    let mut c = Client::open(&state);
    c.err(
        "unlock_password",
        json!({"password":next,"auto_mount":false,"mount_mode":"nfs"}),
        "invalid_argument",
    );
    c.err("unlock_password", json!({"password":pw}), "wrong_password");
    assert_eq!(
        c.call(
            "unlock_password",
            json!({"password":next,"mount_mode":"drive","mount_path":"R:","auto_mount":false})
        )["mounted"],
        false
    );
    assert_eq!(c.call("transfer_list", json!({}))["jobs"][0]["id"], job_id);
    c.call("transfer_cancel", json!({"job_id":job_id}));
    c.call("transfer_resume", json!({"job_id":job_id}));
    assert_eq!(
        c.call("transfer_run_queue", json!({"max_jobs":4}))["done"],
        1
    );
    assert!(c.event("durable_transfers_changed") && c.event("durable_transfer_progress"));
    c.call("transfer_remove", json!({"job_id":job_id}));

    // Trash & Version History RPC parity over stdio
    assert_eq!(
        c.call("version_history_limit", json!({}))["max_versions"],
        5
    );
    assert_eq!(
        c.call("set_version_history_limit", json!({"max_versions":10}))["max_versions"],
        10
    );
    let source_v2 = path.join("renamed.txt");
    std::fs::write(&source_v2, b"second revision plaintext").unwrap();
    let up_v2 = c.call(
        "upload_file",
        json!({"local_path":source_v2,"parent_id":sub,"job_id":"rev2","conflict_policy":"overwrite","thumbnails":false}),
    );
    assert_eq!(up_v2["status"], "overwritten");
    let versions = c.call("list_node_versions", json!({"id":id}));
    assert_eq!(versions["max_versions"], 10);
    let version_items = versions["items"].as_array().unwrap();
    assert!(version_items.len() >= 2);
    let old_seq = version_items
        .iter()
        .find(|v| v["is_current_head"] == false)
        .unwrap()["version_seq"]
        .as_u64()
        .unwrap();
    let preview = c.call(
        "read_node_version_preview",
        json!({"id":id,"version_seq":old_seq,"max_bytes":8}),
    );
    assert_eq!(preview["data_b64"], "Y29udHJhY3Q=");
    let exported_ver = output.join("restored_v1.txt");
    c.call(
        "export_node_version",
        json!({"id":id,"version_seq":old_seq,"dest_path":exported_ver}),
    );
    assert_eq!(
        std::fs::read(&exported_ver).unwrap(),
        b"contract plaintext marker"
    );
    let restored = c.call(
        "restore_node_version",
        json!({"id":id,"version_seq":old_seq}),
    );
    assert_eq!(restored["id"], id);
    assert_eq!(
        c.call("trash_nodes", json!({"ids":[id]}))["trashed_count"],
        1
    );
    assert_eq!(c.call("status", json!({}))["trash_count"], 1);
    assert_eq!(c.call("list_trash", json!({}))["total"], 1);
    assert_eq!(
        c.call("restore_trash_nodes", json!({"ids":[id]}))["items"][0]["id"],
        id
    );
    assert_eq!(c.call("status", json!({}))["trash_count"], 0);
    assert_eq!(
        c.call("trash_nodes", json!({"ids":[id]}))["trashed_count"],
        1
    );
    assert_eq!(
        c.call("purge_trash_nodes", json!({"ids":[id]}))["purged_count"],
        1
    );
    let deleted = c.call("list_deleted_nodes", json!({"query":"renamed"}));
    assert!(deleted["total"].as_u64().unwrap() >= 1);
    let revived = c.call(
        "restore_node_version",
        json!({"id":id,"version_seq":old_seq}),
    );
    assert_eq!(revived["id"], id);
    c.call("trash_nodes", json!({"ids":[id]}));
    assert_eq!(c.call("empty_trash", json!({}))["emptied_count"], 1);
    let revived_again = c.call(
        "restore_node_version",
        json!({"id":id,"version_seq":old_seq}),
    );
    assert_eq!(revived_again["id"], id);

    assert_eq!(
        c.call("delete_nodes", json!({"ids":[id]}))["deleted_count"],
        1
    );
    c.call("lock", json!({}));
    c.call("unlock_recovery_key", json!({"recovery_key":recovery}));
    c.call("lock", json!({}));
    c.call("unlock_session_key", json!({"session_key_b64":session}));
    c.close();
    for entry in std::fs::read_dir(&state).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() {
            let bytes = std::fs::read(entry.path()).unwrap();
            assert!(!bytes.starts_with(b"SQLite format 3"));
            assert!(!bytes.windows(25).any(|b| b == b"contract plaintext marker"));
        }
    }
    let mut joiner = Client::open(&path.join("joiner"));
    assert!(
        joiner.call("configure_and_join", config(&server, next))["head_seq"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(
        joiner.call("list_children", json!({"parent_id":root}))["total"]
            .as_u64()
            .unwrap()
            >= 2
    );
    joiner.call("reset", json!({}));
    assert_eq!(
        joiner.call("status", json!({}))["vault_state"],
        "not_configured"
    );
    joiner.close();
}

#[cfg(windows)]
#[test]
#[ignore = "requires a real WinFsp installation and a free drive letter"]
fn winfsp_mount_modes_and_restart() {
    let server = TestServer::start().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().canonicalize().unwrap();
    let state = path.join("state");
    let folder = path.join("mounted");
    let folder_text = folder
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_owned();
    let drive = ('D'..='Z')
        .rev()
        .map(|c| format!("{c}:"))
        .find(|s| !Path::new(&format!("{s}\\")).exists())
        .unwrap();
    let mut c = Client::open(&state);
    c.call("init_vault", config(&server, "test passphrase"));
    let mounted = c.call("mount", json!({"mount_mode":"drive","mount_path":drive}));
    assert_eq!(mounted["mount_path"], drive);
    assert_eq!(mounted["mount_mode"], "drive");
    assert!(Path::new(&format!("{drive}\\")).is_dir());
    assert!(c.event("mount_changed"));
    c.err(
        "mount",
        json!({"mount_mode":"drive","mount_path":drive}),
        "already_mounted",
    );
    c.call("unmount", json!({}));
    c.close();
    let mut c = Client::open(&state);
    let mounted = c.call("unlock_password",json!({"password":"test passphrase","mount_mode":"folder","mount_path":folder_text,"auto_mount":true}));
    assert_eq!(mounted["mount_path"], folder_text);
    let file = folder.join("staged.txt");
    let mut out = std::fs::File::create(&file).unwrap();
    out.write_all(b"first ").unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    out.write_all(b"second").unwrap();
    c.err("unmount", json!({}), "conflict");
    drop(out);
    c.call("flush_uploads", json!({}));
    assert_eq!(std::fs::read(file).unwrap(), b"first second");
    c.call("lock", json!({}));
    assert!(!folder.exists());
    c.close();
}

#[test]
fn lock_and_eof_abort_a_held_http_exchange() {
    use std::{io::Read, net::TcpListener, time::Instant};
    let server = TestServer::start().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let mut c = Client::open(&state);
    c.call("init_vault", config(&server, "test passphrase"));
    for eof in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let update = c.send(
            "update_connection",
            json!({"url":format!("http://{}",listener.local_addr().unwrap()),
            "token":TEST_TOKEN,"device_name":"must not publish"}),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("{e}"),
            }
        };
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut request = BufReader::new(&mut socket);
        let mut line = String::new();
        request.read_line(&mut line).unwrap();
        assert!(line.starts_with("GET /v1/stats "));
        while line != "\r\n" {
            line.clear();
            assert_ne!(request.read_line(&mut line).unwrap(), 0);
        }
        if eof {
            c.close();
        } else {
            let lock = c.send("lock", json!({}));
            assert_eq!(
                c.receive(lock, Duration::from_secs(3))["result"]["locked"],
                true
            );
            assert_eq!(c.receive(update, Duration::from_secs(3))["ok"], false);
            c.call("unlock_password", json!({"password":"test passphrase"}));
            assert_eq!(
                c.call("status", json!({}))["device_name"],
                "contract device"
            );
        }
        assert!(match request.read(&mut [0]) {
            Ok(0) => true,
            Err(e) => matches!(
                e.kind(),
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
            ),
            _ => false,
        });
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}
