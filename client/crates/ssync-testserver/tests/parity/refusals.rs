use super::*;
use std::thread;

fn both(check: fn(SocketAddr, u32)) {
    // Independent temporary stores; run paced transfer checks concurrently.
    thread::scope(|scope| {
        scope.spawn(|| with_release(check));
        let s = TestServer::start().unwrap();
        check(
            s.url().strip_prefix("http://").unwrap().parse().unwrap(),
            std::process::id(),
        );
    });
}

fn send(addr: SocketAddr, request: &str, fields: &str, body: &str) -> BufReader<TcpStream> {
    let mut conn = TcpStream::connect(addr).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    conn.set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        conn,
        "{request} HTTP/1.1\r\nHost: {addr}\r\n{fields}\r\n{body}"
    )
    .unwrap();
    BufReader::new(conn)
}

fn head(r: &mut BufReader<TcpStream>, status: u16) -> String {
    let mut line = String::new();
    r.read_line(&mut line).unwrap();
    assert!(line.starts_with(&format!("HTTP/1.1 {status} ")), "{line:?}");
    let mut fields = String::new();
    loop {
        let start = fields.len();
        assert_ne!(r.read_line(&mut fields).unwrap(), 0);
        if &fields[start..] == "\r\n" {
            break;
        }
    }
    fields
}

fn refused(mut r: BufReader<TcpStream>, status: u16, code: &str) {
    let fields = head(&mut r, status);
    assert!(
        fields
            .lines()
            .any(|s| s.eq_ignore_ascii_case("connection: close")),
        "{fields}"
    );
    let body: Value = serde_json::from_reader(r.take(4096)).unwrap(); // through EOF
    assert_eq!(body["error"]["code"], code);
}

#[test]
fn both_peers_accept_an_80k_request_head() {
    both(|addr, _| {
        let fields = format!(
            "X-Extension: {}\r\nConnection: close\r\n",
            "a".repeat(80 * 1024)
        );
        head(&mut send(addr, "GET /v1/health", &fields, ""), 200);
    });
}

#[test]
fn both_peers_refuse_a_well_formed_request_head_above_the_cap() {
    both(|addr, _| {
        let fields = format!(
            "X-Extension: {}\r\nConnection: close\r\n",
            "a".repeat(300 * 1024)
        );
        let mut reply = send(addr, "GET /v1/health", &fields, "");
        let mut status = String::new();
        assert_ne!(
            reply.read_line(&mut status).unwrap(),
            0,
            "no HTTP refusal from {addr}"
        );
        let mut parts = status.split_whitespace();
        assert_eq!(parts.next(), Some("HTTP/1.1"), "{status:?}");
        let code = parts
            .next()
            .expect("refusal response must include an HTTP status")
            .parse::<u16>()
            .expect("refusal response status must be numeric");
        assert!(
            (400..600).contains(&code),
            "expected refusal, got {status:?}"
        );
    });
}

#[test]
fn interrupted_vault_body_is_not_an_oversize_upload() {
    both(|addr, pid| {
        let mut reply = send(
            addr,
            "PUT /v1/vault",
            &format!("{}If-None-Match: *\r\nContent-Length: 2\r\n", auth()),
            "h",
        );
        reply.get_ref().shutdown(std::net::Shutdown::Write).unwrap();
        let mut status = String::new();
        reply.read_line(&mut status).unwrap();
        eprintln!(
            "{}: {status:?}",
            if pid == std::process::id() {
                "fixture"
            } else {
                "release"
            }
        );
        assert!(status.starts_with("HTTP/1.1 400 "), "{status:?}");
    });
}

#[test]
fn both_peers_confirm_the_same_append_and_page() {
    use ssync_net::{HttpRemote, Remote, RemoteError};
    both(|addr, _| {
        let c = HttpRemote::new(&format!("http://{addr}"), TEST_TOKEN).unwrap();
        let id = [1; 16];
        assert_eq!(
            c.append_log(&id, b"record", Some(0)),
            Err(RemoteError::NotFound)
        );
        c.create_vault(b"header").unwrap();
        assert_eq!(c.append_log(&id, b"record", Some(0)), Ok(1));
        assert_eq!(c.append_log(&id, b"record", Some(0)), Ok(1));
        assert_eq!(
            c.append_log(&id, b"other", None),
            Err(RemoteError::RecordIdConflict)
        );
        assert_eq!(
            c.append_log(&[2; 16], b"x", Some(0)),
            Err(RemoteError::HeadMismatch { head: 1 })
        );
        let page = c.read_log(0, 1, 0).unwrap(); // first payload exceeds max_bytes
        assert_eq!(page.head_seq, 1);
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].record_id, id);
        assert_eq!(page.entries[0].seq, 1);
        assert_eq!(page.entries[0].payload, b"record");
        assert!(c.read_log(1, 1, 0).unwrap().entries.is_empty());
        assert_eq!(c.wait_log(0, 60), Ok(1));
        for (coding, status) in [("identity", 200), ("gzip", 400)] {
            head(
                &mut send(
                    addr,
                    "GET /v1/log/head",
                    &format!("{}Content-Encoding: {coding}\r\n", auth()),
                    "",
                ),
                status,
            );
        }
    });
}

