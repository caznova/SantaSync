//! Exercise HttpRemote at the proxy boundary, without a framework adding framing headers.
use ssync_net::{HttpRemote, Remote, RemoteError};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    thread,
    time::Duration,
};

const TOKEN: &str = "test-only-acknowledgement-token-1";

fn read_request(s: &mut TcpStream) {
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut reader = BufReader::new(s);
    let mut length = 0;
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            length = v.trim().parse().unwrap();
        }
    }
    assert_eq!(
        io::copy(&mut reader.take(length), &mut io::sink()).unwrap(),
        length
    );
}

fn with_peer<T>(reply: &[u8], call: impl FnOnce(&HttpRemote) -> T) -> T {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client =
        HttpRemote::new(&format!("http://{}", listener.local_addr().unwrap()), TOKEN).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| {
            let (mut s, _) = listener.accept().unwrap();
            read_request(&mut s);
            s.write_all(reply).unwrap();
            if reply.windows(10).any(|w| w == b"keep-alive") {
                // Wait for the *client* to close: not the bare-400-and-EOF exception.
                assert_eq!(s.read(&mut [0]).unwrap(), 0);
            }
        });
        let value = call(&client);
        drop(client);
        value
    })
}

#[test]
fn retiring_a_nested_private_write_closes_its_socket_without_replay() {
    use ssync_net::{RetryRemote, TransportInterrupt};
    use std::{sync::Arc, time::Instant};

    let limit = Duration::from_secs(2);
    for write in ["append", "create", "replace"] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let http = HttpRemote::with_timeouts(&url, TOKEN, limit, 2 * limit).unwrap();
        let base = RetryRemote::new(RetryRemote::new(http));
        let admission = base.upload_admission().unwrap();
        let stop = Arc::new(TransportInterrupt::new());
        let private = base.disposable(stop.clone()).unwrap();
        assert!(Arc::ptr_eq(
            &admission,
            &private.upload_admission().unwrap()
        ));

        thread::scope(|scope| {
            let call = scope.spawn(|| match write {
                "append" => private.append_log(&[1; 16], b"record", Some(0)).map(drop),
                "create" => private.create_vault(b"header"),
                _ => private.replace_vault(b"header", &"0".repeat(64)),
            });
            let start = Instant::now();
            let mut socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock && start.elapsed() < limit => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(e) => panic!("{write}: no request connection: {e}"),
                }
            };
            socket.set_nonblocking(false).unwrap();
            read_request(&mut socket);
            socket.set_read_timeout(Some(limit)).unwrap();
            let retired = Instant::now();
            stop.interrupt();
            assert_eq!(socket.read(&mut [0; 1]).unwrap(), 0, "{write}");
            assert!(
                matches!(call.join().unwrap(), Err(RemoteError::Network(_))),
                "{write}"
            );
            assert!(retired.elapsed() < limit, "{write}");
            assert!(matches!(private.log_head(), Err(RemoteError::Network(_))));
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        });
    }
}

#[test]
fn surplus_after_complete_ack_is_not_body_and_socket_is_not_reused() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client =
        HttpRemote::new(&format!("http://{}", listener.local_addr().unwrap()), TOKEN).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| {
            let (mut first, _) = listener.accept().unwrap();
            read_request(&mut first);
            first.write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\nx").unwrap();
            match first.read(&mut [0]) {
                Ok(0) => (),
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => (),
                other => panic!("surplus connection not discarded: {other:?}"),
            }
            let (mut next, _) = listener.accept().unwrap();
            read_request(&mut next);
            next.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nContent-Type: application/json\r\n\r\n{\"seq\":0}").unwrap();
        });
        client.create_vault(b"header").unwrap();
        assert_eq!(client.log_head(), Ok(0));
    });
}

#[test]
fn metered_get_counts_the_representation_of_an_absent_blob() {
    let body = r#"{"error":{"code":"not_found","message":"blob does not exist"}}"#;
    let reply = format!(
        "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let (result, received) = with_peer(reply.as_bytes(), |remote| {
        ssync_net::get_blob_counted(remote, &[0; 32])
    });
    assert_eq!(result, Err(RemoteError::NotFound));
    assert_eq!(received, body.len() as u64);
}

