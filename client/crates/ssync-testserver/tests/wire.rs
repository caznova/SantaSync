//! Check raw protocol details independently of the client's encoder/decoder.
use serde_json::{Value, json};
use ssync_net::{MAX_MISSING_IDS, Remote};
use ssync_testserver::{TEST_TOKEN, TestServer};
use ureq::{
    Agent, Body,
    http::{Request, Response},
};

struct Wire {
    s: TestServer,
    agent: Agent,
}
impl Wire {
    fn new() -> Self {
        Self {
            s: TestServer::start().unwrap(),
            agent: Agent::config_builder()
                .http_status_as_error(false)
                .proxy(None)
                .build()
                .into(),
        }
    }
    fn call(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Response<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.s.url()))
            .header("authorization", format!("Bearer {TEST_TOKEN}"));
        for (h, v) in headers {
            req = req.header(*h, *v);
        }
        if let Some(b) = body {
            self.agent.run(req.body(b).unwrap())
        } else {
            self.agent.run(req.body(()).unwrap())
        }
        .unwrap()
    }
}
fn json_body(mut r: Response<Body>) -> Value {
    assert_eq!(r.headers()["content-type"], "application/json");
    serde_json::from_slice(&r.body_mut().read_to_vec().unwrap()).unwrap()
}
fn error(r: Response<Body>, status: u16, code: &str) {
    assert_eq!(r.status(), status);
    let obj = json_body(r);
    assert_eq!(obj["error"]["code"], code);
    assert!(obj["error"]["message"].is_string());
}

#[test]
fn health_is_public_and_only_health_is_public() {
    let w = Wire::new();
    let get = |p: &str| w.agent.get(format!("{}{p}", w.s.url())).call().unwrap();
    let health = get("/v1/health");
    assert_eq!(health.status(), 200);
    assert_eq!(
        json_body(health),
        json!({"status":"ok","protocol":1,"protocol_revision":3,"capabilities":["batch_blobs","fetch_batch","blob_16m_framed","h2"]})
    );
    for p in [
        "/v1/stats",
        "/v1/vault",
        "/v1/foo",
        "/v1/log",
        "/v1/log/head",
        "/v1/log/wait",
        "/v1/blobs/missing",
    ] {
        error(get(p), 401, "unauthorized");
    }
    error(w.call("GET", "/v1/unknown", &[], None), 404, "not_found");
    error(w.call("DELETE", "/v1/vault", &[], None), 404, "not_found");
}

#[test]
fn immutable_uploads_lowercase_ids_and_required_length() {
    let w = Wire::new();
    let id = blake3::hash(b"abc").to_hex();
    let url = format!("/v1/blobs/{id}");
    error(
        w.call(
            "PUT",
            &format!("/v1/blobs/{}", id.to_uppercase()),
            &[],
            Some(b"abc"),
        ),
        400,
        "bad_request",
    );
    error(
        w.call("GET", "/v1/blobs/short", &[], None),
        400,
        "bad_request",
    );
    // Send a reader of unknown length, forcing HTTP/1.1 chunked transfer.
    let mut reader = b"abc".as_slice();
    let req = Request::put(format!("{}{url}", w.s.url()))
        .header("authorization", format!("Bearer {TEST_TOKEN}"))
        .body(ureq::SendBody::from_reader(&mut reader))
        .unwrap();
    let response = w.agent.run(req).unwrap();
    error(response, 411, "length_required");
    error(
        w.call("PUT", &url, &[("content-encoding", "gzip")], Some(b"abc")),
        400,
        "bad_request",
    );
    error(w.call("PUT", &url, &[], Some(b"def")), 422, "hash_mismatch");
    error(w.call("GET", &url, &[], None), 404, "not_found");
    assert_eq!(
        w.call(
            "PUT",
            &url,
            &[("content-encoding", "Identity")],
            Some(b"abc")
        )
        .status(),
        201
    );
    assert_eq!(w.call("PUT", &url, &[], Some(b"abc")).status(), 200);
    error(w.call("PUT", &url, &[], Some(b"def")), 422, "hash_mismatch");
    assert_eq!(w.s.store().stats().unwrap().blob_count, 1);
}

/// Send only a request head. No client FIN or `Connection: close`: in particular
/// a bare 400 must be followed by server EOF, not a socket left waiting for a body.
fn raw_head(s: &TestServer, request: &str, headers: &str) -> (String, String) {
    use std::{
        io::{Read, Write},
        net::TcpStream,
        time::Duration,
    };
    let host = s.url().strip_prefix("http://").unwrap();
    let mut socket = TcpStream::connect(host).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        socket,
        "{request}\r\nHost: {host}\r\nAuthorization: Bearer {TEST_TOKEN}\r\n{headers}\r\n"
    )
    .unwrap();
    let mut response = String::new();
    socket.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    (head.to_owned(), body.to_owned())
}

