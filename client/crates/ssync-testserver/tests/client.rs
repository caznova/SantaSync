use axum::{
    Json,
    body::Body,
    response::{IntoResponse, Response},
};
use serde_json::json;
use ssync_net::*;
use ssync_testserver::{TEST_TOKEN, TestServer};
use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

fn setup() -> (TestServer, HttpRemote) {
    let s = TestServer::start().unwrap();
    let c = HttpRemote::new(s.url(), TEST_TOKEN).unwrap();
    (s, c)
}

#[test]
fn stats_blobs_headers_and_tampering() {
    let (s, c) = setup();
    let mut expected = s.store().stats().unwrap();
    expected.capabilities.push("h2".into()); // The listener supplies the transport capability.
    assert_eq!(c.stats().unwrap(), expected);
    assert_eq!(c.get_vault(), Ok(None));
    c.create_vault(b"one").unwrap();
    assert_eq!(c.create_vault(b"two"), Err(RemoteError::PreconditionFailed));
    let h = c.get_vault().unwrap().unwrap();
    assert_eq!(h.bytes, b"one");
    assert_eq!(h.etag, blake3::hash(b"one").to_hex().as_str());
    c.replace_vault(b"two", &h.etag).unwrap();
    assert_eq!(
        c.replace_vault(b"three", &h.etag),
        Err(RemoteError::PreconditionFailed)
    );
    assert_eq!(c.get_vault().unwrap().unwrap().bytes, b"two");
    let id = *blake3::hash(b"one").as_bytes();
    assert_eq!(c.has_blob(&id), Ok(false));
    assert_eq!(c.get_blob(&id), Err(RemoteError::NotFound));
    assert_eq!(c.put_blob(&id, b"two"), Err(RemoteError::HashMismatch));
    assert_eq!(s.store().call_count(CallKind::PutBlob), 0);
    assert_eq!(c.put_blob(&id, b"one"), Ok(PutOutcome::Created));
    assert_eq!(c.put_blob(&id, b"one"), Ok(PutOutcome::AlreadyPresent));
    assert_eq!(c.has_blob(&id), Ok(true));
    assert_eq!(c.get_blob(&id).unwrap(), b"one");
    let stats = c.stats().unwrap();
    assert_eq!(
        (stats.blob_count, stats.blob_bytes, stats.vault_initialized),
        (1, 3, true)
    );
    s.store().store_blob_unchecked(id, b"bad".to_vec());
    assert_eq!(c.get_blob(&id), Err(RemoteError::HashMismatch));
    s.store().remove_blob(&id);
    assert_eq!(c.has_blob(&id), Ok(false));
}

#[test]
fn get_and_head_enforce_the_advertised_stored_byte_limit() {
    let (s, c) = setup();
    for framed in [false, true] {
        s.store().set_framed_blob_reads(framed);
        c.stats().unwrap();
        let max = if framed {
            MAX_FRAMED_BLOB_BYTES
        } else {
            MAX_BLOB_BYTES
        };
        for n in [max, max + 1] {
            let bytes = vec![7; n];
            let id = *blake3::hash(&bytes).as_bytes();
            s.store().store_blob_unchecked(id, bytes);
            if n == max {
                assert_eq!(c.has_blob(&id), Ok(true));
                assert_eq!(c.get_blob(&id).unwrap().len(), n);
            } else {
                assert!(matches!(c.has_blob(&id), Err(RemoteError::Protocol(_))));
                assert!(matches!(c.get_blob(&id), Err(RemoteError::Protocol(_))));
            }
            s.store().remove_blob(&id);
        }
    }
}