#[test]
fn metered_get_counts_even_an_unusable_error_representation() {
    let body = r#"{"error":{"code":"unauthorized","message":"no"}}"#;
    let head = "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n";
    for (wire, complete, received) in [
        (
            format!("{:x}\r\n{body}\r\n0\r\n\r\nsurplus", body.len()),
            true,
            body.len(),
        ),
        (
            format!("{:x}\r\n{body}\r\n0\r\n", body.len()),
            false,
            body.len(),
        ),
        ("10\r\npartial".into(), false, 7),
    ] {
        let (result, n) = with_peer(format!("{head}{wire}").as_bytes(), |c| {
            ssync_net::get_blob_counted(c, &[0; 32])
        });
        if complete {
            assert_eq!(result, Err(RemoteError::Unauthorized));
        } else {
            assert!(matches!(result, Err(RemoteError::Network(_))));
        }
        assert_eq!(n, received as u64);
    }
}

#[test]
fn metered_get_counts_received_bytes_before_a_successful_retry() {
    use ssync_net::{RetryRemote, get_blob_counted};
    let blob = b"abcdefgh";
    let hash = blake3::hash(blob);
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nETag: \"{}\"\r\nAccept-Ranges: bytes\r\n\r\n",
        blob.len(),
        hash.to_hex()
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client =
        HttpRemote::new(&format!("http://{}", listener.local_addr().unwrap()), TOKEN).unwrap();
    let client = RetryRemote::with_policy(client, 1, Duration::ZERO, Duration::ZERO);
    thread::scope(|scope| {
        scope.spawn(|| {
            for body in [&blob[..3], blob.as_slice()] {
                let (mut s, _) = listener.accept().unwrap();
                read_request(&mut s);
                s.write_all(head.as_bytes()).unwrap();
                s.write_all(body).unwrap();
            }
        });
        let (result, received) = get_blob_counted(&client, hash.as_bytes());
        assert_eq!(result.unwrap(), blob);
        assert_eq!(received, 3 + blob.len() as u64);
    });
}

#[test]
fn metered_batch_counts_missing_frames_and_rejected_payload() {
    use ssync_net::fetch_blobs_batch_counted;

    let id = [7; 32];
    for (flag, payload) in [(1, b"".as_slice()), (0, b"bad".as_slice())] {
        let mut frame = vec![flag];
        frame.extend_from_slice(&id);
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frame.extend_from_slice(payload);
        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.ssync.blob-batch\r\nX-SSync-Batch-Returned: 1\r\nContent-Length: {}\r\n\r\n",
            frame.len()
        ).into_bytes();
        response.extend_from_slice(&frame);
        let (reply, received) =
            with_peer(&response, |remote| fetch_blobs_batch_counted(remote, &[id]));
        if flag == 1 {
            assert!(reply.unwrap().items[0].bytes.is_none());
        } else {
            assert_eq!(reply, Err(RemoteError::HashMismatch));
        }
        assert_eq!(received, frame.len() as u64);
    }
}

