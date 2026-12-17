use super::*;

#[test]
fn local_fixed_reader_hit_after_removal_counts_for_eviction() {
    for removed in [false, true] {
        let (f, v) = Fixture::configured();
        let a = f.info(b"a", None);
        let b = f.info(b"b", None);
        let a_path = f.blob_path(a.chunk_id(0).unwrap());
        let b_path = f.blob_path(b.chunk_id(0).unwrap());
        let seq = f.append(vec![file(1, 0, "a", a), file(2, 0, "b", b)]);
        v.sync_now().unwrap();
        let r = v.open_file(text(1)).unwrap();
        assert_eq!(r.read(0, 1).unwrap(), b"a");
        assert_eq!(v.read_file(text(2), 0, 1).unwrap(), b"b");
        f.append(vec![if removed {
            Op::remove(id(1), seq)
        } else {
            dir(3, 0, "unrelated")
        }]);
        v.sync_now().unwrap();
        let gets = f.remote.call_count(ssync_net::CallKind::GetBlob);
        assert_eq!(r.read(0, 1).unwrap(), b"a");
        assert_eq!(f.remote.call_count(ssync_net::CallKind::GetBlob), gets);
        let freed = v.evict_cache(1).unwrap();
        assert_eq!(freed, 42);
        assert!(
            a_path.exists(),
            "completed local hit lost (removed={removed})"
        );
        assert!(!b_path.exists());
    }
}

#[test]
fn configure_stores_the_request_base() {
    use ssync_testserver::{TEST_TOKEN, TestServer};
    let f = Fixture::new();
    let server = TestServer::with_store(TEST_TOKEN, f.remote.clone()).unwrap();
    let v = Vault::open(
        f.tmp.path().join("data").to_str().unwrap().into(),
        f.tmp.path().join("cache").to_str().unwrap().into(),
    )
    .unwrap();
    let port = server.url().strip_prefix("http://127.0.0.1:").unwrap();
    let raw = [
        server.url().to_owned(),
        format!("http://127.000.000.001:{port}/v1"),
    ];
    for (i, input) in raw.into_iter().enumerate() {
        v.configure(input, TEST_TOKEN.into(), "review".into())
            .unwrap();
        if i == 0 {
            v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
                .unwrap();
        }
        assert_eq!(v.sync_now().unwrap().head_seq, 0);
        let stored: String = f
            .db()
            .query_row("SELECT url FROM config", [], |row| row.get(0))
            .unwrap();
        assert_eq!(stored, format!("{}/v1", server.url()), "stage {i}");
    }
}
