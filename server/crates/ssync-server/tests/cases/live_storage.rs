use super::*;
use std::fs;

#[tokio::test]
async fn damaged_blob_reads_evict_once_until_put() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    // Keep this a legacy loose-blob test: the pack path has its own scrub and
    // integrity cases because it is deliberately separate from loose damage.
    let bytes = vec![b'x'; 70 * 1024];
    let id = hash(&bytes);
    let route = format!("blobs/{id}");
    let path = dir
        .path()
        .join("blobs")
        .join(&id[..2])
        .join(&id[2..4])
        .join(&id);
    send(s.put(&route).body(bytes.clone()), 201).await;
    for (method, remove) in [(Method::HEAD, false), (Method::GET, true)] {
        if remove {
            fs::remove_file(&path).unwrap();
        } else {
            fs::write(&path, b"short").unwrap();
        }
        let read = || send(s.req(method.clone(), &route), 404);
        tokio::join!(read(), read());
        if !remove {
            assert!(!path.exists());
            assert_eq!(fs::read(path.with_extension("bad")).unwrap(), b"short");
        }
        assert_eq!(
            json_ok(
                s.post("blobs/missing")
                    .body(json!({"ids":[id]}).to_string()),
                200
            )
            .await,
            json!({"missing":[id]})
        );
        let stats = json_ok(s.get("stats"), 200).await;
        assert_eq!(stats["blob_count"], 0);
        assert_eq!(stats["blob_bytes"], 0);
        // Even if the file reappears it is absent until revalidated by PUT.
        fs::write(&path, &bytes).unwrap();
        error(s.get(&route), 404, "not_found").await;
        let retry = || send(s.put(&route).body(bytes.clone()), 200);
        tokio::join!(retry(), retry());
        let stats = json_ok(s.get("stats"), 200).await;
        assert_eq!(stats["blob_count"], 1);
        assert_eq!(stats["blob_bytes"], bytes.len());
    }
    s.stop().await;
}

#[tokio::test]
async fn restart_keeps_foreign_tmp_entries_and_recreates_missing_tmp() {
    let dir = tempdata();
    let tmp = dir.path().join("tmp");
    Running::start(dir.path()).await.stop().await;
    fs::remove_dir(&tmp).unwrap();
    Running::start(dir.path()).await.stop().await;
    fs::create_dir(tmp.join(".ssync-dir")).unwrap();
    fs::write(tmp.join(".ssync-dir/keep"), b"mine").unwrap();
    fs::write(tmp.join(".ssync-file"), b"old").unwrap();
    fs::write(tmp.join("keep"), b"mine").unwrap();
    let (child, _, _) =
        process::start(process::command(dir.path()).env("SSYNC_TOKENS", TOKEN)).await;
    process::signal(&child, "-TERM").await;
    let out = child.wait_with_output().await.unwrap();
    assert!(out.status.success());
    let log = String::from_utf8(out.stderr).unwrap();
    assert_eq!(log.lines().count(), 2);
    assert!(log.contains(".ssync-dir"));
    assert!(log.contains("keep"));
    assert!(!tmp.join(".ssync-file").exists());
    assert_eq!(fs::read(tmp.join("keep")).unwrap(), b"mine");
    assert_eq!(fs::read(tmp.join(".ssync-dir/keep")).unwrap(), b"mine");
}