fn chunked_head(ending: &[u8]) -> Result<u64, RemoteError> {
    let mut response = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n9\r\n{\"seq\":0}\r\n0\r\n".to_vec();
    response.extend_from_slice(ending);
    with_peer(&response, |c| c.log_head())
}

#[test]
fn chunked_head_requires_a_complete_terminator() {
    assert_eq!(chunked_head(b"\r\n"), Ok(0));
    // The same connection closing two bytes earlier isn't a complete reply.
    let short = chunked_head(b"");
    assert!(
        short.is_err(),
        "interrupted HTTP message returned {short:?}"
    );
}

#[test]
fn chunked_head_requires_an_empty_trailer_section() {
    assert_eq!(chunked_head(b"\r\n"), Ok(0));
    let with_field = chunked_head(b"X-Diagnostic: ok\r\n\r\n");
    assert!(
        with_field.is_err(),
        "unexpected trailer returned {with_field:?}"
    );
}

#[test]
fn a_declared_chunk_coding_cannot_be_read_as_close_delimited_json() {
    // Changing the peer version cannot turn an unchunked entity into a
    // chunked one.
    for version in ["1.1", "1.0"] {
        let response = format!(
            "HTTP/{version} 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: application/json\r\n\r\n{{\"seq\":0}}"
        );
        let result = with_peer(response.as_bytes(), |c| c.log_head());
        assert!(result.is_err(), "HTTP/{version}: {result:?}");
    }
}

#[test]
fn adding_small_independent_extension_fields_does_not_hide_the_log_head() {
    for extensions in [126, 127] {
        let mut reply = String::from(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 9\r\n",
        );
        for i in 0..extensions {
            reply.push_str(&format!("X-Future-{i}: 1\r\n"));
        }
        reply.push_str("\r\n{\"seq\":4}");
        assert!(reply.len() < 4096);
        assert_eq!(
            with_peer(reply.as_bytes(), |c| c.log_head()),
            Ok(4),
            "{extensions} optional fields"
        );
    }
}

#[test]
fn extension_fields_obey_the_byte_budget_without_hiding_late_fields() {
    let start = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 9\r\n";
    let head = format!("{start}{}", "x:\r\n".repeat(16000));
    let read = |tail: &str| {
        let reply = format!("{head}{tail}\r\n{{\"seq\":4}}");
        with_peer(reply.as_bytes(), |c| c.log_head())
    };
    let pad = 65536 - head.len() - "p:\r\n\r\n".len();
    assert_eq!(read(&format!("p:{}\r\n", "x".repeat(pad))), Ok(4));
    for tail in [
        format!("p:{}\r\n", "x".repeat(pad + 1)),
        "bad field: value\r\n".into(),
        "Content-Type: application/json\r\n".into(),
    ] {
        assert!(matches!(read(&tail), Err(RemoteError::Protocol(_))));
    }
}

#[test]
fn json_media_type_is_one_value_even_with_parameters() {
    let head = |media: &str| {
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {media}\r\nContent-Length: 9\r\n\r\n{{\"seq\":0}}"
        );
        with_peer(reply.as_bytes(), |c| c.log_head())
    };
    // A comma in a quoted parameter is data, not a second media type.
    assert_eq!(head("application/json; note=\"a,b\""), Ok(0));
    let two_types = head("application/json; charset=UTF-8, text/plain");
    assert!(
        two_types.is_err(),
        "conflicting content types returned {two_types:?}"
    );
}

#[test]
fn a_definite_refusal_requires_one_complete_chunked_representation() {
    let body = r#"{"error":{"code":"precondition_failed","message":"stale"}}"#;
    let exchange = |version: &str, media: &str, wire: &str| {
        let reply = format!(
            "HTTP/{version} 412 Precondition Failed\r\nContent-Type: {media}\r\nTransfer-Encoding: chunked\r\n\r\n{wire}"
        );
        with_peer(reply.as_bytes(), |c| c.create_vault(b"header"))
    };
    let chunks = format!("{:x}\r\n{body}\r\n0\r\n", body.len());
    let complete = format!("{chunks}\r\n");
    let media = "application/json";
    assert_eq!(
        exchange("1.1", media, &complete),
        Err(RemoteError::PreconditionFailed)
    );
    for result in [
        exchange("1.1", media, &chunks),
        exchange("1.1", media, &format!("{chunks}X-Extra: yes\r\n\r\n")),
        exchange(
            "1.1",
            "application/json; charset=utf-8, application/json",
            &complete,
        ),
        exchange("1.0", media, body),
    ] {
        assert!(matches!(result, Err(RemoteError::Network(_))), "{result:?}");
    }
}

#[test]
fn a_missing_result_cannot_change_a_present_immutable_id_to_absent() {
    let a = [1; 32];
    let b = [2; 32];
    let ask = |missing: &[[u8; 32]]| {
        let body =
            serde_json::json!({"missing": missing.iter().map(hex::encode).collect::<Vec<_>>()});
        let body = body.to_string();
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        with_peer(reply.as_bytes(), |c| c.missing_blobs(&[a, b, a]))
    };
    assert_eq!(ask(&[b]), Ok(vec![b]));
    assert_eq!(ask(&[a, b, a]), Ok(vec![a, b, a]));
    // The intervening b makes the ambiguity observable: a was omitted
    // (present) before b but then reported missing after b. No deletes in v1.
    assert!(matches!(ask(&[b, a]), Err(RemoteError::Protocol(_))));
}

#[test]
fn a_media_type_parameter_is_a_token_or_complete_quoted_string() {
    let read = |params: &str| {
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json{params}\r\nContent-Length: 9\r\n\r\n{{\"seq\":0}}"
        );
        with_peer(reply.as_bytes(), |c| c.log_head())
    };
    assert_eq!(read(" \t; note=\"\\\"a,b\"; extra=\"\""), Ok(0));
    for invalid in [
        "; note=",
        "; note=\"unterminated",
        "; note=\"ok\"other",
        "; note=a,b",
    ] {
        assert!(read(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn equal_content_lengths_frame_json_but_do_not_make_singleton_metadata() {
    let field = "Content-Length: 9, 09\r\n";
    let json =
        format!("HTTP/1.1 200 OK\r\n{field}Content-Type: application/json\r\n\r\n{{\"seq\":0}}");
    assert_eq!(with_peer(json.as_bytes(), |c| c.log_head()), Ok(0));
    let id = blake3::hash(b"123456789");
    let head = format!(
        "HTTP/1.1 200 OK\r\n{field}Content-Type: application/octet-stream\r\nETag: \"{}\"\r\nAccept-Ranges: bytes\r\n\r\n",
        id.to_hex()
    );
    assert!(matches!(
        with_peer(head.as_bytes(), |c| c.has_blob(id.as_bytes())),
        Err(RemoteError::Protocol(_))
    ));
}

#[test]
fn chunk_coding_on_a_bodyless_head_is_not_evidence_of_absence() {
    let reply = b"HTTP/1.1 404 Not Found\r\nTransfer-Encoding: chunked\r\n\r\n";
    assert!(matches!(
        with_peer(reply, |c| c.has_blob(&[0; 32])),
        Err(RemoteError::Protocol(_))
    ));
}

fn refusal_headers(headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 412 Precondition Failed\r\nContent-Type: application/json\r\n{headers}Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

#[test]
fn nonempty_encoded_400_is_not_the_bare_framing_refusal() {
    // One complete gzip member encoding zero bytes; the wire message
    // contains a body, but it does not encode a JSON error envelope.
    let empty_gzip = [
        31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    ];
    let mut reply = b"HTTP/1.1 400 Bad Request\r\nContent-Encoding: gzip\r\nContent-Length: 20\r\nConnection: close\r\n\r\n".to_vec();
    reply.extend_from_slice(&empty_gzip);
    let got = with_peer(&reply, |c| c.create_vault(b"header"));
    assert!(matches!(got, Err(RemoteError::Network(_))), "{got:?}");
}

#[test]
fn contradictory_validator_on_put_refusal_requires_readback() {
    let headers = format!("ETag: \"{}\"\r\n", blake3::hash(b"other").to_hex());
    let reply = refusal_headers(
        &headers,
        r#"{"error":{"code":"precondition_failed","message":"stale"}}"#,
    );
    let got = with_peer(reply.as_bytes(), |c| c.create_vault(b"header"));
    assert!(matches!(got, Err(RemoteError::Network(_))), "{got:?}");
}

#[test]
fn only_head_mismatch_assigns_a_type_to_the_head_extension() {
    let reply = refusal_headers(
        "",
        r#"{"error":{"code":"precondition_failed","message":"stale"},"head":{"version":2}}"#,
    );
    assert_eq!(
        with_peer(reply.as_bytes(), |c| c.create_vault(b"header")),
        Err(RemoteError::PreconditionFailed)
    );
}

#[test]
fn extension_member_names_are_interchangeable_outside_head_mismatch() {
    for field in ["future", "head"] {
        let body = format!(
            r#"{{"error":{{"code":"precondition_failed","message":"stale"}},"{field}":null,"{field}":1}}"#
        );
        let reply = refusal_headers("", &body);
        assert_eq!(
            with_peer(reply.as_bytes(), |c| c.create_vault(b"h")),
            Err(RemoteError::PreconditionFailed),
            "unknown extension {field}"
        );
    }
}

#[test]
fn ignored_conflict_head_does_not_disable_envelope_validation() {
    let exchange = |extension| {
        let body = format!(
            r#"{{"error":{{"code":"precondition_failed","message":"stale"}},{extension}}}"#
        );
        let reply = refusal_headers("", &body);
        with_peer(reply.as_bytes(), |c| c.create_vault(b"h"))
    };
    assert_eq!(
        exchange(r#""head":null,"head":1"#),
        Err(RemoteError::PreconditionFailed)
    );
    assert!(matches!(
        exchange(r#""head":{"version":}"#),
        Err(RemoteError::Network(_))
    ));
}

#[test]
fn conflict_code_selects_the_head_schema_regardless_of_member_order() {
    let exchange = |fields, code| {
        let body = format!(r#"{{{fields},"error":{{"code":"{code}","message":"conflict"}}}}"#);
        let reply = format!(
            "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        with_peer(reply.as_bytes(), |c| c.append_log(&[1; 16], b"r", Some(0)))
    };
    let duplicate = r#""head":1,"head":2"#;
    assert_eq!(
        exchange(duplicate, "record_id_conflict"),
        Err(RemoteError::RecordIdConflict)
    );
    assert!(matches!(
        exchange(duplicate, "head_mismatch"),
        Err(RemoteError::Protocol(_))
    ));
    assert_eq!(
        exchange(r#""head":1"#, "head_mismatch"),
        Err(RemoteError::HeadMismatch { head: 1 })
    );
}

#[test]
fn json_size_limit_includes_the_last_byte_of_an_extension() {
    let mut body =
        r#"{"error":{"code":"precondition_failed","message":"stale"},"future":""#.to_owned();
    body.push_str(&"x".repeat(1_048_576 - body.len() - 2));
    body.push_str("\"}");
    let read = |body: &str| {
        with_peer(refusal_headers("", body).as_bytes(), |c| {
            c.create_vault(b"h")
        })
    };
    assert_eq!(read(&body), Err(RemoteError::PreconditionFailed));
    body.push(' ');
    assert!(matches!(read(&body), Err(RemoteError::Network(_))));
}

#[test]
fn head_errors_and_successful_json_both_require_identity_coding() {
    for (coding, valid) in [
        ("IdEnTiTy", true),
        ("compress", false),
        ("identity, gzip", false),
    ] {
        let head = format!("HTTP/1.1 404 Not Found\r\nContent-Encoding: {coding}\r\n\r\n");
        assert_eq!(
            with_peer(head.as_bytes(), |c| c.has_blob(&[0; 32])).ok(),
            valid.then_some(false)
        );
        let body = r#"{"seq":7}"#;
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: {coding}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        assert_eq!(
            with_peer(reply.as_bytes(), |c| c.log_head()).ok(),
            valid.then_some(7)
        );
    }
}

#[test]
fn redirection_empty_status_and_wrong_media_type_are_not_write_results() {
    use ssync_net::RemoteResult;
    for reply in [
        "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.1 205 Reset Content\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.1 304 Not Modified\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: /other\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.1 401 Unauthorized\r\nContent-Type: text/plain\r\nContent-Length: 46\r\n\r\n{\"error\":{\"code\":\"unauthorized\",\"message\":\"\"}}",
    ] {
        let tag = blake3::hash(b"old").to_hex();
        let check = |got: RemoteResult<()>, conditional: bool| {
            assert!(
                matches!(got, Err(RemoteError::Network(_)))
                    || (!conditional && matches!(got, Err(RemoteError::Protocol(_)))),
                "{reply:?}: {got:?}"
            );
        };
        check(with_peer(reply.as_bytes(), |c| c.create_vault(b"h")), true);
        check(
            with_peer(reply.as_bytes(), |c| c.replace_vault(b"h", tag.as_str())),
            true,
        );
        check(
            with_peer(reply.as_bytes(), |c| {
                c.put_blob(blake3::hash(b"b").as_bytes(), b"b").map(drop)
            }),
            false,
        );
        check(
            with_peer(reply.as_bytes(), |c| {
                c.append_log(&[1; 16], b"r", None).map(drop)
            }),
            false,
        );
    }
}

#[test]
fn append_absence_requires_a_complete_not_found_reply() {
    let body = r#"{"error":{"code":"not_found","message":"no header"}}"#;
    let reply = |length, media| {
        format!(
            "HTTP/1.1 404 Not Found\r\nContent-Type: {media}\r\nContent-Length: {length}\r\n\r\n{body}"
        )
    };
    let call = |r: String| with_peer(r.as_bytes(), |c| c.append_log(&[1; 16], b"r", None));
    assert_eq!(
        call(reply(body.len(), "application/json")),
        Err(RemoteError::NotFound)
    );
    for invalid in [
        reply(body.len() + 1, "application/json"),
        reply(body.len(), "text/html"),
    ] {
        let got = call(invalid);
        assert!(
            matches!(got, Err(RemoteError::Network(_) | RemoteError::Protocol(_))),
            "{got:?}"
        );
    }
}

#[test]
fn informational_response_is_not_the_final_vault_reply() {
    let reply =
        b"HTTP/1.1 103 Early Hints\r\n\r\nHTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n";
    assert_eq!(with_peer(reply, |c| c.create_vault(b"h")), Ok(()));
}

#[test]
fn empty_put_success_requires_protocol_framing() {
    for (tail, ok) in [
        ("Content-Length: 0\r\n\r\n", true),
        ("Connection: close\r\n\r\n", false),
        ("Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n", false),
        ("Content-Length: 1\r\n\r\nx", false),
    ] {
        let reply = format!("HTTP/1.1 201 Created\r\n{tail}");
        let blob = with_peer(reply.as_bytes(), |c| {
            c.put_blob(blake3::hash(b"b").as_bytes(), b"b")
        });
        let header = with_peer(reply.as_bytes(), |c| c.create_vault(b"h"));
        assert_eq!(blob.is_ok(), ok, "{blob:?}");
        assert_eq!(header.is_ok(), ok, "{header:?}");
        if !ok {
            assert!(matches!(blob, Err(RemoteError::Protocol(_))));
            assert!(matches!(header, Err(RemoteError::Network(_))));
        }
    }
}

#[test]
fn protocol_json_is_utf8_including_extensions() {
    // Serde skips an extension's value; the enclosing wire representation
    // must still be UTF-8 (PROTOCOL section 2).
    let json = |status, body: &[u8]| {
        let mut reply = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        reply.extend_from_slice(body);
        reply
    };
    let ack = json("201 Created", b"{\"seq\":1,\"future\":\"\xff\"}");
    let result = with_peer(&ack, |c| c.append_log(&[1; 16], b"r", Some(0)));
    let refusal = json("412 Precondition Failed", b"{\"error\":{\"code\":\"precondition_failed\",\"message\":\"refused\"},\"future\":\"\xff\"}");
    let create = with_peer(&refusal, |c| c.create_vault(b"h"));
    assert!(
        matches!(result, Err(RemoteError::Protocol(_)))
            && matches!(create, Err(RemoteError::Network(_))),
        "append={result:?}, create={create:?}"
    );
}

#[test]
fn accept_ranges_unit_is_case_insensitive() {
    let hash = blake3::hash(b"abc");
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 3\r\nETag: \"{}\"\r\nAccept-Ranges: Bytes\r\n\r\nabc",
        hash.to_hex()
    );
    assert_eq!(
        with_peer(response.as_bytes(), |c| c.get_blob(hash.as_bytes())),
        Ok(b"abc".to_vec())
    );
}

#[test]
fn streamed_vault_response_must_not_announce_a_trailer() {
    let hash = blake3::hash(b"h").to_hex();
    // A trailer is not a substitute for the initial validator. Even if a good
    // validator is present up front, the announcement alone is disqualifying.
    for (initial, trailer) in [
        (String::new(), format!("ETag: \"{hash}\"\r\n")),
        (format!("ETag: \"{hash}\"\r\n"), String::new()),
    ] {
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n{initial}Transfer-Encoding: chunked\r\nTrailer: ETag\r\n\r\n1\r\nh\r\n0\r\n{trailer}\r\n"
        );
        let result = with_peer(reply.as_bytes(), |c| c.get_vault());
        assert!(
            matches!(
                result,
                Err(RemoteError::Protocol(_) | RemoteError::Network(_))
            ),
            "{result:?}"
        );
    }
}

#[test]
fn announced_trailer_on_put_invalidates_the_whole_reply() {
    let tag = blake3::hash(b"old").to_hex();
    let body = r#"{"error":{"code":"precondition_failed","message":"stale"}}"#;
    let reply = format!(
        "HTTP/1.1 412 Precondition Failed\r\nContent-Type: application/json\r\nTrailer: ETag\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\nETag: \"{tag}\"\r\n\r\n",
        body.len()
    );
    for result in [
        with_peer(reply.as_bytes(), |c| c.create_vault(b"new")),
        with_peer(reply.as_bytes(), |c| c.replace_vault(b"new", &tag)),
    ] {
        assert!(matches!(result, Err(RemoteError::Network(_))), "{result:?}");
    }
    let blob = with_peer(
        b"HTTP/1.1 201 Created\r\nTrailer: Other\r\nContent-Length: 0\r\n\r\n",
        |c| c.put_blob(blake3::hash(b"b").as_bytes(), b"b"),
    );
    assert!(
        matches!(
            blob,
            Err(RemoteError::Protocol(_) | RemoteError::Network(_))
        ),
        "{blob:?}"
    );
}

#[test]
fn a_refusal_must_account_for_every_transfer_coding() {
    let body = r#"{"error":{"code":"precondition_failed","message":"stale"}}"#;
    let chunks = format!("{:x}\r\n{body}\r\n0\r\n\r\n", body.len());
    for (fields, wire_body, usable) in [
        ("Transfer-Encoding: ChUnKeD\r\n", chunks.as_str(), true),
        ("Transfer-Encoding: gzip\r\n", body, false),
        ("Transfer-Encoding: gzip, chunked\r\n", body, false),
        (
            "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n",
            chunks.as_str(),
            false,
        ),
    ] {
        let reply = format!(
            "HTTP/1.1 412 Precondition Failed\r\nContent-Type: application/json\r\n{fields}\r\n{wire_body}"
        );
        let result = with_peer(reply.as_bytes(), |c| c.create_vault(b"new"));
        if usable {
            assert_eq!(result, Err(RemoteError::PreconditionFailed));
        } else {
            assert!(
                matches!(result, Err(RemoteError::Network(_))),
                "{fields}: {result:?}"
            );
        }
    }
}

#[test]
fn unsupported_transfer_coding_is_not_usable_on_get_or_head_either() {
    let get = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: identity\r\n\r\n{\"seq\":7}";
    assert!(matches!(
        with_peer(get, |c| c.log_head()),
        Err(RemoteError::Protocol(_))
    ));
    let head = b"HTTP/1.1 404 Not Found\r\nTransfer-Encoding: gzip\r\n\r\n";
    assert!(matches!(
        with_peer(head, |c| c.has_blob(&[0; 32])),
        Err(RemoteError::Protocol(_))
    ));
}

#[test]
fn optional_put_validator_cannot_contradict_vault_bytes() {
    let old = blake3::hash(b"old").to_hex();
    let response = format!("HTTP/1.1 200 OK\r\nContent-Length: 0\r\nETag: \"{old}\"\r\n\r\n");
    let result = with_peer(response.as_bytes(), |c| {
        c.replace_vault(b"new", old.as_str())
    });
    assert!(matches!(result, Err(RemoteError::Network(_))), "{result:?}");
}

#[test]
fn blob_ack_requires_literal_zero_and_a_noncontradictory_validator() {
    for headers in [
        "Content-Length: 00\r\n".to_owned(),
        format!(
            "Content-Length: 0\r\nETag: \"{}\"\r\n",
            blake3::hash(b"other").to_hex()
        ),
    ] {
        let reply = format!("HTTP/1.1 201 Created\r\n{headers}\r\n");
        let outcome = with_peer(reply.as_bytes(), |c| {
            c.put_blob(blake3::hash(b"b").as_bytes(), b"b")
        });
        assert!(
            matches!(outcome, Err(RemoteError::Protocol(_))),
            "{outcome:?}"
        );
    }
}

#[test]
fn unrelated_refusals_are_not_an_answer_even_on_head() {
    let error = br#"{"error":{"code":"hash_mismatch","message":"mismatch"}}"#;
    let head = format!(
        "HTTP/1.1 422 Unprocessable Content\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        error.len()
    );
    let got = with_peer(head.as_bytes(), |c| c.has_blob(&[0; 32]));
    assert!(matches!(got, Err(RemoteError::Protocol(_))), "{got:?}");
    let get = [head.as_bytes(), error].concat();
    let got = with_peer(&get, |c| c.get_blob(&[0; 32]));
    assert!(matches!(got, Err(RemoteError::Protocol(_))), "{got:?}");
}

#[test]
fn internal_storage_error_is_not_a_definite_refusal() {
    let body = r#"{"error":{"code":"insufficient_storage","message":"disk full"}}"#;
    let reply = format!(
        "HTTP/1.1 507 Insufficient Storage\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    assert!(matches!(
        with_peer(reply.as_bytes(), |c| c.append_log(&[1; 16], b"r", None)),
        Err(RemoteError::Network(_))
    ));
}

#[test]
fn length_required_is_a_definite_vault_refusal() {
    let body = r#"{"error":{"code":"length_required","message":"Content-Length required"}}"#;
    let reply = format!(
        "HTTP/1.1 411 Length Required\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let result = with_peer(reply.as_bytes(), |c| c.create_vault(b"h"));
    assert!(
        matches!(result, Err(RemoteError::BadRequest(_))),
        "{result:?}"
    );
}

#[test]
fn closing_bare_400_depends_on_eof_not_a_header_claim() {
    // The peer helper holds its write half open until client disconnect when
    // the response contains the sentinel; Connection itself promises close.
    let open = b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\nX-Test-Peer: keep-alive\r\n\r\n";
    assert!(matches!(
        with_peer(open, |c| c.create_vault(b"h")),
        Err(RemoteError::Network(_))
    ));
    for closed in [
        b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n".as_slice(),
        b"HTTP/1.1 400 Bad Request\r\n\r\n",
        b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
    ] {
        assert!(matches!(
            with_peer(closed, |c| c.create_vault(b"h")),
            Err(RemoteError::BadRequest(_))
        ));
    }
}

#[test]
fn framed_bare_400_ignores_surplus_but_still_requires_eof() {
    for (field, closed) in [("", true), ("X-Test-Peer: keep-alive\r\n", false)] {
        let reply = format!("HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n{field}\r\nextra");
        let result = with_peer(reply.as_bytes(), |c| c.create_vault(b"h"));
        if closed {
            assert!(
                matches!(result, Err(RemoteError::BadRequest(_))),
                "{result:?}"
            );
        } else {
            assert!(matches!(result, Err(RemoteError::Network(_))), "{result:?}");
        }
    }
}

#[test]
fn unframed_silent_400_does_not_spend_the_normal_read_timeout() {
    // No length or chunk terminator. The peer holds the stream open until
    // the client gives up, so a close-delimited reader alone would deadlock.
    let reply = b"HTTP/1.1 400 Bad Request\r\nX-Test-Peer: keep-alive\r\n\r\n";
    let result = with_peer(reply, |c| c.create_vault(b"h"));
    assert!(matches!(result, Err(RemoteError::Network(_))), "{result:?}");
}

#[test]
fn chunked_json_400_uses_the_normal_body_read_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client =
        HttpRemote::new(&format!("http://{}", listener.local_addr().unwrap()), TOKEN).unwrap();
    let result = thread::scope(|scope| {
        scope.spawn(|| {
            let (mut peer, _) = listener.accept().unwrap();
            read_request(&mut peer);
            let body = r#"{"error":{"code":"bad_request","message":"invalid request"}}"#;
            write!(peer, "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n", body.len()).unwrap();
            // The size line already promises a nonempty chunk. Model network
            // latency, not EOF: the rest arrives inside the normal read budget.
            thread::sleep(Duration::from_secs(2));
            // An over-eager client may already have closed its side.
            let _ = write!(peer, "{body}\r\n0\r\n\r\n");
        });
        client.create_vault(b"header")
    });
    assert!(
        matches!(result, Err(RemoteError::BadRequest(_))),
        "{result:?}"
    );
}

#[test]
fn bare_400_close_budget_starts_after_the_chunked_body_is_complete() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client =
        HttpRemote::new(&format!("http://{}", listener.local_addr().unwrap()), TOKEN).unwrap();
    let result = thread::scope(|scope| {
        scope.spawn(|| {
            let (mut peer, _) = listener.accept().unwrap();
            read_request(&mut peer);
            peer.write_all(b"HTTP/1.1 400 Bad Request\r\nTransfer-Encoding: chunked\r\n\r\n")
                .unwrap();
            // Not known to be empty until the last chunk. Then close normally.
            thread::sleep(Duration::from_secs(2));
            let _ = peer.write_all(b"0\r\n\r\n");
        });
        client.create_vault(b"header")
    });
    assert!(
        matches!(result, Err(RemoteError::BadRequest(_))),
        "{result:?}"
    );
}

#[test]
fn bodyless_persistent_400_is_not_a_definite_vault_refusal() {
    let result = with_peer(
        b"HTTP/1.1 400 Bad Request\r\nConnection: keep-alive\r\nContent-Length: 0\r\n\r\n",
        |c| c.create_vault(b"h"),
    );
    assert!(matches!(result, Err(RemoteError::Network(_))), "{result:?}");
}