#[test]
fn nonempty_log_page_lengths_agree_with_frames_on_both_peers() {
    use ssync_net::{HttpRemote, Remote};
    both(|addr, pid| {
        let client = HttpRemote::new(&format!("http://{addr}"), TEST_TOKEN).unwrap();
        client.create_vault(b"header").unwrap();
        client.append_log(&[3; 16], b"record", Some(0)).unwrap();
        for method in ["GET", "HEAD"] {
            let fields = head(
                &mut send(addr, &format!("{method} /v1/log"), &auth(), ""),
                200,
            );
            let length = fields.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim())
            });
            eprintln!("{method} /v1/log pid={pid} fields={fields:?}");
            if let Some(length) = length {
                assert_eq!(length, "34", "{method} {fields}"); // one prefix plus six payload bytes
            }
        }
        let page = client.read_log(0, 1, 6).unwrap();
        assert_eq!(page.entries[0].payload, b"record");
    });
}

#[test]
fn unknown_deployment_prefix_is_a_route_refusal() {
    use ssync_net::{HttpRemote, Remote, RemoteError};
    both(|addr, _| {
        let headers = format!("{}Content-Length: 1\r\nIf-None-Match: *\r\n", auth());
        refused(
            send(addr, "PUT /unused-prefix/v1/vault", &headers, "h"),
            404,
            "not_found",
        );
        let client = HttpRemote::new(&format!("http://{addr}/unused-prefix"), TEST_TOKEN).unwrap();
        assert_eq!(client.create_vault(b"h"), Err(RemoteError::NotFound));
        let hash = blake3::hash(b"b");
        assert_eq!(
            client.replace_vault(b"h", &hash.to_hex()),
            Err(RemoteError::NotFound)
        );
        assert_eq!(
            client.put_blob(hash.as_bytes(), b"b"),
            Err(RemoteError::NotFound)
        );
        assert_eq!(
            client.missing_blobs(&[*hash.as_bytes()]),
            Err(RemoteError::NotFound)
        );
        assert_eq!(client.log_head(), Err(RemoteError::NotFound));
    });
}

#[test]
fn unsatisfiable_blob_range_identifies_the_current_length() {
    both(|addr, _| {
        let path = format!("/v1/blobs/{}", blake3::hash(b"abc").to_hex());
        let upload = format!("{}Content-Length: 3\r\n", auth());
        head(&mut send(addr, &format!("PUT {path}"), &upload, "abc"), 201);
        let partial = format!("{}Range: bytes=3-\r\n", auth());
        for method in ["HEAD", "GET"] {
            let fields = head(
                &mut send(addr, &format!("{method} {path}"), &partial, ""),
                416,
            );
            assert!(
                fields
                    .lines()
                    .any(|s| s.eq_ignore_ascii_case("Content-Range: bytes */3")),
                "{method} range error headers: {fields}"
            );
        }
    });
}

#[test]
fn head_preserves_get_length_and_vault_put_returns_the_stored_validator() {
    both(|addr, _| {
        for (body, condition, status) in [
            ("first", "If-None-Match: *".to_owned(), 201),
            (
                "next",
                format!("If-Match: \"{}\"", blake3::hash(b"first").to_hex()),
                200,
            ),
        ] {
            let fields = format!(
                "{}{condition}\r\nContent-Length: {}\r\n",
                auth(),
                body.len()
            );
            let put = head(&mut send(addr, "PUT /v1/vault", &fields, body), status);
            let tag = format!("etag: \"{}\"", blake3::hash(body.as_bytes()).to_hex());
            assert!(put.lines().any(|s| s.eq_ignore_ascii_case(&tag)), "{put}");
        }
        for path in ["/v1/vault", "/v1/log/head"] {
            let get = head(&mut send(addr, &format!("GET {path}"), &auth(), ""), 200);
            let length = get
                .lines()
                .find(|s| s.to_ascii_lowercase().starts_with("content-length:"))
                .unwrap();
            let reply = head(&mut send(addr, &format!("HEAD {path}"), &auth(), ""), 200);
            assert!(
                reply.lines().any(|s| s.eq_ignore_ascii_case(length)),
                "HEAD {path}: {reply}"
            );
        }
    });
}

