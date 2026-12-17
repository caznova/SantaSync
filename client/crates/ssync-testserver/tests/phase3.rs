use ssync_net::*;
use ssync_testserver::{Disconnect, TEST_RO_TOKEN, TEST_TOKEN, TestServer};
use std::{
    thread,
    time::{Duration, Instant},
};

#[test]
fn batch_round_trip_on_both_transports() {
    for h2c in [false, true] {
        let server = TestServer::start().unwrap();
        let remote = HttpRemote::new(server.url(), TEST_TOKEN)
            .unwrap()
            .with_h2c(h2c);
        let id = *blake3::hash(b"hello").as_bytes();
        assert!(remote.fetch_blobs_batch(&[]).unwrap().items.is_empty());
        assert_eq!(
            remote.put_blobs_batch(&[(id, &[])]),
            Err(RemoteError::TooLarge)
        );
        assert_eq!(
            remote.fetch_blobs_batch(&vec![id; 257]),
            Err(RemoteError::TooLarge)
        );
        assert_eq!(server.accepted_connections(), 0);
        let health = remote.health().unwrap();
        assert_eq!(health.protocol_revision, Some(3));
        assert!(health.has_capability("fetch_batch"));
        assert!(health.live.is_none());
        let batch = [(id, b"hello".as_slice()); 2];
        assert_eq!(
            remote.put_blobs_batch(&batch),
            Ok(BatchPutResult {
                created: 1,
                existing: 1,
                bytes_stored: 5
            })
        );
        let ro = HttpRemote::new(server.url(), TEST_RO_TOKEN)
            .unwrap()
            .with_h2c(h2c);
        assert_eq!(ro.put_blobs_batch(&batch), Err(RemoteError::Forbidden));
        let fetched = ro.fetch_blobs_batch(&[id, [0; 32], id]).unwrap();
        assert!(!fetched.truncated);
        assert_eq!(
            fetched.items,
            vec![
                BatchFetchItem {
                    id,
                    bytes: Some(b"hello".to_vec())
                },
                BatchFetchItem {
                    id: [0; 32],
                    bytes: None
                },
                BatchFetchItem {
                    id,
                    bytes: Some(b"hello".to_vec())
                }
            ]
        );
    }
}
#[test]
fn large_batch_refusal_is_observed_without_replay() {
    let server = TestServer::start().unwrap();
    let remote = HttpRemote::new(server.url(), TEST_RO_TOKEN).unwrap();
    let blob = vec![7; MAX_BLOB_BYTES];
    let frame = (*blake3::hash(&blob).as_bytes(), blob.as_slice());
    assert_eq!(
        remote.put_blobs_batch(&[frame; 2]),
        Err(RemoteError::Forbidden)
    );
    assert_eq!(server.accepted_connections(), 1);
    server.set_disk_full(true);
    let remote = HttpRemote::new(server.url(), TEST_TOKEN).unwrap();
    assert_eq!(
        remote.put_blobs_batch(&[frame; 2]),
        Err(RemoteError::InsufficientStorage)
    );
    assert_eq!(server.accepted_connections(), 2);
}
#[test]
fn a_long_poll_and_its_waking_append_share_one_h2c_connection() {
    let server = TestServer::with_idle_limit(Duration::from_millis(500)).unwrap();
    let remote = HttpRemote::new(server.url(), TEST_TOKEN)
        .unwrap()
        .with_h2c(true);
    remote.create_vault(b"h").unwrap();
    let reader = remote.clone();
    let waiter = thread::spawn(move || reader.wait_log(0, 10));
    let end = Instant::now() + Duration::from_secs(5);
    while server.store().call_count(CallKind::WaitLog) == 0 {
        assert!(Instant::now() < end);
        thread::yield_now();
    }
    thread::sleep(Duration::from_millis(600));
    assert_eq!(remote.append_log(&[1; 16], b"record", None), Ok(1));
    assert_eq!(waiter.join().unwrap(), Ok(1));
    assert_eq!(server.accepted_connections(), 1);
}
#[test]
fn retry_after_lost_batch_ack_reconciles_creation() {
    let server = TestServer::start().unwrap();
    let remote = RetryRemote::with_policy(
        HttpRemote::new(server.url(), TEST_TOKEN).unwrap(),
        1,
        Duration::ZERO,
        Duration::ZERO,
    );
    server.disconnect_once(Disconnect::AfterDispatch);
    let id = *blake3::hash(b"a").as_bytes();
    assert_eq!(
        remote.put_blobs_batch(&[(id, b"a")]),
        Ok(BatchPutResult {
            created: 0,
            existing: 1,
            bytes_stored: 0
        })
    );
}

