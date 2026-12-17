use axum::{Json, response::IntoResponse};
use serde_json::json;
use ssync_net::{HttpRemote, Remote, RemoteError};
use ssync_testserver::{TEST_TOKEN, TestServer};

#[test]
fn https_origin_does_not_fall_back_to_a_plaintext_listener() {
    use ssync_net::CallKind;
    let fixture = TestServer::start().unwrap();
    let addr = fixture.url().strip_prefix("http://").unwrap();
    let client = HttpRemote::new(&format!("https://{addr}"), TEST_TOKEN).unwrap();
    assert!(client.stats().is_err());
    assert_eq!(fixture.accepted_connections(), 1);
    assert_eq!(fixture.store().call_count(CallKind::Stats), 0);
}

#[test]
fn unread_representation_does_not_return_its_socket_to_the_pool() {
    let fixture = TestServer::start().unwrap();
    let remote = HttpRemote::new(fixture.url(), TEST_TOKEN).unwrap();
    // Complete headers, but the media type is wrong, so HttpRemote drops the
    // reply before asking the body reader for even its first byte.
    fixture.reply_once(vec![0; 64 * 1024].into_response());
    assert!(matches!(remote.log_head(), Err(RemoteError::Protocol(_))));
    assert_eq!(fixture.accepted_connections(), 1);
    assert_eq!(remote.log_head(), Ok(0));
    assert_eq!(fixture.accepted_connections(), 2);
    assert_eq!(remote.log_head(), Ok(0));
    assert_eq!(fixture.accepted_connections(), 2);
}

#[test]
fn log_head_requires_a_json_object() {
    let fixture = TestServer::start().unwrap();
    let remote = HttpRemote::new(fixture.url(), TEST_TOKEN).unwrap();
    fixture.reply_once(Json(json!([1])).into_response());
    assert!(matches!(remote.log_head(), Err(RemoteError::Protocol(_))));
}

#[test]
fn failed_blob_write_is_not_an_already_present_acknowledgement() {
    let fixture = TestServer::start().unwrap();
    let remote = HttpRemote::new(fixture.url(), TEST_TOKEN).unwrap();
    let id = blake3::hash(b"example");
    fixture.reply_once(
        Json(json!({"error": {"code": "insufficient_storage", "message": "disk full"}}))
            .into_response(),
    );
    let result = remote.put_blob(id.as_bytes(), b"example");
    assert_eq!(fixture.store().has_blob(id.as_bytes()), Ok(false));
    assert!(result.is_err(), "acknowledged unavailable blob: {result:?}");
}

#[test]
fn retry_refusal_does_not_disprove_a_previous_commit() {
    use ssync_net::RetryRemote;
    use ssync_testserver::Disconnect;
    use std::time::Duration;

    let fixture = TestServer::start().unwrap();
    let remote = RetryRemote::with_policy(
        HttpRemote::new(fixture.url(), TEST_TOKEN).unwrap(),
        1,
        Duration::ZERO,
        Duration::ZERO,
    );
    remote.create_vault(b"h").unwrap();
    let id = blake3::hash(b"b");
    let interrupt = || {
        // First dispatch commits but the response is lost. Before the retry,
        // access is revoked; this second dispatch cannot inspect the store.
        fixture.store().fail_after(1, 1, RemoteError::Unauthorized);
        fixture.disconnect_once(Disconnect::AfterDispatch);
    };
    interrupt();
    let blob = remote.put_blob(id.as_bytes(), b"b");
    assert_eq!(fixture.store().get_blob(id.as_bytes()), Ok(b"b".to_vec()));
    interrupt();
    let append = remote.append_log(&[1; 16], b"r", Some(0));
    assert_eq!(fixture.store().log_head(), Ok(1));
    assert!(
        matches!(blob, Err(RemoteError::Network(_)))
            && matches!(append, Err(RemoteError::Network(_))),
        "blob={blob:?}, append={append:?}"
    );
}

#[test]
fn memory_presence_probe_does_not_confirm_an_impossible_length() {
    let fixture = TestServer::start().unwrap();
    let remote = HttpRemote::new(fixture.url(), TEST_TOKEN).unwrap();
    let id = *blake3::hash(b"b").as_bytes();
    fixture.store().store_blob_unchecked(id, Vec::new());
    let http = remote.has_blob(&id);
    let memory = fixture.store().has_blob(&id);
    assert!(matches!(http, Err(RemoteError::Protocol(_))), "{http:?}");
    assert!(
        matches!(memory, Err(RemoteError::Protocol(_))),
        "memory={memory:?}, http={http:?}"
    );
}

#[test]
fn memory_and_http_classify_a_truncated_blob_consistently() {
    let fixture = TestServer::start().unwrap();
    let http = HttpRemote::new(fixture.url(), TEST_TOKEN).unwrap();
    let memory = fixture.store();
    let id = *blake3::hash(b"b").as_bytes();
    memory.store_blob_unchecked(id, vec![]);
    let over_http = http.get_blob(&id);
    let direct = memory.get_blob(&id);
    assert!(matches!(over_http, Err(RemoteError::Protocol(_))));
    assert!(
        matches!(direct, Err(RemoteError::Protocol(_))),
        "direct={direct:?}, HTTP={over_http:?}"
    );
}