#[test]
fn route_dispatch_matches_the_disk_peer() {
    fn statuses(addr: SocketAddr) -> Vec<u16> {
        [
            "HEAD /v1/stats",
            "HEAD /v1/log/head",
            "GET /v1/blobs/missing",
            "GET /v1/blobs/",
        ]
        .iter()
        .map(|case| {
            let mut reader = send(addr, case, &auth(), "");
            let mut status = String::new();
            reader.read_line(&mut status).unwrap();
            status.split_whitespace().nth(1).unwrap().parse().unwrap()
        })
        .collect()
    }
    with_release(|real, _| {
        let fixture = TestServer::start().unwrap();
        let addr = fixture
            .url()
            .strip_prefix("http://")
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(
            statuses(addr),
            statuses(real),
            "fixture (left) vs disk (right)"
        );
    });
}

#[cfg(unix)]
#[test]
fn release_shutdown_answers_dispatched_poll_with_current_head() {
    use ssync_net::{HttpRemote, Remote};
    with_release(|addr, pid| {
        let remote = HttpRemote::new(&format!("http://{addr}"), TEST_TOKEN).unwrap();
        remote.create_vault(b"h").unwrap();
        remote.append_log(&[1; 16], b"r", None).unwrap();
        let fields = format!("{}Connection: close\r\n", auth());
        let mut poll = send(addr, "GET /v1/log/wait?after=1&timeout_s=60", &fields, "");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let mut stats = send(addr, "GET /v1/stats", &fields, "");
            head(&mut stats, 200);
            let stats: Value = serde_json::from_reader(stats).unwrap();
            if stats["waiting_polls"] == 1 {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "poll not dispatched");
            thread::yield_now();
        }
        // with_release owns this unreaped child for the duration of the closure.
        assert!(
            Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .status()
                .unwrap()
                .success()
        );
        head(&mut poll, 200);
        let result: Value = serde_json::from_reader(poll).unwrap();
        assert_eq!(result["seq"], 1);
    });
}

fn auth() -> String {
    format!("Authorization: Bearer {TEST_TOKEN}\r\n")
}

#[test]
fn normal_keep_alive_expiry_allows_a_fresh_request() {
    both(|addr, _| {
        let start = std::time::Instant::now();
        let mut first = send(addr, "GET /v1/health", "", "");
        let fields = head(&mut first, 200);
        let len = fields
            .lines()
            .filter_map(|s| s.split_once(':'))
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .unwrap()
            .1
            .trim()
            .parse::<u64>()
            .unwrap();
        let body: Value = serde_json::from_reader((&mut first).take(len)).unwrap();
        assert_eq!(body["status"], "ok");
        first
            .get_mut()
            .set_read_timeout(Some(Duration::from_secs(45)))
            .unwrap();
        let mut end = Vec::new();
        first.take(4096).read_to_end(&mut end).unwrap();
        assert!(end.is_empty() || end.starts_with(b"HTTP/1.1 408 "));
        assert!(start.elapsed() >= Duration::from_secs(29));
        let mut second = send(addr, "GET /v1/health", "Connection: close\r\n", "");
        head(&mut second, 200);
        let body: Value = serde_json::from_reader(second.take(4096)).unwrap();
        assert_eq!(body["status"], "ok");
    });
}

#[test]
fn consumed_bad_request_closes() {
    both(|addr, _| {
        refused(
            send(addr, "GET /v1/log?limit=0", &auth(), ""),
            400,
            "bad_request",
        )
    });
}