#[test]
fn framed_reads_discover_a_fresh_or_upgraded_limit_without_an_explicit_stats_call() {
    // Lazy discovery: a fresh endpoint that never answered stats still reads a
    // full-size framed body, probing the capability only when a legacy-length
    // reply would have been refused.
    {
        let (s, c) = setup();
        s.store().set_framed_blob_reads(true);
        let bytes = vec![7; MAX_FRAMED_BLOB_BYTES];
        let id = *blake3::hash(&bytes).as_bytes();
        s.store().store_blob_unchecked(id, bytes);
        assert_eq!(s.store().call_count(CallKind::Stats), 0);
        assert_eq!(c.has_blob(&id), Ok(true));
        assert_eq!(c.get_blob(&id).unwrap().len(), MAX_FRAMED_BLOB_BYTES);
        // One probe established the limit; the second read reuses it.
        let probes = s.store().call_count(CallKind::Stats);
        assert_eq!(probes, 1, "the framed limit is probed once, then cached");
    }
    // Stale legacy cache: the limit was learned while the server was legacy, the
    // server is upgraded in place, and the next framed read must refresh it rather
    // than refuse a valid body until the client is recreated.
    {
        let (s, c) = setup();
        s.store().set_framed_blob_reads(false);
        c.stats().unwrap();
        assert_eq!(s.store().call_count(CallKind::Stats), 1);
        s.store().set_framed_blob_reads(true);
        let bytes = vec![7; MAX_FRAMED_BLOB_BYTES];
        let id = *blake3::hash(&bytes).as_bytes();
        s.store().store_blob_unchecked(id, bytes);
        assert_eq!(c.has_blob(&id), Ok(true));
        assert_eq!(c.get_blob(&id).unwrap().len(), MAX_FRAMED_BLOB_BYTES);
        assert_eq!(s.store().call_count(CallKind::Stats), 2, "one refresh");
    }
    // A legacy server that stays legacy is re-asked once per oversized read and
    // the read is still refused as a protocol failure.
    {
        let (s, c) = setup();
        s.store().set_framed_blob_reads(false);
        c.stats().unwrap();
        let bytes = vec![7; MAX_BLOB_BYTES + 1];
        let id = *blake3::hash(&bytes).as_bytes();
        s.store().store_blob_unchecked(id, bytes);
        assert!(matches!(c.has_blob(&id), Err(RemoteError::Protocol(_))));
        assert_eq!(s.store().call_count(CallKind::Stats), 2);
        assert!(matches!(c.get_blob(&id), Err(RemoteError::Protocol(_))));
        assert_eq!(s.store().call_count(CallKind::Stats), 3);
    }
}

#[test]
fn transient_head_failure_retries_only_the_single_blob_probe() {
    let (s, c) = setup();
    let c = RetryRemote::with_policy(c, 1, Duration::ZERO, Duration::ZERO);
    let m = s.store();
    let id = *blake3::hash(b"one").as_bytes();
    m.store_blob_unchecked(id, b"one".to_vec());
    m.fail_after(0, 1, RemoteError::Network("transient".into()));
    assert_eq!(c.has_blob(&id), Ok(true));
    assert_eq!(m.call_count(CallKind::HasBlob), 2);
    assert_eq!(c.has_blob(&[42; 32]), Ok(false));
    assert_eq!(m.call_count(CallKind::HasBlob), 3);
    m.fail_after(0, 1, RemoteError::Unauthorized);
    assert_eq!(c.has_blob(&id), Err(RemoteError::Unauthorized));
    assert_eq!(m.call_count(CallKind::HasBlob), 4);
    for other in [CallKind::GetBlob, CallKind::MissingBlobs, CallKind::PutBlob] {
        assert_eq!(m.call_count(other), 0);
    }
}

#[test]
fn missing_is_batched_and_checked_for_order_and_multiplicity() {
    let (s, c) = setup();
    let id = *blake3::hash(b"one").as_bytes();
    c.put_blob(&id, b"one").unwrap();
    let absent = [42; 32];
    let mut ids = vec![id; MAX_MISSING_IDS - 1];
    ids.extend([absent, absent, id, [1; 32]]);
    assert_eq!(c.missing_blobs(&ids).unwrap(), [absent, absent, [1; 32]]);
    assert_eq!(s.store().call_count(CallKind::MissingBlobs), 2);
    assert!(c.missing_blobs(&[]).unwrap().is_empty());
    assert_eq!(s.store().call_count(CallKind::MissingBlobs), 2);
    for missing in [
        vec![hex::encode(absent), hex::encode(id)],
        vec![hex::encode(id); 2],
        vec![hex::encode([1; 32])],
    ] {
        s.reply_once(Json(json!({"missing":missing})).into_response());
        assert!(matches!(
            c.missing_blobs(&[id, absent]),
            Err(RemoteError::Protocol(_))
        ));
    }
}