#[test]
fn transfer_encoding_is_rejected_from_the_head_regardless_of_token_or_length() {
    let w = Wire::new();
    for coding in ["gzip", "identity", "chunked", "gzip, chunked"] {
        for length in ["", "Content-Length: 3\r\n"] {
            let (head, body) = raw_head(
                &w.s,
                "PUT /v1/vault HTTP/1.1",
                &format!("If-None-Match: *\r\nTransfer-Encoding: {coding}\r\n{length}"),
            );
            if coding != "chunked" && head.starts_with("HTTP/1.1 400 ") {
                assert!(body.is_empty());
            } else {
                assert!(head.starts_with("HTTP/1.1 411 "), "{head}");
                assert_eq!(
                    serde_json::from_str::<Value>(&body).unwrap()["error"]["code"],
                    "length_required"
                );
            }
        }
    }
    assert!(!w.s.store().stats().unwrap().vault_initialized);
}

#[test]
fn absent_upload_framing_never_reaches_memory_store() {
    use ssync_net::CallKind::*;
    let s = TestServer::start().unwrap();
    for (request, headers, kind) in [
        (
            format!("PUT /v1/blobs/{} HTTP/1.1", "00".repeat(32)),
            String::new(),
            PutBlob,
        ),
        (
            "POST /v1/blobs/missing HTTP/1.1".into(),
            String::new(),
            MissingBlobs,
        ),
        (
            "POST /v1/log HTTP/1.1".into(),
            format!("X-SSync-Record-Id: {}\r\n", "12".repeat(16)),
            AppendLog,
        ),
        (
            "PUT /v1/vault HTTP/1.1".into(),
            "If-None-Match: *\r\n".into(),
            CreateVault,
        ),
        (
            "PUT /v1/vault HTTP/1.1".into(),
            format!("If-Match: \"{}\"\r\n", "00".repeat(32)),
            ReplaceVault,
        ),
    ] {
        let (head, body) = raw_head(&s, &request, &headers);
        assert!(head.starts_with("HTTP/1.1 411 "), "{request}: {head}");
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["error"]["code"],
            "length_required"
        );
        assert_eq!(s.store().call_count(kind), 0);
    }
}

#[test]
fn malformed_request_can_receive_bare_400_and_eof() {
    let s = TestServer::start().unwrap();
    let (head, body) = raw_head(&s, "GET /v1/stats HXXP/1.1", "");
    assert!(head.starts_with("HTTP/1.1 400 "), "{head}");
    assert!(body.is_empty());
    assert_eq!(s.store().call_count(ssync_net::CallKind::Stats), 0);
}

#[test]
fn single_ranges_head_metadata_and_multiple_range_fallback() {
    let w = Wire::new();
    let b = b"abcdefgh";
    let hash = blake3::hash(b);
    let id = hash.to_hex();
    let path = format!("/v1/blobs/{id}");
    w.s.store().put_blob(hash.as_bytes(), b).unwrap();
    for (range, status, content_range, expected) in [
        ("bytes=0-0", 206, Some("bytes 0-0/8"), &b[..1]),
        ("bytes=1-3", 206, Some("bytes 1-3/8"), &b[1..4]),
        ("bytes=2-", 206, Some("bytes 2-7/8"), &b[2..]),
        ("bytes=6-20", 206, Some("bytes 6-7/8"), &b[6..]),
        ("bytes=-3", 206, Some("bytes 5-7/8"), &b[5..]),
        ("bytes=-9", 206, Some("bytes 0-7/8"), &b[..]),
        ("bytes=0-1,3-4", 200, None, &b[..]),
        ("bytes=0-1,3-2", 200, None, &b[..]),
    ] {
        for method in ["GET", "HEAD"] {
            let mut r = w.call(method, &path, &[("range", range)], None);
            assert_eq!(r.status(), status);
            assert_eq!(r.headers()["etag"].to_str().unwrap(), format!("\"{id}\""));
            assert_eq!(r.headers()["accept-ranges"], "bytes");
            assert_eq!(
                r.headers()["content-length"].to_str().unwrap(),
                expected.len().to_string()
            );
            assert_eq!(
                r.headers()
                    .get("content-range")
                    .map(|v| v.to_str().unwrap()),
                content_range
            );
            assert_eq!(
                r.body_mut().read_to_vec().unwrap(),
                if method == "GET" { expected } else { &[] }
            );
        }
    }
    for range in [
        "bytes=8-",
        "bytes=-0",
        "bytes=6-3",
        "bytes=-",
        "bytes=n-1",
        "items=0-1",
        "bytes=garbage,0-1",
        "bytes=0-1,",
        "bytes=,0-1",
    ] {
        error(
            w.call("GET", &path, &[("range", range)], None),
            416,
            "range_not_satisfiable",
        );
    }
}