#[test]
fn memory_and_http_reject_an_empty_record_in_a_page() {
    let fixture = TestServer::start().unwrap();
    let http = HttpRemote::new(fixture.url(), TEST_TOKEN).unwrap();
    let memory = fixture.store();
    memory.create_vault(b"header").unwrap();
    let seq = memory.append_log(&[1; 16], b"record", None).unwrap();
    memory.store_log_payload_unchecked(seq, vec![]).unwrap();
    let expected = http.read_log(0, 1, 0);
    assert!(matches!(expected, Err(RemoteError::Protocol(_))));
    let actual = memory.read_log(0, 1, 0);
    assert!(
        matches!(actual, Err(RemoteError::Protocol(_))),
        "{actual:?}"
    );
}

#[test]
fn disk_floor_is_an_unknown_write_outcome_even_through_retry() {
    use ssync_net::{CallKind, RetryRemote};
    use std::time::{Duration, Instant};
    let fixture = TestServer::start().unwrap();
    let remote = RetryRemote::with_policy(
        HttpRemote::new(fixture.url(), TEST_TOKEN).unwrap(),
        1,
        Duration::ZERO,
        Duration::ZERO,
    );
    let store = fixture.store();
    for kind in [
        CallKind::CreateVault,
        CallKind::ReplaceVault,
        CallKind::PutBlob,
        CallKind::AppendLog,
    ] {
        if kind == CallKind::ReplaceVault {
            store.create_vault(b"old").unwrap();
        }
        let before = store.call_count(kind);
        store.fail_after(0, 2, RemoteError::InsufficientStorage);
        let start = Instant::now();
        let result = match kind {
            CallKind::CreateVault => remote.create_vault(b"new"),
            CallKind::ReplaceVault => remote.replace_vault(b"new", &blake3::hash(b"old").to_hex()),
            CallKind::PutBlob => remote
                .put_blob(blake3::hash(b"b").as_bytes(), b"b")
                .map(drop),
            CallKind::AppendLog => remote.append_log(&[1; 16], b"r", None).map(drop),
            _ => unreachable!(),
        };
        assert!(
            matches!(result, Err(RemoteError::Network(_))),
            "{kind:?}: {result:?}"
        );
        let replayable = matches!(kind, CallKind::PutBlob | CallKind::AppendLog);
        assert_eq!(
            store.call_count(kind) - before,
            if replayable { 2 } else { 1 }
        );
        if replayable {
            assert!(
                start.elapsed() >= Duration::from_millis(100),
                "tight write retry on 507"
            );
        }
        store.fail_after(0, 0, RemoteError::InsufficientStorage);
    }
    assert_eq!(store.get_vault().unwrap().unwrap().bytes, b"old");
    assert_eq!(store.log_head(), Ok(0));
    assert!(store.blob_ids().is_empty());
}

#[test]
fn ambiguous_create_status_requests_readback() {
    let fixture = TestServer::start().unwrap();
    let remote = HttpRemote::new(fixture.url(), TEST_TOKEN).unwrap();
    // Model a committed create whose 201 is changed to 200 in transit.
    fixture.store().create_vault(b"example").unwrap();
    fixture.reply_once(().into_response());
    let result = remote.create_vault(b"example");
    assert_eq!(remote.get_vault().unwrap().unwrap().bytes, b"example");
    // A Network result is the HTTP layer's current signal for an uncertain
    // write; Protocol alone does not trigger create reconciliation.
    assert!(matches!(result, Err(RemoteError::Network(_))), "{result:?}");
}

#[test]
fn rate_limit_retry_resends_reads_only_over_http() {
    use ssync_net::{RateLimitRetry, RetryRemote};
    use std::time::Duration;
    let fixture = TestServer::start().unwrap();
    let remote = RetryRemote::with_policy(
        HttpRemote::new(fixture.url(), TEST_TOKEN).unwrap(),
        0,
        Duration::ZERO,
        Duration::ZERO,
    )
    .with_rate_limit_retry(RateLimitRetry {
        attempts: 1,
        max_wait: Duration::from_secs(1),
        budget: Duration::from_secs(1),
    });
    let refusal = |code: &str, after: &'static str| {
        (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            [("content-type", "application/json"), ("retry-after", after)],
            format!(r#"{{"error":{{"code":"{code}","message":"later"}}}}"#),
        )
            .into_response()
    };
    fixture.reply_once(refusal("rate_limited", "0"));
    assert_eq!(remote.log_head(), Ok(0));

    // An overridden reply performs nothing: a resend would store the blob.
    let id = blake3::hash(b"b");
    for code in ["rate_limited", "upload_busy"] {
        fixture.reply_once(refusal(code, "1"));
        assert_eq!(
            remote.put_blob(id.as_bytes(), b"b"),
            Err(RemoteError::RateLimited {
                code: code.into(),
                retry_after: Some(Duration::from_secs(1)),
            })
        );
        assert_eq!(fixture.store().has_blob(id.as_bytes()), Ok(false));
    }
    // The typed upload refusal still publishes the shared admission floor.
    assert!(!remote.upload_admission().unwrap().remaining().is_zero());
    fixture.reply_once(refusal("rate_limited", "0"));
    assert!(matches!(
        remote.append_log(&[3; 16], b"r", None),
        Err(RemoteError::RateLimited { .. })
    ));
    assert_eq!(fixture.store().log_head(), Ok(0));
}
