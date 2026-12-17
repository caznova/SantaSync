use super::*;

#[test]
fn partial_restore_credit_meets_target_without_evicting_a_healthy_blob() {
    let (f, v) = Fixture::configured();
    let mut paths = Vec::new();
    for n in 1..=3 {
        let info = f.info(&[n as u8], None);
        paths.push(f.blob_path(info.chunk_id(0).unwrap()));
        f.append(vec![file(n, 0, "photo", info)]);
    }
    v.sync_now().unwrap();
    for n in 1..=3 {
        v.read_file(text(n), 0, 1).unwrap();
    }
    // Rename into each shard: a changed directory entry triggers inventory.
    for path in &paths[..2] {
        let temp = f.tmp.path().join("partial");
        std::fs::write(&temp, [0; 17]).unwrap();
        std::fs::rename(temp, path).unwrap();
    }
    let other_name = f.tmp.path().join("external-link");
    std::fs::hard_link(&paths[1], &other_name).unwrap();
    assert_eq!(v.evict_cache(17).unwrap(), 17);
    assert!(!paths[0].exists() && !paths[1].exists());
    assert!(paths[2].exists() && other_name.exists());
}

#[test]
fn all_never_read_restores_precede_a_delivered_hit_across_eviction_pages() {
    let (f, v) = Fixture::configured();
    let info = f.info(b"h", None);
    let hot = f.blob_path(info.chunk_id(0).unwrap());
    f.append(vec![file(1, 0, "hot", info)]);
    v.sync_now().unwrap();
    assert_eq!(v.read_file(text(1), 0, 1).unwrap(), b"h");
    let mut total = 0;
    for _ in 0..129 {
        let id = f.info(b"r", None).chunk_id(0).unwrap();
        let path = f.blob_path(id);
        let blob = f.remote.get_blob(&id).unwrap();
        total += blob.len() as u64;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, blob).unwrap();
    }
    assert_eq!(v.evict_cache(total).unwrap(), total);
    assert!(
        hot.exists(),
        "inventory promoted an unread restore over a real use"
    );
}

#[test]
fn lock_during_a_failed_http_get_stops_transport_retries() {
    use std::{
        io::{BufRead, BufReader},
        net::{TcpListener, TcpStream},
        thread,
    };
    let peer = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = peer.local_addr().unwrap();
    let (f, setup) = Fixture::configured();
    setup
        .configure(format!("http://{addr}"), TOKEN.into(), "dev".into())
        .unwrap();
    drop(setup);
    let v = Vault::open(
        f.tmp.path().join("data").display().to_string(),
        f.tmp.path().join("cache").display().to_string(),
    )
    .unwrap();
    v.unlock_with_session_key(SECRETS.1.as_bytes().to_vec())
        .unwrap();
    thread::scope(|s| {
        let vault = &v;
        let server = s.spawn(move || {
            let mut attempts = 0;
            loop {
                let (stream, _) = peer.accept().unwrap();
                let mut line = String::new();
                if BufReader::new(stream.try_clone().unwrap())
                    .read_line(&mut line)
                    .unwrap()
                    == 0
                {
                    break; // wakeup after the sync joined
                }
                assert!(line.starts_with("GET /v1/vault "));
                attempts += 1;
                vault.lock().unwrap();
                drop(stream); // failed read; a retry would start strictly after lock
            }
            attempts
        });
        let result = v.sync_now();
        drop(TcpStream::connect(addr).unwrap());
        assert_eq!(result, Err(ssync_core::SsyncError::Locked));
        assert_eq!(server.join().unwrap(), 1);
    });
}