#[test]
fn log_append_page_long_poll_and_device_label() {
    let (s, c) = setup();
    assert_eq!(
        c.append_log(&[42; 16], b"contents", Some(0)),
        Err(RemoteError::NotFound)
    );
    c.create_vault(b"h").unwrap();
    let c = c.with_device("a.B-0_1").unwrap();
    assert_eq!(c.log_head(), Ok(0));
    assert_eq!(c.wait_log(0, 0), Ok(0));
    thread::scope(|scope| {
        let w = scope.spawn(|| c.wait_log(0, 10));
        let start = Instant::now();
        while s.store().call_count(CallKind::WaitLog) < 2
            && start.elapsed() < Duration::from_secs(5)
        {
            thread::yield_now();
        }
        assert_eq!(s.store().call_count(CallKind::WaitLog), 2);
        assert_eq!(c.append_log(&[42; 16], b"contents", Some(0)), Ok(1));
        assert_eq!(w.join().unwrap(), Ok(1));
    });
    assert_eq!(c.append_log(&[42; 16], b"contents", Some(0)), Ok(1));
    assert_eq!(s.record_device(&[42; 16]).as_deref(), Some("a.B-0_1"));
    assert_eq!(
        c.append_log(&[42; 16], b"different", Some(0)),
        Err(RemoteError::RecordIdConflict)
    );
    assert_eq!(
        c.append_log(&[2; 16], b"b", Some(0)),
        Err(RemoteError::HeadMismatch { head: 1 })
    );
    assert_eq!(c.append_log(&[2; 16], b"b", None), Ok(2));
    let p = c.read_log(0, 2, 1).unwrap();
    assert_eq!(
        p,
        LogPage {
            head_seq: 2,
            entries: vec![LogEntry {
                seq: 1,
                record_id: [42; 16],
                payload: b"contents".to_vec()
            }]
        }
    );
    assert_eq!(c.read_log(1, 1, 42).unwrap().entries[0].seq, 2);
    assert!(c.read_log(2, 2, 0).unwrap().entries.is_empty());
    assert_eq!(c.log_head(), Ok(2));
    let stats = c.stats().unwrap();
    assert_eq!((stats.log_head, stats.log_bytes), (2, 9));
}

#[test]
fn valid_large_payloads_are_not_subject_to_library_default_body_limits() {
    let n = 11 * 1024 * 1024;
    let (_s, c) = setup();
    let b = vec![13; n];
    let id = *blake3::hash(&b).as_bytes();
    c.put_blob(&id, &b).unwrap();
    assert_eq!(c.get_blob(&id).unwrap(), b);
    c.create_vault(b"h").unwrap();
    let chunk = &b[..n / 2];
    for i in 0..2 {
        c.append_log(&[i; 16], chunk, None).unwrap();
    }
    let p = c.read_log(0, 2, n as u64).unwrap();
    assert_eq!(p.entries.len(), 2);
    assert!(p.entries.iter().all(|e| e.payload == chunk));
}