#[test]
fn batch_fetch_rejects_corruption_and_nonprefix_frames() {
    use axum::response::IntoResponse;
    let s = TestServer::start().unwrap();
    let c = HttpRemote::new(s.url(), TEST_TOKEN).unwrap();
    let id = *blake3::hash(b"x").as_bytes();
    let reply = |status: u8, frame_id: BlobId, len: u32, data: &[u8], num: &'static str| {
        let mut frame = vec![status];
        frame.extend(frame_id);
        frame.extend(len.to_be_bytes());
        frame.extend(data);
        s.reply_once(
            (
                [
                    ("content-type", "application/vnd.ssync.blob-batch"),
                    ("x-ssync-batch-returned", num),
                ],
                frame,
            )
                .into_response(),
        );
        c.fetch_blobs_batch(&[id])
    };
    assert_eq!(reply(0, id, 1, b"y", "1"), Err(RemoteError::HashMismatch));
    for r in [
        reply(2, id, 0, b"", "1"),
        reply(1, id, 1, b"z", "1"),
        reply(0, id, 0, b"", "1"),
        reply(1, [0; 32], 0, b"", "1"),
        reply(0, id, 1, b"xz", "1"),
        reply(0, id, 1, b"x", "2"),
        reply(0, id, 1, b"x", "0"),
    ] {
        assert!(matches!(r, Err(RemoteError::Protocol(_))));
    }
    let frame = [vec![1], id.to_vec(), vec![0; 4]].concat();
    s.reply_once(
        (
            [
                ("content-type", "application/vnd.ssync.blob-batch"),
                ("x-ssync-batch-returned", "1"),
                ("x-ssync-batch-truncated", "true"),
            ],
            frame,
        )
            .into_response(),
    );
    assert!(matches!(
        c.fetch_blobs_batch(&[id, id]),
        Err(RemoteError::Protocol(_))
    ));
}