#[test]
fn overflow_ids_are_skipped_after_the_first_ten_thousand() {
    both(|addr, _| {
        let valid = format!("\"{}\",", "1".repeat(64));
        let prefix = valid.repeat(9999);
        for (first, last, status, code) in [
            (valid.as_str(), "null", 413, "too_large"),
            ("\"bad\",", "\"overflow\"", 400, "bad_request"),
        ] {
            let body = format!(r#"{{"ids":[{first}{prefix}{last}]}}"#);
            refused(
                send(
                    addr,
                    "POST /v1/blobs/missing",
                    &format!("{}Content-Length: {}\r\n", auth(), body.len()),
                    &body,
                ),
                status,
                code,
            );
        }
    });
}

#[test]
fn fixture_disk_floor_answers_before_continue_on_every_write() {
    use ssync_net::Remote;
    let fixture = TestServer::start().unwrap();
    fixture.set_disk_full(true);
    let addr = fixture
        .url()
        .strip_prefix("http://")
        .unwrap()
        .parse()
        .unwrap();
    for (request, field) in [
        ("PUT /v1/vault".to_owned(), "If-None-Match: *".to_owned()),
        (
            "PUT /v1/vault".to_owned(),
            format!("If-Match: \"{}\"", blake3::hash(b"old").to_hex()),
        ),
        (
            format!("PUT /v1/blobs/{}", blake3::hash(b"b").to_hex()),
            "Content-Type: application/octet-stream".to_owned(),
        ),
        (
            "POST /v1/log".to_owned(),
            format!("X-SSync-Record-Id: {}", "01".repeat(16)),
        ),
    ] {
        let h = format!(
            "{}{field}\r\nContent-Length: 1\r\nExpect: 100-continue\r\n",
            auth()
        );
        refused(send(addr, &request, &h, ""), 507, "insufficient_storage");
    }
    assert_eq!(fixture.store().log_head(), Ok(0));
    assert!(fixture.store().blob_ids().is_empty());
    assert!(fixture.store().get_vault().unwrap().is_none());
}

fn stale(addr: SocketAddr, condition: &str) {
    let h = format!("{}If-None-Match: *\r\nContent-Length: 1\r\n", auth());
    head(&mut send(addr, "PUT /v1/vault", &h, "h"), 201);
    let h = format!(
        "{}{condition}\r\nContent-Length: 1\r\nExpect: 100-continue\r\n",
        auth()
    );
    refused(
        send(addr, "PUT /v1/vault", &h, ""),
        412,
        "precondition_failed",
    );
}

#[test]
fn stale_precondition_refused_before_continue() {
    both(|addr, _| stale(addr, "If-None-Match: *"));
}
#[test]
fn quoted_unknown_tag_is_a_failed_precondition() {
    both(|addr, _| stale(addr, "If-Match: \"unrecognized\""));
}

#[test]
fn progressing_refused_upload_can_finish_writing_before_reading() {
    both(|addr, _| {
        let mut r = send(
            addr,
            "PUT /v1/vault",
            "Content-Length: 36\r\nIf-None-Match: *\r\n",
            "",
        );
        for _ in 0..36 {
            thread::sleep(Duration::from_secs(1)); // Deliberately pace the upload past 30s total.
            r.get_mut().write_all(b"x").unwrap();
        }
        refused(r, 401, "unauthorized");
    });
}

#[cfg(target_os = "macos")]
fn await_release(pid: u32, addr: SocketAddr, peer: &TcpStream, budget: Duration) {
    // Keep our sending half open. EOF alone doesn't show whether a server
    // task is still holding the descriptor and draining our connection.
    let name = format!("n{addr}->{}", peer.local_addr().unwrap());
    let deadline = std::time::Instant::now() + budget;
    loop {
        let out = Command::new("/usr/sbin/lsof")
            .args([
                "-nP",
                "-a",
                "-p",
                &pid.to_string(),
                &format!("-iTCP@{addr}"),
                "-F",
                "nT",
            ])
            .output()
            .unwrap();
        let fields = std::str::from_utf8(&out.stdout).unwrap();
        assert!(out.status.success() && fields.lines().any(|s| s == "TST=LISTEN"));
        if !fields.lines().any(|s| s == name) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "server pid {pid} still holding accepted socket {name}"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
#[cfg(target_os = "macos")]
fn healthy_close_does_not_drain() {
    both(|addr, pid| {
        let mut r = send(addr, "GET /v1/health", "Connection: close\r\n", "");
        head(&mut r, 200);
        let body: Value = serde_json::from_reader((&mut r).take(4096)).unwrap();
        assert_eq!(body["status"], "ok");
        await_release(pid, addr, r.get_ref(), Duration::from_secs(8));
    });
}

#[test]
#[cfg(target_os = "macos")]
fn rejected_connection_is_released_at_drain_cap() {
    both(|addr, pid| {
        let mut r = send(addr, "PUT /v1/vault", "Content-Length: 20000000\r\n", "");
        head(&mut r, 401);
        let _: Value = serde_json::from_reader((&mut r).take(4096)).unwrap();
        std::io::copy(&mut std::io::repeat(0).take(16 * 1024 * 1024), r.get_mut()).unwrap();
        await_release(pid, addr, r.get_ref(), Duration::from_secs(8));
    });
}

#[test]
#[cfg(target_os = "macos")]
fn a_stalled_blob_response_ends_before_the_downloader_resumes() {
    use ssync_net::{HttpRemote, MAX_BLOB_BYTES, Remote};
    both(|addr, pid| {
        // More than the combined loopback socket windows. Leave our end open,
        // but stop consuming after the head until the server drops its fd.
        let blob = vec![7; MAX_BLOB_BYTES];
        let id = blake3::hash(&blob);
        HttpRemote::new(&format!("http://{addr}"), TEST_TOKEN)
            .unwrap()
            .put_blob(id.as_bytes(), &blob)
            .unwrap();
        let mut r = send(addr, &format!("GET /v1/blobs/{}", id.to_hex()), &auth(), "");
        head(&mut r, 200);
        await_release(pid, addr, r.get_ref(), Duration::from_secs(50));
        let delivered = std::io::copy(&mut r, &mut std::io::sink()).unwrap();
        assert!(
            delivered < blob.len() as u64,
            "completed a stalled download"
        );
    });
}