#[test]
fn missing_validation_and_vault_conditionals() {
    let w = Wire::new();
    let post = |s: &[u8]| {
        w.call(
            "POST",
            "/v1/blobs/missing",
            &[("content-type", "application/json")],
            Some(s),
        )
    };
    for invalid in [
        b"not json".as_slice(),
        br#"{"ids":["0"]}"#,
        br#"{"ids":42}"#,
    ] {
        error(post(invalid), 400, "bad_request");
    }
    let id = "0".repeat(64);
    let many = serde_json::to_vec(&json!({"ids":vec![&id;MAX_MISSING_IDS+1]})).unwrap();
    error(post(&many), 413, "too_large");
    let put = |headers: &[(&str, &str)], b: &[u8]| w.call("PUT", "/v1/vault", headers, Some(b));
    let tag = format!("\"{}\"", blake3::hash(b"hdr").to_hex());
    error(put(&[], b"hdr"), 400, "bad_request");
    error(
        put(&[("if-match", &tag), ("if-none-match", "*")], b"hdr"),
        400,
        "bad_request",
    );
    error(
        put(&[("if-none-match", "other")], b"hdr"),
        400,
        "bad_request",
    );
    error(put(&[("if-match", &id)], b"hdr"), 400, "bad_request");
    error(
        put(&[("if-match", &tag)], b"hdr"),
        412,
        "precondition_failed",
    );
    assert_eq!(put(&[("if-none-match", "*")], b"hdr").status(), 201);
    assert_eq!(
        w.call("GET", "/v1/vault", &[], None).headers()["etag"]
            .to_str()
            .unwrap(),
        tag
    );
    assert_eq!(put(&[("if-match", &tag)], b"new").status(), 200);
    error(
        put(&[("if-match", &tag)], b"other"),
        412,
        "precondition_failed",
    );
}

#[test]
fn missing_request_must_name_its_ids_field() {
    let w = Wire::new();
    let response = w.call(
        "POST",
        "/v1/blobs/missing",
        &[("content-type", "application/json")],
        Some(b"[[]]"),
    );
    error(response, 400, "bad_request");
}

#[test]
fn byte_range_unit_is_case_insensitive() {
    let w = Wire::new();
    let hash = blake3::hash(b"abc");
    w.s.store().put_blob(hash.as_bytes(), b"abc").unwrap();
    let path = format!("/v1/blobs/{}", hash.to_hex());
    let mut response = w.call("GET", &path, &[("range", "BYTES=0-0")], None);
    assert_eq!(response.status(), 206);
    assert_eq!(response.body_mut().read_to_vec().unwrap(), b"a");
}

#[test]
fn bearer_scheme_is_case_insensitive() {
    let w = Wire::new();
    let response = w
        .agent
        .get(format!("{}/v1/stats", w.s.url()))
        .header("authorization", format!("bearer {TEST_TOKEN}"))
        .call()
        .unwrap();
    assert_eq!(response.status(), 200);
}

#[test]
fn excess_missing_ids_is_an_endpoint_size_error() {
    let w = Wire::new();
    let body = serde_json::to_vec(&json!({"ids": vec!["ab".repeat(32); 10_001]})).unwrap();
    let response = w.call(
        "POST",
        "/v1/blobs/missing",
        &[("content-type", "application/json")],
        Some(&body),
    );
    error(response, 413, "too_large");
}

#[test]
fn wait_requires_after_even_for_an_immediate_poll() {
    let w = Wire::new();
    error(
        w.call("GET", "/v1/log/wait?timeout_s=0", &[], None),
        400,
        "bad_request",
    );
}

#[test]
fn missing_is_not_a_blob_id_on_an_unsupported_method() {
    let w = Wire::new();
    error(
        w.call("DELETE", "/v1/blobs/missing", &[], None),
        404,
        "not_found",
    );
}

#[test]
fn empty_range_set_is_not_a_multiple_range_request() {
    let w = Wire::new();
    let hash = blake3::hash(b"abc");
    w.s.store().put_blob(hash.as_bytes(), b"abc").unwrap();
    let path = format!("/v1/blobs/{}", hash.to_hex());
    error(
        w.call("GET", &path, &[("range", "bytes=,")], None),
        416,
        "range_not_satisfiable",
    );
}