#[test]
fn batch_put_acknowledgements_match_distinct_payload_bounds() {
    use axum::response::IntoResponse;
    let s = TestServer::start().unwrap();
    let c = HttpRemote::new(s.url(), TEST_TOKEN).unwrap();
    let id = *blake3::hash(b"x").as_bytes();
    let larger = *blake3::hash(b"abc").as_bytes();
    for (created, existing, bytes_stored) in [(1, 1, 0), (1, 1, 2), (1, 1, 4), (2, 0, 2), (2, 0, 5)]
    {
        s.reply_once(axum::Json(serde_json::json!({"created":created,"existing":existing,"bytes_stored":bytes_stored})).into_response());
        assert!(matches!(
            c.put_blobs_batch(&[(id, b"x"), (larger, b"abc")]),
            Err(RemoteError::Protocol(_))
        ));
    }
    for (created, existing, bytes_stored) in [(0, 2, 0), (1, 1, 1), (1, 1, 3), (2, 0, 4)] {
        s.reply_once(axum::Json(serde_json::json!({"created":created,"existing":existing,"bytes_stored":bytes_stored})).into_response());
        assert_eq!(
            c.put_blobs_batch(&[(id, b"x"), (larger, b"abc")]),
            Ok(BatchPutResult {
                created,
                existing,
                bytes_stored
            })
        );
    }
    for (created, existing, bytes_stored) in [(u32::MAX, 2, 0), (2, 0, 1), (0, 2, 1), (1, 1, 3)] {
        s.reply_once(axum::Json(serde_json::json!({"created":created,"existing":existing,"bytes_stored":bytes_stored})).into_response());
        assert!(matches!(
            c.put_blobs_batch(&[(id, b"x"), (id, b"x")]),
            Err(RemoteError::Protocol(_))
        ));
    }
}
#[test]
fn batch_refusals_are_scoped_to_their_endpoint_contract() {
    use axum::response::IntoResponse;
    let server = TestServer::start().unwrap();
    let client = HttpRemote::new(server.url(), TEST_TOKEN).unwrap();
    let id = *blake3::hash(b"x").as_bytes();
    for (code, expected) in [
        ("insufficient_storage", Ok(RemoteError::InsufficientStorage)),
        ("sweep_full", Err(())),
        ("log_full", Err(())),
    ] {
        server.reply_once(
            (
                axum::http::StatusCode::INSUFFICIENT_STORAGE,
                [("content-type", "application/json")],
                format!(r#"{{"error":{{"code":"{code}","message":"no"}}}}"#),
            )
                .into_response(),
        );
        let result = client.put_blobs_batch(&[(id, b"x")]);
        match expected {
            Ok(error) => assert_eq!(result, Err(error)),
            Err(()) => assert!(matches!(result, Err(RemoteError::Protocol(_)))),
        }
    }
    server.reply_once(
        (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            [("content-type", "application/json")],
            r#"{"error":{"code":"rate_limited","message":"later"}}"#,
        )
            .into_response(),
    );
    assert!(matches!(
        client.fetch_blobs_batch(&[id]),
        Err(RemoteError::Protocol(_))
    ));
    server.reply_once(
        (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            [("content-type", "application/json"), ("retry-after", "2")],
            r#"{"error":{"code":"rate_limited","message":"later"}}"#,
        )
            .into_response(),
    );
    assert_eq!(
        client.fetch_blobs_batch(&[id]),
        Err(RemoteError::RateLimited {
            code: "rate_limited".into(),
            retry_after: Some(Duration::from_secs(2)),
        })
    );
}

#[test]
fn framed_capability_and_response_budget() {
    let s = TestServer::start().unwrap();
    let c = HttpRemote::new(s.url(), TEST_TOKEN).unwrap().with_h2c(true);
    let blob = vec![9; MAX_BLOB_BYTES_FRAMED];
    let id = *blake3::hash(&blob).as_bytes();
    assert_eq!(c.put_blob(&id, &blob), Err(RemoteError::TooLarge));
    assert_eq!(
        c.put_blobs_batch(&[(id, &blob)]),
        Err(RemoteError::TooLarge)
    );
    assert!(c.stats().unwrap().has_capability("blob_16m_framed"));
    assert_eq!(c.put_blob(&id, &blob), Ok(PutOutcome::Created));
    assert_eq!(c.get_blob(&id).unwrap(), blob);
    let r = c.fetch_blobs_batch(&[id, id]).unwrap();
    assert!(r.truncated);
    assert_eq!(r.items.len(), 1);
    assert_eq!(r.items[0].bytes.as_ref(), Some(&blob));
}

/// C1 review S2: truncation that lands on a *distinct* present blob. Two
/// maximum framed blobs: the second frame (`37 + MAX`) exceeds the response
/// budget while the remaining budget is still at least `37`, the window where
/// the next frame's length cannot be inferred from a returned duplicate. The
/// valid prefix must be kept and the documented recovery (re-fetch the tail)
/// must complete it, on both transports.
#[test]
fn truncation_on_a_distinct_present_blob_keeps_the_valid_prefix() {
    for h2c in [false, true] {
        let s = TestServer::start().unwrap();
        let c = HttpRemote::new(s.url(), TEST_TOKEN).unwrap().with_h2c(h2c);
        assert!(c.stats().unwrap().has_capability("blob_16m_framed"));
        let first = vec![7; MAX_BLOB_BYTES_FRAMED];
        let second = vec![5; MAX_BLOB_BYTES_FRAMED];
        let (a, b) = (
            *blake3::hash(&first).as_bytes(),
            *blake3::hash(&second).as_bytes(),
        );
        assert_ne!(a, b);
        assert_eq!(c.put_blob(&a, &first), Ok(PutOutcome::Created));
        assert_eq!(c.put_blob(&b, &second), Ok(PutOutcome::Created));

        let r = c.fetch_blobs_batch(&[a, b]).unwrap();
        assert!(r.truncated, "the second frame does not fit the budget");
        assert_eq!(r.items.len(), 1, "the valid prefix is kept: {r:?}");
        assert_eq!(r.items[0].id, a);
        assert_eq!(r.items[0].bytes.as_deref(), Some(first.as_slice()));

        // Documented recovery: re-fetch exactly the unreturned tail.
        let tail = c.fetch_blobs_batch(&[b]).unwrap();
        assert!(!tail.truncated);
        assert_eq!(tail.items.len(), 1);
        assert_eq!(tail.items[0].id, b);
        assert_eq!(tail.items[0].bytes.as_deref(), Some(second.as_slice()));

        // Order matters: the same pair reversed truncates after the other blob.
        let r = c.fetch_blobs_batch(&[b, a]).unwrap();
        assert!(r.truncated);
        assert_eq!(r.items.len(), 1);
        assert_eq!(r.items[0].id, b);
    }
}