#[test]
fn every_wire_error_maps_without_echoing_server_text() {
    use RemoteError::*;
    let (s, c) = setup();
    for (status, code, error) in [
        (400, "bad_request", BadRequest("bad request".into())),
        (401, "unauthorized", Unauthorized),
        (404, "not_found", NotFound),
        (409, "record_id_conflict", RecordIdConflict),
        (409, "head_mismatch", HeadMismatch { head: 123 }),
        (411, "length_required", BadRequest("length required".into())),
        (412, "precondition_failed", PreconditionFailed),
        (413, "too_large", TooLarge),
        (
            416,
            "range_not_satisfiable",
            Protocol("unexpected HTTP status".into()),
        ),
        (422, "hash_mismatch", HashMismatch),
        (500, "internal", Network("server failure".into())),
        (
            507,
            "insufficient_storage",
            Network("server failure".into()),
        ),
    ] {
        let envelope =
            Json(json!({"error":{"code":code,"message":TEST_TOKEN},"head":123,"future":"ignored"}));
        let mut response = envelope.into_response();
        *response.status_mut() = axum::http::StatusCode::from_u16(status).unwrap();
        s.reply_once(response);
        let e = match status {
            404 => c.get_blob(&[0; 32]).unwrap_err(),
            409 => c.append_log(&[1; 16], b"r", Some(0)).unwrap_err(),
            411 | 413 | 422 => c.put_blob(blake3::hash(b"b").as_bytes(), b"b").unwrap_err(),
            412 => c.create_vault(b"h").unwrap_err(),
            _ => c.stats().unwrap_err(),
        };
        assert!(!format!("{e:?}: {e}").contains(TEST_TOKEN));
        assert_eq!(e, error);
        if matches!(status, 404 | 409 | 411 | 412 | 413 | 422) {
            let mut unrelated =
                Json(json!({"error":{"code":code,"message":TEST_TOKEN},"head":123}))
                    .into_response();
            *unrelated.status_mut() = axum::http::StatusCode::from_u16(status).unwrap();
            s.reply_once(unrelated);
            if status == 404 {
                // The stats route itself may be absent (e.g. a wrong deployment prefix).
                assert_eq!(c.stats(), Err(NotFound));
            } else {
                assert!(matches!(c.stats(), Err(Protocol(_))));
            }
        }
    }
    let wrong = HttpRemote::new(s.url(), "not-the-same-valid-looking-credential").unwrap();
    assert_eq!(wrong.stats(), Err(Unauthorized));
    assert_eq!(wrong.has_blob(&[0; 32]), Err(Unauthorized));
    s.reply_once(
        (
            axum::http::StatusCode::CONFLICT,
            Json(json!({"error":{"code":"head_mismatch","message":"error"}})),
        )
            .into_response(),
    );
    assert!(matches!(c.log_head(), Err(Protocol(_))));
    s.reply_once(
        (
            axum::http::StatusCode::UNAUTHORIZED,
            Json(json!({"error":{"code":"not_found","message":"error"}})),
        )
            .into_response(),
    );
    assert!(matches!(c.get_vault(), Err(Protocol(_))));
}

#[test]
fn bare_400_is_bad_request_but_other_malformed_errors_are_protocol_failures() {
    let (s, c) = setup();
    for (status, body) in [(400, ""), (400, "not an envelope"), (401, "")] {
        s.reply_once(
            Response::builder()
                .status(status)
                .header("connection", "close")
                .body(Body::from(body))
                .unwrap(),
        );
        let error = c.stats().unwrap_err();
        if status == 400 && body.is_empty() {
            assert_eq!(error, RemoteError::BadRequest("bad request".into()));
        } else {
            assert!(matches!(error, RemoteError::Protocol(_)));
        }
    }
}

fn frame(seq: u64, len: u32, payload: &[u8]) -> Vec<u8> {
    [
        seq.to_be_bytes().as_slice(),
        &len.to_be_bytes(),
        &[0; 16],
        payload,
    ]
    .concat()
}
fn frame_response(s: &TestServer, head: &str, body: Vec<u8>) {
    s.reply_once(
        Response::builder()
            .header("content-type", "application/vnd.ssync.log-frames")
            .header("x-ssync-head-seq", head)
            .body(Body::from(body))
            .unwrap(),
    );
}
#[test]
fn frames_are_rejected_as_a_whole_on_truncation_gaps_or_invalid_bounds() {
    let (s, c) = setup();
    let good = frame(1, 1, b"a");
    for (head, body, after, limit, max_bytes) in [
        ("1", vec![0; 27], 0, 1, 10),
        ("1", frame(1, 3, b"ab"), 0, 1, 10),
        ("2", [good.clone(), vec![0; 9]].concat(), 0, 2, 10),
        ("2", frame(2, 1, b"x"), 0, 1, 10),
        ("2", [good.clone(), good.clone()].concat(), 0, 2, 10),
        ("3", [good.clone(), frame(3, 1, b"x")].concat(), 0, 2, 10),
        ("0", good.clone(), 0, 1, 10),
        ("x", good.clone(), 0, 1, 10),
        ("1", vec![], 0, 1, 10),
        ("1", frame(1, 0, &[]), 0, 1, 10),
        ("1", frame(1, MAX_RECORD_BYTES as u32 + 1, &[]), 0, 1, 10),
        ("2", [good.clone(), frame(2, 1, b"b")].concat(), 0, 1, 10),
        ("2", [good.clone(), frame(2, 2, b"bc")].concat(), 0, 2, 2),
        ("18446744073709551615", frame(0, 1, b"x"), u64::MAX, 1, 10),
    ] {
        frame_response(&s, head, body);
        assert!(matches!(
            c.read_log(after, limit, max_bytes),
            Err(RemoteError::Protocol(_))
        ));
    }
    frame_response(&s, "1", good);
    assert_eq!(c.read_log(0, 1, 0).unwrap().entries[0].payload, b"a");
}