#[test]
fn missing_body_limit_rejects_from_headers_without_waiting_for_body() {
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpStream,
        time::Duration,
    };
    let w = Wire::new();
    let host = w.s.url().strip_prefix("http://").unwrap();
    let mut conn = TcpStream::connect(host).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(conn, "POST /v1/blobs/missing HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {TEST_TOKEN}\r\nContent-Length: 1048577\r\n\r\n").unwrap();
    // Deliberately leave the connection open and do not send any of the body.
    let mut status = String::new();
    BufReader::new(conn).read_line(&mut status).unwrap();
    assert!(status.starts_with("HTTP/1.1 413 "), "{status:?}");
    let mut at_limit = br#"{"ids":[]}"#.to_vec();
    at_limit.resize(1_048_576, b' ');
    assert_eq!(
        w.call("POST", "/v1/blobs/missing", &[], Some(&at_limit))
            .status(),
        200
    );
}

#[test]
fn unknown_query_parameters_are_ignored() {
    let w = Wire::new();
    let wait = w.call(
        "GET",
        "/v1/log/wait?future=text&after=0&timeout_s=0",
        &[],
        None,
    );
    assert_eq!(wait.status(), 200);
    assert_eq!(json_body(wait), json!({"seq": 0}));
    assert_eq!(
        w.call("GET", "/v1/log?future=text&limit=1", &[], None)
            .status(),
        200
    );
}

#[test]
fn logs_have_checked_headers_default_paging_and_big_endian_frames() {
    let w = Wire::new();
    let post = |headers: &[(&str, &str)], b: &[u8]| w.call("POST", "/v1/log", headers, Some(b));
    let id = "af".repeat(16);
    for headers in [
        vec![],
        vec![("x-ssync-record-id", "oops")],
        vec![("x-ssync-record-id", &id), ("x-ssync-expect-head", "-1")],
        vec![
            ("x-ssync-record-id", &id),
            ("x-ssync-device", "space not allowed"),
        ],
    ] {
        error(post(&headers, b"x"), 400, "bad_request");
    }
    let req = [
        ("x-ssync-record-id", id.as_str()),
        ("x-ssync-expect-head", "0"),
    ];
    error(post(&req, b"first"), 404, "not_found");
    w.s.store().create_vault(b"h").unwrap();
    let r = post(&req, b"first");
    assert_eq!(r.status(), 201);
    assert_eq!(json_body(r), json!({"seq":1}));
    let replay = post(&req, b"first");
    assert_eq!(replay.status(), 200);
    assert_eq!(json_body(replay), json!({"seq":1}));
    error(post(&req, b"different"), 409, "record_id_conflict");
    for i in 2u128..=257 {
        w.s.store()
            .append_log(&i.to_be_bytes(), b"x", None)
            .unwrap();
    }
    let mut r = w.call("GET", "/v1/log", &[], None);
    assert_eq!(
        r.headers()["content-type"],
        "application/vnd.ssync.log-frames"
    );
    assert_eq!(r.headers()["x-ssync-head-seq"], "257");
    let data = r.body_mut().read_to_vec().unwrap();
    assert_eq!(data.len(), 28 * 256 + 5 + 255);
    assert_eq!(
        &data[..33],
        [
            &1u64.to_be_bytes()[..],
            &5u32.to_be_bytes(),
            &[0xaf; 16],
            b"first"
        ]
        .concat()
    );
    for path in [
        "/v1/log?limit=4097",
        "/v1/log?max_bytes=268435457",
        "/v1/log?after=-1",
        "/v1/log?after=z",
        "/v1/log/wait?after=0&timeout_s=61",
    ] {
        error(w.call("GET", path, &[], None), 400, "bad_request");
    }
}

#[test]
fn batch_upload_rejections_publish_nothing() {
    let w = Wire::new();
    let path = "/v1/blobs/batch";
    let headers = [("content-type", "application/vnd.ssync.blob-batch")];
    let mut good = blake3::hash(b"x").as_bytes().to_vec();
    good.extend_from_slice(&1u32.to_be_bytes());
    good.push(b'x');
    for (suffix, status, code) in [
        (vec![0], 400, "bad_request"),
        (vec![0; 36], 400, "bad_request"),
        (
            {
                let mut frame = good.clone();
                frame[36] = 0;
                frame
            },
            422,
            "hash_mismatch",
        ),
        (good.repeat(1024), 413, "too_large"),
    ] {
        let mut request = good.clone();
        request.extend(suffix);
        error(w.call("POST", path, &headers, Some(&request)), status, code);
        assert!(w.s.store().blob_ids().is_empty());
    }
    error(
        w.call("POST", path, &headers, Some(&[])),
        400,
        "bad_request",
    );
}