fn one_connection(
    serve: impl FnOnce(TcpStream) + Send + 'static,
) -> (String, thread::JoinHandle<()>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let t = thread::spawn(move || {
        let (mut conn, _) = l.accept().unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut r = BufReader::new(&mut conn);
        let mut line = String::new();
        loop {
            line.clear();
            if r.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                break;
            }
        }
        serve(conn);
    });
    (url, t)
}
#[test]
fn disconnect_before_response_is_network_error() {
    let (url, t) = one_connection(drop);
    let c = HttpRemote::new(&url, TEST_TOKEN).unwrap();
    assert!(matches!(c.stats(), Err(RemoteError::Network(_))));
    t.join().unwrap();
}
#[test]
fn incomplete_http_body_mid_frame_is_network_error() {
    let (url, t) = one_connection(|mut conn| {
        conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/vnd.ssync.log-frames\r\nX-SSync-Head-Seq: 1\r\nContent-Length: 40\r\n\r\n1234").unwrap()
    });
    let c = HttpRemote::new(&url, TEST_TOKEN).unwrap();
    assert!(matches!(c.read_log(0, 1, 10), Err(RemoteError::Network(_))));
    t.join().unwrap();
}
#[test]
fn stalled_response_is_bounded_by_read_timeout() {
    let (done, rx) = mpsc::channel();
    let (url, t) = one_connection(move |conn| {
        let _ = rx.recv_timeout(Duration::from_secs(5));
        drop(conn);
    });
    let c = HttpRemote::with_timeouts(
        &url,
        TEST_TOKEN,
        Duration::from_secs(2),
        Duration::from_millis(100),
    )
    .unwrap();
    let start = Instant::now();
    assert!(matches!(c.stats(), Err(RemoteError::Network(_))));
    assert!(start.elapsed() >= Duration::from_millis(90));
    assert!(start.elapsed() < Duration::from_secs(5));
    let _ = done.send(());
    t.join().unwrap();
}

#[test]
fn ignores_extensions_rejects_invalid_etag_and_does_not_follow_redirects() {
    let (s, c) = setup();
    s.reply_once(Json(json!({"seq":42,"newField":{"future":true}})).into_response());
    assert_eq!(c.log_head(), Ok(42));
    s.reply_once(
        Response::builder()
            .header("content-type", "application/octet-stream")
            .header("etag", format!("\"{}\"", "a".repeat(64)))
            .body(Body::from("vault"))
            .unwrap(),
    );
    assert_eq!(c.get_vault(), Err(RemoteError::HashMismatch));
    s.reply_once(
        Response::builder()
            .status(302)
            .header("location", format!("{}/v1/stats", s.url()))
            .body(Body::empty())
            .unwrap(),
    );
    assert!(matches!(c.stats(), Err(RemoteError::Protocol(_))));
    assert_eq!(s.store().call_count(CallKind::Stats), 0);
    for bad in [
        "ftp://host",
        "https://name:pass@host",
        "https://host?key=1",
        "http://host/#fragment",
    ] {
        assert!(matches!(
            HttpRemote::new(bad, TEST_TOKEN),
            Err(RemoteError::BadRequest(_))
        ));
    }
}
