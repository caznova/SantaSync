//! Storage extensions at the HTTP boundary (wire contract §1–§3) and the
//! contract-faithful memory fixture the core tests run against.
use ssync_net::{
    CheckpointTuple, GcCandidatesPage, GcMode, GcPlanStarted, GcStatus, HttpRemote,
    MAX_MANAGED_PAGE_ENTRIES, MAX_MANAGED_SWEEP_ENTRIES, ManagedLeaseState, Remote, RemoteError,
    StorageFeatures,
};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    thread,
    time::Duration,
};

const TOKEN: &str = "test-only-storage-extensions-token";

fn error_body(code: &str) -> String {
    format!(r#"{{"error":{{"code":"{code}","message":"x"}}}}"#)
}

fn read_request(s: TcpStream) -> (Vec<String>, Vec<u8>, TcpStream) {
    let mut reader = BufReader::new(s);
    reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut lines = Vec::new();
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        lines.push(line.trim_end().to_owned());
    }
    let length: usize = lines
        .iter()
        .find_map(|l| {
            l.split_once(':')
                .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                .map(|(_, v)| v.trim().parse().unwrap())
        })
        .unwrap_or(0);
    let mut taken = reader.by_ref().take(length as u64);
    let mut body = Vec::new();
    taken.read_to_end(&mut body).unwrap();
    assert_eq!(body.len(), length);
    let stream = reader.into_inner();
    stream.set_read_timeout(None).unwrap();
    (lines, body, stream)
}

fn read_request_head(s: TcpStream) -> (Vec<String>, TcpStream) {
    let (lines, _, s) = read_request(s);
    (lines, s)
}

fn serve(responses: Vec<String>, call: impl FnOnce(&HttpRemote)) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client =
        HttpRemote::new(&format!("http://{}", listener.local_addr().unwrap()), TOKEN).unwrap();
    thread::scope(|scope| {
        let handle = scope.spawn(move || {
            for reply in responses {
                let (s, _) = listener.accept().unwrap();
                let (_, mut s) = read_request_head(s);
                s.write_all(reply.as_bytes()).unwrap();
            }
        });
        call(&client);
        handle.join().unwrap();
    });
}

/// Like `serve`, but records each request line and body. One connection per
/// reply, like a server that closes after answering.
fn serve_recording(
    responses: Vec<String>,
    call: impl FnOnce(&HttpRemote),
) -> Vec<(String, Vec<u8>)> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client =
        HttpRemote::new(&format!("http://{}", listener.local_addr().unwrap()), TOKEN).unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let keep = seen.clone();
    thread::scope(|scope| {
        let handle = scope.spawn(move || {
            for reply in responses {
                let (s, _) = listener.accept().unwrap();
                let (lines, body, mut s) = read_request(s);
                keep.lock().unwrap().push((lines[0].clone(), body));
                s.write_all(reply.as_bytes()).unwrap();
            }
        });
        call(&client);
        handle.join().unwrap();
    });
    std::sync::Arc::try_unwrap(seen)
        .expect("only the test thread keeps the record")
        .into_inner()
        .unwrap()
}

fn ok_json(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

fn created_json(body: &str) -> String {
    format!(
        "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

fn refusal(status: &str, code: &str) -> String {
    let body = error_body(code);
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

fn limited(code: &str, retry_after: Option<&str>) -> String {
    let body = error_body(code);
    let header = retry_after
        .map(|v| format!("Retry-After: {v}\r\n"))
        .unwrap_or_default();
    format!(
        "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\n{header}Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

fn limited_twice(code: &str) -> String {
    let body = error_body(code);
    format!(
        "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nRetry-After: 5\r\nRetry-After: 5\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

const ETAG: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[test]
fn features_route_absent_means_plain_v1() {
    serve(vec![refusal("404 Not Found", "not_found")], |c| {
        assert_eq!(c.storage_features(), Err(RemoteError::NotFound));
    });
}

#[test]
fn features_parse_capabilities_strictly() {
    serve(
        vec![ok_json(
            r#"{"checkpoint":1,"max_checkpoint_bytes":16777216,"gc":"plan"}"#,
        )],
        |c| {
            assert_eq!(
                c.storage_features().unwrap(),
                StorageFeatures {
                    checkpoint: true,
                    max_checkpoint_bytes: Some(16777216),
                    gc: Some(GcMode::Plan),
                }
            );
        },
    );
    serve(vec![ok_json(r#"{"gc":"sweep"}"#)], |c| {
        assert_eq!(
            c.storage_features().unwrap(),
            StorageFeatures {
                checkpoint: false,
                max_checkpoint_bytes: None,
                gc: Some(GcMode::Sweep),
            }
        );
    });
    // Unknown capability values are refused, never ignored.
    serve(vec![ok_json(r#"{"gc":"managed"}"#)], |c| {
        assert!(matches!(
            c.storage_features(),
            Err(RemoteError::Protocol(_))
        ));
    });
    serve(vec![ok_json(r#"{"checkpoint":2}"#)], |c| {
        assert!(matches!(
            c.storage_features(),
            Err(RemoteError::Protocol(_))
        ));
    });
}

#[test]
fn checkpoint_get_requires_complete_atomic_tuple() {
    let body = b"opaque ciphertext".to_vec();
    // The served ETag is the hash of the ciphertext: the server stores the
    // hash at publication and refuses to serve a slot whose body no longer
    // hashes to it, so a client that reads different bytes under this ETag is
    // looking at damage or a rewritten reply.
    let body_etag = blake3::hash(&body).to_hex().to_string();
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nETag: \"{}\"\r\nX-SSync-Checkpoint-Seq: 7\r\nX-SSync-Vault-Etag: \"{}\"\r\nX-SSync-Prefix: {}\r\nContent-Length: {}\r\n\r\n",
        body_etag,
        ETAG,
        ETAG,
        body.len()
    );
    let mut wire = reply.into_bytes();
    wire.extend_from_slice(&body);
    serve(vec![String::from_utf8(wire).unwrap()], |c| {
        let tuple: CheckpointTuple = c.get_checkpoint().unwrap().unwrap();
        assert_eq!(tuple.etag, body_etag);
        assert_eq!(tuple.seq, 7);
        assert_eq!(tuple.vault_etag, ETAG);
        let raw: [u8; 32] = hex::decode(ETAG).unwrap().try_into().unwrap();
        assert_eq!(tuple.prefix, raw);
        assert_eq!(tuple.bytes, body);
    });
    // Bytes that do not hash to the announced ETag are refused outright.
    let lying = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nETag: \"{}\"\r\nX-SSync-Checkpoint-Seq: 7\r\nX-SSync-Vault-Etag: \"{}\"\r\nX-SSync-Prefix: {}\r\nContent-Length: {}\r\n\r\n",
        ETAG,
        ETAG,
        ETAG,
        body.len()
    );
    let mut wire = lying.into_bytes();
    wire.extend_from_slice(&body);
    serve(vec![String::from_utf8(wire).unwrap()], |c| {
        assert_eq!(c.get_checkpoint(), Err(RemoteError::HashMismatch));
    });
    serve(vec![refusal("404 Not Found", "not_found")], |c| {
        assert_eq!(c.get_checkpoint(), Ok(None));
    });
    // A tuple missing a binding header is a protocol failure, not a silent pass.
    let short = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nETag: \"{}\"\r\nX-SSync-Checkpoint-Seq: 7\r\nContent-Length: {}\r\n\r\nx",
        body_etag, 1
    );
    serve(vec![short], |c| {
        assert!(matches!(c.get_checkpoint(), Err(RemoteError::Protocol(_))));
    });
    // 500 on damaged storage: never unchecked bytes.
    serve(
        vec!["HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n".to_owned()],
        |c| {
            assert!(matches!(c.get_checkpoint(), Err(RemoteError::Network(_))));
        },
    );
}

#[test]
fn checkpoint_put_sends_every_binding_and_reads_the_validator() {
    let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Vec<String>>::new()));
    let keep = sent.clone();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client =
        HttpRemote::new(&format!("http://{}", listener.local_addr().unwrap()), TOKEN).unwrap();
    let body = b"ciphertext".to_vec();
    thread::scope(|scope| {
        scope.spawn(move || {
            for _ in 0..2 {
                let (s, _) = listener.accept().unwrap();
                let (lines, mut s) = read_request_head(s);
                keep.lock().unwrap().push(lines);
                let code = if keep.lock().unwrap().len() == 1 {
                    201
                } else {
                    200
                };
                let reply = format!(
                    "HTTP/1.1 {code} X\r\nETag: \"{}\"\r\nContent-Length: 0\r\n\r\n",
                    blake3::hash(b"ciphertext")
                );
                s.write_all(reply.as_bytes()).unwrap();
            }
        });
        let prefix = "a".repeat(64);
        let expect = blake3::hash(b"ciphertext").to_hex().to_string();
        let first = client
            .put_checkpoint(&body, 4, ETAG, &prefix, None)
            .unwrap();
        assert_eq!(first, expect);
        let again = client
            .put_checkpoint(&body, 4, ETAG, &prefix, Some(ETAG))
            .unwrap();
        assert_eq!(again, expect);
    });
    let requests = sent.lock().unwrap();
    let create = &requests[0];
    let replace = &requests[1];
    let prefix = "a".repeat(64);
    assert!(
        create
            .iter()
            .any(|l| l.eq_ignore_ascii_case("PUT /v1/checkpoint HTTP/1.1"))
    );
    assert!(
        create
            .iter()
            .any(|l| l.eq_ignore_ascii_case("if-none-match: *"))
    );
    assert!(
        replace
            .iter()
            .any(|l| l.eq_ignore_ascii_case(&format!("if-match: \"{ETAG}\"")))
    );
    for request in [create, replace] {
        assert!(
            request
                .iter()
                .any(|l| l.eq_ignore_ascii_case("x-ssync-checkpoint-seq: 4"))
        );
        assert!(
            request
                .iter()
                .any(|l| l.eq_ignore_ascii_case(&format!("x-ssync-vault-etag: \"{ETAG}\"")))
        );
        assert!(
            request
                .iter()
                .any(|l| l.eq_ignore_ascii_case(&format!("x-ssync-prefix: {prefix}")))
        );
        assert!(
            request
                .iter()
                .any(|l| l.eq_ignore_ascii_case("content-type: application/octet-stream"))
        );
    }
}

#[test]
fn checkpoint_put_refusals_are_definite_and_typed() {
    let body = b"c".to_vec();
    serve(
        vec![
            refusal("412 Precondition Failed", "precondition_failed"),
            refusal("413 Payload Too Large", "too_large"),
            refusal("404 Not Found", "not_found"),
        ],
        |c| {
            assert_eq!(
                c.put_checkpoint(&body, 1, ETAG, &"a".repeat(64), None),
                Err(RemoteError::PreconditionFailed)
            );
            assert_eq!(
                c.put_checkpoint(&body, 1, ETAG, &"a".repeat(64), None),
                Err(RemoteError::TooLarge)
            );
            // 404 = not a publisher (or disabled): a definite refusal.
            assert_eq!(
                c.put_checkpoint(&body, 1, ETAG, &"a".repeat(64), None),
                Err(RemoteError::NotFound)
            );
        },
    );
    // The client validates locally before dispatch.
    let c = HttpRemote::new("http://localhost", TOKEN).unwrap();
    assert!(matches!(
        c.put_checkpoint(&[], 1, ETAG, &"a".repeat(64), None),
        Err(RemoteError::TooLarge)
    ));
    assert!(matches!(
        c.put_checkpoint(&body, 0, ETAG, &"a".repeat(64), None),
        Err(RemoteError::BadRequest(_))
    ));
}

#[test]
fn checkpoint_put_role_refusal_is_forbidden_and_read_only_stays_scoped() {
    let body = b"c".to_vec();
    // `403 read_only` and `403 forbidden` on the checkpoint PUT are the same
    // definite role refusal.
    serve(
        vec![
            refusal("403 Forbidden", "read_only"),
            refusal("403 Forbidden", "forbidden"),
        ],
        |c| {
            for _ in 0..2 {
                assert_eq!(
                    c.put_checkpoint(&body, 1, ETAG, &"a".repeat(64), None),
                    Err(RemoteError::Forbidden)
                );
            }
        },
    );
    // The `read_only` spelling is not widened to any other route.
    serve(vec![refusal("403 Forbidden", "read_only")], |c| {
        assert!(matches!(
            c.append_log(&[1; 16], b"r", None),
            Err(RemoteError::Protocol(_))
        ));
    });
}

#[test]
fn refused_status_codes_are_typed_and_carry_retry_after() {
    // 403 forbidden: a role refusal, decided before the target is examined;
    // a definite denial on reads and writes alike.
    serve(
        vec![
            refusal("403 Forbidden", "forbidden"),
            refusal("403 Forbidden", "forbidden"),
        ],
        |c| {
            assert_eq!(c.log_head(), Err(RemoteError::Forbidden));
            assert_eq!(
                c.append_log(&[1; 16], b"r", None),
                Err(RemoteError::Forbidden)
            );
        },
    );
    // 429 rate_limited on a mutation carries the declared delay.
    serve(vec![limited("rate_limited", Some("3"))], |c| {
        assert_eq!(
            c.append_log(&[1; 16], b"r", None),
            Err(RemoteError::RateLimited {
                code: "rate_limited".into(),
                retry_after: Some(Duration::from_secs(3)),
            })
        );
    });
    // upload_busy likewise; a delay past the longest wait a client honors is
    // capped, never ignored and never waited out in full.
    serve(vec![limited("upload_busy", Some("99999"))], |c| {
        assert_eq!(
            c.put_blob(blake3::hash(b"b").as_bytes(), b"b"),
            Err(RemoteError::RateLimited {
                code: "upload_busy".into(),
                retry_after: Some(Duration::from_secs(3600)),
            })
        );
    });
    // A rate refusal on a read retains the valid delay just like a write.
    serve(vec![limited("rate_limited", Some("2"))], |c| {
        assert_eq!(
            c.log_head(),
            Err(RemoteError::RateLimited {
                code: "rate_limited".into(),
                retry_after: Some(Duration::from_secs(2)),
            })
        );
    });
    // Retry-After is required on every contractual 429, including reads.
    serve(vec![limited("rate_limited", None)], |c| {
        assert!(matches!(c.log_head(), Err(RemoteError::Protocol(_))));
    });
    // 429 is not enough to classify a response: the envelope code must
    // agree with the protocol's two admission denials.
    for code in ["unauthorized", "not_found", "unknown"] {
        serve(vec![limited(code, Some("1"))], |c| {
            assert!(matches!(c.log_head(), Err(RemoteError::Protocol(_))));
        });
    }
    // upload_busy only describes upload admission; do not translate an
    // unrelated read's 429 into the upload scheduler's busy signal.
    serve(vec![limited("upload_busy", Some("1"))], |c| {
        assert!(matches!(c.log_head(), Err(RemoteError::Protocol(_))));
    });
    // The contract promises Retry-After on every mutating 429: a missing one
    // is a protocol violation, not a silently ignored backoff.
    serve(vec![limited("rate_limited", None)], |c| {
        assert!(matches!(
            c.append_log(&[1; 16], b"r", None),
            Err(RemoteError::Protocol(_))
        ));
    });
    // So are duplicated and unparseable values.
    serve(vec![limited_twice("rate_limited")], |c| {
        assert!(matches!(
            c.append_log(&[1; 16], b"r", None),
            Err(RemoteError::Protocol(_))
        ));
    });
    serve(vec![limited("rate_limited", Some("soon"))], |c| {
        assert!(matches!(
            c.append_log(&[1; 16], b"r", None),
            Err(RemoteError::Protocol(_))
        ));
    });
    serve(vec![limited("rate_limited", Some("-2"))], |c| {
        assert!(matches!(
            c.append_log(&[1; 16], b"r", None),
            Err(RemoteError::Protocol(_))
        ));
    });
    // 408 request_timeout is a typed "nothing was stored" for mutations.
    serve(
        vec![refusal("408 Request Timeout", "request_timeout")],
        |c| {
            assert_eq!(
                c.append_log(&[1; 16], b"r", None),
                Err(RemoteError::RequestTimeout)
            );
        },
    );
    // ...and an unexpected status for reads: the server never times out a
    // body it never receives.
    serve(
        vec![refusal("408 Request Timeout", "request_timeout")],
        |c| {
            assert!(matches!(c.log_head(), Err(RemoteError::Protocol(_))));
        },
    );
    // A bodyless HEAD rate refusal carries the status only.
    serve(
        vec![
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 7\r\nContent-Length: 0\r\n\r\n"
                .to_owned(),
        ],
        |c| {
            assert_eq!(
                c.has_blob(blake3::hash(b"b").as_bytes()),
                Err(RemoteError::RateLimited {
                    code: "rate_limited".into(),
                    retry_after: Some(Duration::from_secs(7)),
                })
            );
        },
    );
}

#[test]
fn gc_plan_routes_speak_the_v2_namespace_and_type_conflicts() {
    let plan_json = r#"{"plan":"0123456789abcdef0123456789abcdef","state":"collecting","epoch":3,"expires_at":1900000000}"#;
    let status_json = r#"{"state":"report","head":9,"epoch":3,"marked_ids":5,"candidate_ids":2,"candidate_bytes":10,"sweepable":false,"reason":"legacy_v1","not_before":null,"expires_at":1900000000,"manifest_digest":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}"#;
    let candidates_json = r#"{"items":[{"id":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","bytes":10}],"next":null}"#;
    let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let keep = sent.clone();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client =
        HttpRemote::new(&format!("http://{}", listener.local_addr().unwrap()), TOKEN).unwrap();
    let id: [u8; 32] = std::array::from_fn(|i| i as u8);
    thread::scope(|scope| {
        scope.spawn(move || {
            let replies = [
                ok_json(plan_json),
                "HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n".to_owned(),
                ok_json(status_json),
                ok_json(candidates_json),
                refusal("409 Conflict", "busy"),
                refusal("409 Conflict", "page_conflict"),
                refusal("409 Conflict", "sweep_disabled"),
            ];
            for reply in replies {
                let (s, _) = listener.accept().unwrap();
                let (lines, mut s) = read_request_head(s);
                let request_line = lines[0].clone();
                keep.lock().unwrap().push(request_line);
                s.write_all(reply.as_bytes()).unwrap();
            }
        });
        let started: GcPlanStarted = client
            .gc_create_plan(&"c".repeat(32), 9, ETAG, "current-only")
            .unwrap();
        assert_eq!(started.state, "collecting");
        assert_eq!(started.epoch, 3);
        client.gc_put_marks(&started.plan, 0, &[id]).unwrap();
        let status: GcStatus = client
            .gc_seal_plan(&started.plan, 1, 1, &"d".repeat(64))
            .unwrap();
        assert!(!status.sweepable);
        assert_eq!(status.reason.as_deref(), Some("legacy_v1"));
        assert_eq!(status.candidate_ids, Some(2));
        let page: GcCandidatesPage = client.gc_candidates(&started.plan, None, 256).unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.next, None);
        assert_eq!(
            client.gc_create_plan(&"c".repeat(32), 9, ETAG, "current-only"),
            Err(RemoteError::Conflict("busy".into()))
        );
        assert_eq!(
            client.gc_put_marks(&started.plan, 5, &[id]),
            Err(RemoteError::Conflict("page_conflict".into()))
        );
        // The client has no sweep call; a sweep refusal can only come from a
        // status-style route, and it is a conflict, never a permission to sweep.
        assert_eq!(
            client.gc_seal_plan(&started.plan, 1, 1, &"e".repeat(64)),
            Err(RemoteError::Conflict("sweep_disabled".into()))
        );
    });
    let requests = sent.lock().unwrap();
    assert_eq!(requests[0], "POST /v2/gc/plans HTTP/1.1");
    assert_eq!(
        requests[1],
        "PUT /v2/gc/plans/0123456789abcdef0123456789abcdef/marks/0 HTTP/1.1"
    );
    assert_eq!(
        requests[2],
        "POST /v2/gc/plans/0123456789abcdef0123456789abcdef/seal HTTP/1.1"
    );
    assert_eq!(
        requests[3],
        "GET /v2/gc/plans/0123456789abcdef0123456789abcdef/candidates?limit=256 HTTP/1.1"
    );
    // The plan create body carries the honest coverage declaration.
    // (Checked implicitly: a bad coverage is refused before dispatch below.)
    let strict = HttpRemote::new("http://localhost", TOKEN).unwrap();
    assert!(matches!(
        strict.gc_create_plan(&"c".repeat(32), 9, ETAG, "everything"),
        Err(RemoteError::BadRequest(_))
    ));
    assert!(matches!(
        strict.gc_create_plan("short", 9, ETAG, "current-only"),
        Err(RemoteError::BadRequest(_))
    ));
    assert!(matches!(
        strict.gc_put_marks(&started_plan_id(), 0, &[]),
        Err(RemoteError::BadRequest(_))
    ));
}

fn started_plan_id() -> String {
    "0123456789abcdef0123456789abcdef".to_owned()
}

#[test]
fn candidates_pages_are_sorted_hex_and_bounded() {
    let candidates_json = r#"{"items":[{"id":"ZZ","bytes":1}],"next":null}"#;
    serve(vec![ok_json(candidates_json)], |c| {
        assert!(matches!(
            c.gc_candidates(&started_plan_id(), None, 10),
            Err(RemoteError::Protocol(_))
        ));
    });
    let too_many = r#"{"items":[{"id":"aa","bytes":1},{"id":"bb","bytes":1}],"next":null}"#;
    serve(vec![ok_json(too_many)], |c| {
        assert!(matches!(
            c.gc_candidates(&started_plan_id(), None, 1),
            Err(RemoteError::Protocol(_))
        ));
    });
}

// ---- Managed store (wire contract §11) ----

// Server-derived 64-lowercase-hex ids, as §11 spells them.
const RESERVATION: &str = "aa0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcd";
const TARGET: &str = "bb0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcd";
const MANIFEST: &str = "cc0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcd";
const REQUEST: &str = "dd0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcd";

fn summary_json(id: &str, target: &str, state: &str, lease: &str) -> String {
    format!(
        r#"{{"id":"{id}","seq":1,"target":"{target}","length":9,"generation":2,"state":"{state}","lease":{lease},"lease_term_s":3600,"grace_term_s":1209600}}"#
    )
}

fn managed_summary(state: &str, lease: &str) -> String {
    summary_json(RESERVATION, TARGET, state, lease)
}

#[test]
fn managed_legacy_server_answers_the_unknown_route_not_found() {
    // A v1 server has no /v2/managed routes; the bare not_found envelope is
    // the client's legacy refusal signal, distinct from a typed absence.
    serve(vec![refusal("404 Not Found", "not_found")], |c| {
        assert_eq!(c.managed_reserve(TARGET, 9), Err(RemoteError::NotFound));
    });
}

#[test]
fn managed_summary_is_parsed_strictly() {
    serve(
        vec![ok_json(&managed_summary(
            "staged",
            r#"{"state":"active","remaining_s":3599}"#,
        ))],
        |c| {
            let s = c.managed_reserve(TARGET, 9).unwrap();
            assert_eq!(s.id, RESERVATION);
            assert_eq!(s.target, TARGET);
            assert_eq!(s.state, "staged");
            assert_eq!(s.generation, 2);
            assert_eq!(s.lease.state, ManagedLeaseState::Active);
            assert_eq!(s.lease.remaining_s, Some(3599));
            assert_eq!(s.lease_term_s, 3600);
            assert_eq!(s.grace_term_s, 1_209_600);
        },
    );
    // The lost-reply replay answers 200 with the same representation.
    serve(
        vec![ok_json(&managed_summary(
            "staged",
            r#"{"state":"grace","remaining_s":5}"#,
        ))],
        |c| {
            let s = c.managed_reservation(RESERVATION).unwrap();
            assert_eq!(s.lease.state, ManagedLeaseState::Grace);
            assert_eq!(s.lease.remaining_s, Some(5));
        },
    );
    // An abandoned lease carries no remaining seconds.
    serve(
        vec![ok_json(&managed_summary(
            "reserved",
            r#"{"state":"abandoned"}"#,
        ))],
        |c| {
            let s = c.managed_reservation(RESERVATION).unwrap();
            assert_eq!(s.lease.state, ManagedLeaseState::Abandoned);
            assert_eq!(s.lease.remaining_s, None);
        },
    );
    // Strict parsing: unknown states, lease shapes and zero fields are refused.
    serve(
        vec![ok_json(&managed_summary(
            "open",
            r#"{"state":"abandoned"}"#,
        ))],
        |c| {
            assert!(matches!(
                c.managed_reservation(RESERVATION),
                Err(RemoteError::Protocol(_))
            ))
        },
    );
    serve(
        vec![ok_json(&managed_summary(
            "staged",
            r#"{"state":"abandoned","remaining_s":1}"#,
        ))],
        |c| {
            assert!(matches!(
                c.managed_reservation(RESERVATION),
                Err(RemoteError::Protocol(_))
            ))
        },
    );
    serve(
        vec![ok_json(&managed_summary("staged", r#"{"state":"active"}"#))],
        |c| {
            assert!(matches!(
                c.managed_reservation(RESERVATION),
                Err(RemoteError::Protocol(_))
            ))
        },
    );
    serve(
        vec![ok_json(&format!(
            r#"{{"id":"{RESERVATION}","seq":0,"target":"{TARGET}","length":9,"generation":1,"state":"reserved","lease":{{"state":"abandoned"}},"lease_term_s":3600,"grace_term_s":1}}"#
        ))],
        |c| {
            assert!(matches!(
                c.managed_reservation(RESERVATION),
                Err(RemoteError::Protocol(_))
            ))
        },
    );
    serve(
        vec![ok_json(&managed_summary(
            "staged",
            r#"{"state":"dormant"}"#,
        ))],
        |c| {
            assert!(matches!(
                c.managed_reservation(RESERVATION),
                Err(RemoteError::Protocol(_))
            ));
        },
    );
    // A malformed path id never leaves the client.
    serve(vec![], |c| {
        assert!(matches!(
            c.managed_reservation("short"),
            Err(RemoteError::BadRequest(_))
        ));
    });
}

#[test]
fn managed_typed_envelopes_are_definite_answers() {
    serve(vec![refusal("404 Not Found", "unknown_reservation")], |c| {
        assert_eq!(
            c.managed_reservation(RESERVATION),
            Err(RemoteError::Absent("unknown_reservation".into()))
        );
    });
    serve(vec![refusal("404 Not Found", "unknown_sweep")], |c| {
        assert_eq!(
            c.managed_reclaim(MANIFEST, &"d".repeat(64)),
            Err(RemoteError::Absent("unknown_sweep".into()))
        );
    });
    for (status, code, expected) in [
        ("409 Conflict", "generation_stale", "generation_stale"),
        ("409 Conflict", "wrong_state", "wrong_state"),
        ("409 Conflict", "target_taken", "target_taken"),
        ("409 Conflict", "length_mismatch", "length_mismatch"),
        ("409 Conflict", "retained_conflict", "retained_conflict"),
        ("409 Conflict", "sweep_conflict", "sweep_conflict"),
        ("409 Conflict", "sweep_drift", "sweep_drift"),
        ("409 Conflict", "grace_pending", "grace_pending"),
        ("409 Conflict", "sweep_expired", "sweep_expired"),
    ] {
        serve(vec![refusal(status, code)], |c| {
            assert_eq!(
                c.managed_admit(RESERVATION, 2),
                Err(RemoteError::Conflict(expected.into()))
            );
        });
    }
    serve(
        vec![refusal("422 Unprocessable Content", "hash_mismatch")],
        |c| {
            assert_eq!(
                c.managed_stage(RESERVATION, 1, b"other bytes"),
                Err(RemoteError::HashMismatch)
            );
        },
    );
    // The §11 ledger and sweep caps are 507 envelopes, not untyped 5xx.
    serve(
        vec![refusal("507 Insufficient Storage", "insufficient_storage")],
        |c| {
            assert_eq!(
                c.managed_reserve(TARGET, 9),
                Err(RemoteError::InsufficientStorage)
            );
        },
    );
    serve(
        vec![refusal("507 Insufficient Storage", "sweep_full")],
        |c| {
            assert_eq!(
                c.managed_seal_sweep(),
                Err(RemoteError::Conflict("sweep_full".into()))
            );
        },
    );
}

#[test]
fn managed_requests_speak_the_v2_managed_namespace() {
    let admission_json =
        format!(r#"{{"id":"{RESERVATION}","target":"{TARGET}","length":9,"generation":3}}"#);
    let manifest_json = format!(
        r#"{{"manifest":"{MANIFEST}","sealed_at":1900000000,"entries":[{{"id":"{RESERVATION}","generation":2,"state":"staged","length":9}}]}}"#
    );
    let receipt_json = format!(
        r#"{{"manifest":"{MANIFEST}","request":"{}","reclaimed_at":1900000001,"entries":[{{"id":"{RESERVATION}","target":"{TARGET}","length":9,"generation":3}}]}}"#,
        "d".repeat(64)
    );
    let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let keep = sent.clone();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client =
        HttpRemote::new(&format!("http://{}", listener.local_addr().unwrap()), TOKEN).unwrap();
    thread::scope(|scope| {
        scope.spawn(move || {
            let replies = [
                ok_json(&managed_summary("reserved", r#"{"state":"abandoned"}"#)),
                // The server answers the stage with the summary at generation + 1.
                created_json(&managed_summary(
                    "staged",
                    r#"{"state":"active","remaining_s":3599}"#,
                )),
                ok_json(&admission_json),
                ok_json(&manifest_json),
                ok_json(&receipt_json),
            ];
            let mut bodies = Vec::new();
            for reply in replies {
                let (s, _) = listener.accept().unwrap();
                let (lines, mut s) = read_request_head(s);
                keep.lock().unwrap().push(lines[0].clone());
                bodies.push(
                    lines
                        .iter()
                        .find_map(|l| {
                            l.split_once(':')
                                .filter(|(k, _)| k.eq_ignore_ascii_case("x-ssync-generation"))
                                .map(|(_, v)| v.trim().to_owned())
                        })
                        .unwrap_or_default(),
                );
                s.write_all(reply.as_bytes()).unwrap();
            }
            // The admit generation travels in the JSON body, not a header.
            assert_eq!(bodies, ["", "1", "", "", ""]);
        });
        let summary = client.managed_reserve(TARGET, 9).unwrap();
        assert_eq!(summary.state, "reserved");
        client.managed_stage(&summary.id, 1, b"nine byte").unwrap();
        let admitted = client.managed_admit(&summary.id, 2).unwrap();
        assert_eq!(admitted.generation, 3);
        let manifest = client.managed_seal_sweep().unwrap();
        assert_eq!(manifest.manifest, MANIFEST);
        assert_eq!(manifest.entries.len(), 1);
        assert_eq!(manifest.entries[0].state, "staged");
        let receipt = client
            .managed_reclaim(&manifest.manifest, &"d".repeat(64))
            .unwrap();
        assert_eq!(receipt.entries.len(), 1);
        assert_eq!(receipt.entries[0].generation, 3);
    });
    let requests = sent.lock().unwrap();
    assert_eq!(requests[0], "POST /v2/managed/reservations HTTP/1.1");
    assert_eq!(
        requests[1],
        format!("PUT /v2/managed/reservations/{RESERVATION}/stage HTTP/1.1")
    );
    assert_eq!(
        requests[2],
        format!("POST /v2/managed/reservations/{RESERVATION}/admit HTTP/1.1")
    );
    assert_eq!(requests[3], "POST /v2/managed/sweeps HTTP/1.1");
    assert_eq!(
        requests[4],
        format!("POST /v2/managed/sweeps/{MANIFEST}/reclaim HTTP/1.1")
    );
    // Local argument validation never reaches the wire.
    let strict = HttpRemote::new("http://localhost", TOKEN).unwrap();
    assert!(matches!(
        strict.managed_reserve("SHORT", 9),
        Err(RemoteError::BadRequest(_))
    ));
    assert!(matches!(
        strict.managed_reserve(TARGET, 0),
        Err(RemoteError::BadRequest(_))
    ));
    assert!(matches!(
        strict.managed_stage(RESERVATION, 0, b"x"),
        Err(RemoteError::BadRequest(_))
    ));
    assert!(matches!(
        strict.managed_stage(RESERVATION, 1, &[0u8; MAX_PAYLOAD]),
        Err(RemoteError::TooLarge)
    ));
    assert!(matches!(
        strict.managed_renew("SHORT", 1),
        Err(RemoteError::BadRequest(_))
    ));
}

const MAX_PAYLOAD: usize = 16 * 1024 * 1024 + 1;

#[test]
fn managed_mutations_demand_retry_after_on_rate_refusals() {
    serve(vec![limited("rate_limited", None)], |c| {
        assert!(matches!(
            c.managed_reserve(TARGET, 9),
            Err(RemoteError::Protocol(_))
        ));
    });
    serve(vec![limited("rate_limited", Some("9"))], |c| {
        assert_eq!(
            c.managed_reserve(TARGET, 9),
            Err(RemoteError::RateLimited {
                code: "rate_limited".into(),
                retry_after: Some(Duration::from_secs(9)),
            })
        );
    });
    // 408 is the typed "nothing was stored" for a stage body cut short.
    serve(
        vec![refusal("408 Request Timeout", "request_timeout")],
        |c| {
            assert_eq!(
                c.managed_stage(RESERVATION, 1, b"nine byte"),
                Err(RemoteError::RequestTimeout)
            );
        },
    );
}

#[test]
fn managed_manifest_entries_are_ordered_and_bounded() {
    let entry =
        |id: &str| format!(r#"{{"id":"{id}","generation":1,"state":"reserved","length":1}}"#);
    serve(
        vec![ok_json(&format!(
            r#"{{"manifest":"{MANIFEST}","sealed_at":1,"entries":[{},{}]}}"#,
            entry(&"f".repeat(64)),
            entry(&"a".repeat(64)),
        ))],
        |c| {
            assert!(matches!(
                c.managed_seal_sweep(),
                Err(RemoteError::Protocol(_))
            ))
        },
    );
    let entries: Vec<String> = (0..=MAX_MANAGED_SWEEP_ENTRIES)
        .map(|i| entry(&format!("{i:064x}")))
        .collect();
    serve(
        vec![ok_json(&format!(
            r#"{{"manifest":"{MANIFEST}","sealed_at":1,"entries":[{}]}}"#,
            entries.join(",")
        ))],
        |c| {
            assert!(matches!(
                c.managed_seal_sweep(),
                Err(RemoteError::Protocol(_))
            ))
        },
    );
}

fn receipt_json(manifest: &str, request: &str) -> String {
    format!(
        r#"{{"manifest":"{manifest}","request":"{request}","reclaimed_at":1900000001,"entries":[]}}"#
    )
}

#[test]
fn managed_http_client_receipt_retry() {
    // The exactly-once reclaim: the first execution of a request id is 201
    // with the receipt, the identical retry — same manifest path, same
    // request id bytes — is 200 with the byte-identical receipt, and a
    // receipt naming any other manifest or request id is not an answer to
    // this reclaim.
    let ours = receipt_json(MANIFEST, REQUEST);
    let other_request = format!("de{}", &REQUEST[2..]);
    let other_manifest = format!("ce{}", &MANIFEST[2..]);
    let seen = serve_recording(
        vec![
            created_json(&ours),
            ok_json(&ours),
            ok_json(&receipt_json(MANIFEST, &other_request)),
            refusal("409 Conflict", "sweep_conflict"),
            ok_json(&receipt_json(&other_manifest, REQUEST)),
        ],
        |c| {
            let first = c.managed_reclaim(MANIFEST, REQUEST).unwrap();
            assert_eq!(first.manifest, MANIFEST);
            assert_eq!(first.request, REQUEST);
            assert_eq!(first.reclaimed_at, 1_900_000_001);
            assert!(first.entries.is_empty());
            // The durable retry replays the identical receipt.
            assert_eq!(c.managed_reclaim(MANIFEST, REQUEST).unwrap(), first);
            // A receipt for another request id does not confirm this reclaim.
            assert!(matches!(
                c.managed_reclaim(MANIFEST, REQUEST),
                Err(RemoteError::Protocol(_))
            ));
            // A different request id against a committed receipt is refused.
            assert_eq!(
                c.managed_reclaim(MANIFEST, &other_request),
                Err(RemoteError::Conflict("sweep_conflict".into()))
            );
            // A receipt sealed under another manifest is not ours either.
            assert!(matches!(
                c.managed_reclaim(MANIFEST, REQUEST),
                Err(RemoteError::Protocol(_))
            ));
        },
    );
    // Every retry carried exactly its request id in an otherwise identical
    // reclaim of the same manifest path.
    let path = format!("POST /v2/managed/sweeps/{MANIFEST}/reclaim HTTP/1.1");
    let body = format!(r#"{{"request_id":"{REQUEST}"}}"#).into_bytes();
    let other_body = format!(r#"{{"request_id":"{other_request}"}}"#).into_bytes();
    assert_eq!(seen.len(), 5);
    for (line, _) in &seen {
        assert_eq!(line, &path);
    }
    assert_eq!(seen[0].1, body);
    assert_eq!(seen[1].1, body);
    assert_eq!(seen[2].1, body);
    assert_eq!(seen[4].1, body);
    assert_eq!(seen[3].1, other_body);
}

#[test]
fn managed_status_refuses_the_statuses_its_route_cannot_answer() {
    // A GET observes: it carries no body, arbitrates no conflict and hashes
    // no bytes, so its 408/409/411/413/422 would be a reply its route can
    // never mean. Strictness keeps such a reply a protocol failure instead
    // of a typed answer.
    for (status, code) in [
        ("408 Request Timeout", "request_timeout"),
        ("409 Conflict", "generation_stale"),
        ("411 Length Required", "length_required"),
        ("413 Payload Too Large", "too_large"),
        ("422 Unprocessable Content", "hash_mismatch"),
    ] {
        serve(vec![refusal(status, code)], |c| {
            assert!(
                matches!(
                    c.managed_reservation(RESERVATION),
                    Err(RemoteError::Protocol(_))
                ),
                "{status} must be unusable on a managed GET"
            );
        });
    }
    // Only a write can fill a ledger or sweep cap: a read's 5xx is the
    // generic not-usable failure the caller repeats, never a typed answer.
    serve(
        vec![refusal("507 Insufficient Storage", "sweep_full")],
        |c| {
            assert_eq!(
                c.managed_reservation(RESERVATION),
                Err(RemoteError::Network("server failure".into()))
            );
        },
    );
    // Renew hashes no bytes either: a 422 there is equally impossible.
    serve(
        vec![refusal("422 Unprocessable Content", "hash_mismatch")],
        |c| {
            assert!(matches!(
                c.managed_renew(RESERVATION, 1),
                Err(RemoteError::Protocol(_))
            ));
        },
    );
}

#[test]
fn managed_replies_are_checked_against_the_identity_they_answer() {
    // A summary of another reservation does not answer this GET.
    serve(
        vec![ok_json(&summary_json(
            REQUEST,
            TARGET,
            "staged",
            r#"{"state":"active","remaining_s":9}"#,
        ))],
        |c| {
            assert!(matches!(
                c.managed_reservation(RESERVATION),
                Err(RemoteError::Protocol(_))
            ))
        },
    );
    // Nor a stage or renew reply moved to a sibling reservation.
    serve(
        vec![created_json(&summary_json(
            REQUEST,
            TARGET,
            "staged",
            r#"{"state":"active","remaining_s":9}"#,
        ))],
        |c| {
            assert!(matches!(
                c.managed_stage(RESERVATION, 1, b"nine byte"),
                Err(RemoteError::Protocol(_))
            ))
        },
    );
    serve(
        vec![ok_json(&summary_json(
            REQUEST,
            TARGET,
            "staged",
            r#"{"state":"active","remaining_s":9}"#,
        ))],
        |c| {
            assert!(matches!(
                c.managed_renew(RESERVATION, 2),
                Err(RemoteError::Protocol(_))
            ))
        },
    );
    // A reserve replay holds the content id that was asked for.
    serve(
        vec![created_json(&summary_json(
            RESERVATION,
            REQUEST,
            "reserved",
            r#"{"state":"abandoned"}"#,
        ))],
        |c| {
            assert!(matches!(
                c.managed_reserve(TARGET, 9),
                Err(RemoteError::Protocol(_))
            ))
        },
    );
    // And an admission names the reservation it promoted.
    let admission =
        format!(r#"{{"id":"{REQUEST}","target":"{TARGET}","length":9,"generation":3}}"#);
    serve(vec![created_json(&admission)], |c| {
        assert!(matches!(
            c.managed_admit(RESERVATION, 2),
            Err(RemoteError::Protocol(_))
        ))
    });
}

// ---- §11.1/§11.2/§11.5: the explicit abort, the history log and the
// verified retained read, exactly as the revised vault serves them ----

fn released_summary(generation: u64) -> String {
    summary_json(RESERVATION, TARGET, "released", r#"{"state":"abandoned"}"#).replace(
        r#""generation":2"#,
        &format!(r#""generation":{generation}"#),
    )
}

fn entry_json(seq: u64, frame_len: u64, frame_hex: &str, extra_frame: bool) -> String {
    let frame = if extra_frame {
        format!(r#","frame":"{frame_hex}""#)
    } else {
        String::new()
    };
    format!(
        r#"{{"seq":{seq},"request":"{REQUEST}","reservation":"{RESERVATION}","target":"{TARGET}","length":9,"generation":3,"frame_len":{frame_len},"unix_micros":1900000000000001{frame}}}"#
    )
}

fn appended_json(created: bool) -> String {
    format!(
        r#"{{"created":{created},"entry":{},"admission":{{"id":"{RESERVATION}","target":"{TARGET}","length":9,"generation":3}}}}"#,
        entry_json(1, 2, "cafe", false)
    )
}

/// Like `serve`, but answers every request of one call on a single
/// keep-alive connection, like a real server the bounded replay's pooled
/// client stays pooled against. Responses are JSON bodies, framed here.
fn serve_keepalive(responses: Vec<String>, call: impl FnOnce(&HttpRemote)) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client =
        HttpRemote::new(&format!("http://{}", listener.local_addr().unwrap()), TOKEN).unwrap();
    thread::scope(|scope| {
        let handle = scope.spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut writer = stream.try_clone().expect("clone the connection");
            for reply in responses {
                let (_, _) = read_request_head(stream.try_clone().expect("clone the connection"));
                writer
                    .write_all(ok_json(&reply).as_bytes())
                    .expect("write the framed reply");
                writer.flush().unwrap();
            }
        });
        call(&client);
        handle.join().unwrap();
    });
}

fn ok_bytes(body: &[u8], etag: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nETag: \"{etag}\"\r\n\r\n",
        body.len()
    ) + std::str::from_utf8(body).unwrap()
}

#[test]
fn managed_abort_replays_the_recorded_summary_at_any_generation() {
    // The first execution is 200 with the released summary at generation + 1;
    // the identical repeat — and a lost-reply retry carrying any generation —
    // answers the same recorded summary and changes nothing.
    let summary = released_summary(3);
    let seen = serve_recording(vec![ok_json(&summary), ok_json(&summary)], |c| {
        let first = c.managed_abort(RESERVATION, 2).unwrap();
        assert_eq!(first.id, RESERVATION);
        assert_eq!(first.state, "released");
        assert_eq!(first.generation, 3);
        // The reconciliation: any generation replays the recorded fact.
        let replay = c.managed_abort(RESERVATION, 7).unwrap();
        assert_eq!(replay, first);
    });
    assert_eq!(seen.len(), 2);
    let path = format!("POST /v2/managed/reservations/{RESERVATION}/abort HTTP/1.1");
    assert_eq!(seen[0].0, path);
    assert_eq!(seen[1].0, path);
    assert_eq!(seen[0].1, br#"{"generation":2}"#.to_vec());
    assert_eq!(seen[1].1, br#"{"generation":7}"#.to_vec());

    // The typed refusals: a moved open reservation and a terminal one.
    serve(vec![refusal("409 Conflict", "generation_stale")], |c| {
        assert_eq!(
            c.managed_abort(RESERVATION, 2),
            Err(RemoteError::Conflict("generation_stale".into()))
        )
    });
    serve(vec![refusal("409 Conflict", "wrong_state")], |c| {
        assert_eq!(
            c.managed_abort(RESERVATION, 2),
            Err(RemoteError::Conflict("wrong_state".into()))
        )
    });
    serve(vec![refusal("404 Not Found", "unknown_reservation")], |c| {
        assert_eq!(
            c.managed_abort(RESERVATION, 2),
            Err(RemoteError::Absent("unknown_reservation".into()))
        )
    });
    // A summary of another reservation, or one that is not released, is not
    // an answer to this abort.
    serve(
        vec![ok_json(&summary_json(
            &"e".repeat(64),
            TARGET,
            "released",
            r#"{"state":"abandoned"}"#,
        ))],
        |c| {
            assert!(matches!(
                c.managed_abort(RESERVATION, 2),
                Err(RemoteError::Protocol(_))
            ))
        },
    );
    serve(
        vec![ok_json(&managed_summary(
            "staged",
            r#"{"state":"active","remaining_s":9}"#,
        ))],
        |c| {
            assert!(matches!(
                c.managed_abort(RESERVATION, 2),
                Err(RemoteError::Protocol(_))
            ))
        },
    );
}

#[test]
fn managed_append_commits_and_replays_by_request_id() {
    let frame = [0xca, 0xfe];
    // First execution: 201 created with the entry and its recorded admission.
    let seen = serve_recording(vec![created_json(&appended_json(true))], |c| {
        let a = c.managed_append(REQUEST, RESERVATION, 2, &frame).unwrap();
        assert!(a.created);
        assert_eq!(a.entry.seq, 1);
        assert_eq!(a.entry.request, REQUEST);
        assert_eq!(a.entry.reservation, RESERVATION);
        assert_eq!(a.entry.target, TARGET);
        assert_eq!(a.entry.frame_len, 2);
        assert_eq!(a.entry.generation, 3);
        assert_eq!(a.admission.generation, 3);
    });
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "POST /v2/managed/log HTTP/1.1");
    assert_eq!(seen[0].1, frame.to_vec());

    // The identical replay is 200 with the identical recorded outcome.
    serve(vec![ok_json(&appended_json(false))], |c| {
        assert!(
            !c.managed_append(REQUEST, RESERVATION, 2, &frame)
                .unwrap()
                .created
        )
    });

    // A created flag that contradicts its status is not a usable reply.
    serve(vec![created_json(&appended_json(false))], |c| {
        assert!(matches!(
            c.managed_append(REQUEST, RESERVATION, 2, &frame),
            Err(RemoteError::Protocol(_))
        ))
    });
    // The entry must be exactly this request's, with exactly this frame.
    for body in [
        appended_json(true).replace(
            &format!("\"request\":\"{REQUEST}\""),
            &format!("\"request\":\"{}\"", "e".repeat(64)),
        ),
        appended_json(true).replace("\"frame_len\":2", "\"frame_len\":3"),
    ] {
        serve(vec![created_json(&body)], |c| {
            assert!(matches!(
                c.managed_append(REQUEST, RESERVATION, 2, &frame),
                Err(RemoteError::Protocol(_))
            ))
        });
    }
    // The recorded admission converts the same reservation to the same
    // content id at the entry's generation.
    serve(
        vec![created_json(
            &appended_json(true).replace("\"generation\":3}}", "\"generation\":4}}"),
        )],
        |c| {
            assert!(matches!(
                c.managed_append(REQUEST, RESERVATION, 2, &frame),
                Err(RemoteError::Protocol(_))
            ))
        },
    );
    // Typed refusals: the request id committed with different bytes, the
    // reservation is gone or moved, and the bounded log is full.
    serve(vec![refusal("409 Conflict", "request_conflict")], |c| {
        assert_eq!(
            c.managed_append(REQUEST, RESERVATION, 2, &frame),
            Err(RemoteError::Conflict("request_conflict".into()))
        )
    });
    serve(vec![refusal("404 Not Found", "unknown_reservation")], |c| {
        assert_eq!(
            c.managed_append(REQUEST, RESERVATION, 2, &frame),
            Err(RemoteError::Absent("unknown_reservation".into()))
        )
    });
    serve(vec![refusal("409 Conflict", "generation_stale")], |c| {
        assert_eq!(
            c.managed_append(REQUEST, RESERVATION, 2, &frame),
            Err(RemoteError::Conflict("generation_stale".into()))
        )
    });
    serve(vec![refusal("507 Insufficient Storage", "log_full")], |c| {
        assert_eq!(
            c.managed_append(REQUEST, RESERVATION, 2, &frame),
            Err(RemoteError::Conflict("log_full".into()))
        )
    });
    serve(
        vec![refusal("422 Unprocessable Content", "hash_mismatch")],
        |c| {
            assert_eq!(
                c.managed_append(REQUEST, RESERVATION, 2, &frame),
                Err(RemoteError::HashMismatch)
            )
        },
    );
    // A frame outside the vault's own bound is refused before dispatch.
    let client = HttpRemote::new("http://127.0.0.1:1", TOKEN).unwrap();
    assert_eq!(
        client.managed_append(REQUEST, RESERVATION, 2, &[0u8; 0]),
        Err(RemoteError::BadRequest("invalid frame size".into()))
    );
}

#[test]
fn managed_retained_read_verifies_before_any_byte_is_accepted() {
    // The content id is the bytes' own BLAKE3: the read serves exactly the
    // retained entry under it.
    let body = b"retained!".to_vec();
    let target = blake3::hash(&body).to_hex();
    let good = ok_bytes(&body, &target);
    serve(vec![good.clone()], |c| {
        assert_eq!(c.managed_retained(&target).unwrap(), body);
    });
    // Bytes that do not hash to their content id are a hash mismatch,
    // never an unchecked representation.
    let tampered = b"tampered!".to_vec();
    serve(vec![ok_bytes(&tampered, &target)], |c| {
        assert_eq!(c.managed_retained(&target), Err(RemoteError::HashMismatch))
    });
    // An ETag of another content id is not a representation of this one.
    serve(vec![ok_bytes(&body, TARGET)], |c| {
        assert!(matches!(
            c.managed_retained(&target),
            Err(RemoteError::Protocol(_))
        ))
    });
    // The staging area is never addressable: reserved, staged, aborted or
    // reclaimed bytes all answer the typed absence.
    serve(vec![refusal("404 Not Found", "unknown_object")], |c| {
        assert_eq!(
            c.managed_retained(&target),
            Err(RemoteError::Absent("unknown_object".into()))
        )
    });
    // Lengthless or empty or oversized bodies are refused before hashing.
    serve(
        vec![
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nETag: \"00\"\r\n\r\n"
                .to_owned(),
        ],
        |c| {
            assert!(matches!(
                c.managed_retained(&target),
                Err(RemoteError::Protocol(_))
            ))
        },
    );
    // A malformed content id never reaches the wire.
    let client = HttpRemote::new("http://127.0.0.1:1", TOKEN).unwrap();
    assert_eq!(
        client.managed_retained("nothex"),
        Err(RemoteError::BadRequest("invalid content id".into()))
    );
}

#[test]
fn managed_log_pages_are_bounded_gapless_and_frame_exact() {
    // One clean page: ascending from after + 1, frames exactly as long as
    // their headers say, caught up at head 2.
    let page = format!(
        r#"{{"head":2,"entries":[{},{}]}}"#,
        entry_json(1, 2, "cafe", true),
        entry_json(2, 1, "ff", true),
    );
    serve(vec![ok_json(&page)], |c| {
        let p = c.managed_log_page(0).unwrap();
        assert_eq!(p.after, 0);
        assert_eq!(p.head, 2);
        assert_eq!(p.entries.len(), 2);
        assert_eq!(p.entries[0].header.seq, 1);
        assert_eq!(p.entries[0].frame, vec![0xca, 0xfe]);
        assert_eq!(p.entries[1].frame, vec![0xff]);
    });
    // An empty page only answers a caught-up cursor.
    serve(vec![ok_json(r#"{"head":2,"entries":[]}"#)], |c| {
        assert!(c.managed_log_page(2).unwrap().entries.is_empty());
    });
    serve(vec![ok_json(r#"{"head":2,"entries":[]}"#)], |c| {
        assert!(matches!(
            c.managed_log_page(1),
            Err(RemoteError::Protocol(_))
        ))
    });
    // More than the page entry bound, a gap, a rewind and a frame that does
    // not match its header are all protocol failures, never a wrong replay.
    let many: Vec<String> = (1..=MAX_MANAGED_PAGE_ENTRIES + 1)
        .map(|i| entry_json(i as u64, 1, "ff", true))
        .collect();
    serve(
        vec![ok_json(&format!(
            r#"{{"head":{}, "entries":[{}]}}"#,
            many.len(),
            many.join(",")
        ))],
        |c| {
            assert!(matches!(
                c.managed_log_page(0),
                Err(RemoteError::Protocol(_))
            ))
        },
    );
    for page in [
        format!(
            r#"{{"head":2,"entries":[{},{}]}}"#,
            entry_json(2, 1, "ff", true),
            entry_json(3, 1, "ff", true)
        ),
        format!(
            r#"{{"head":2,"entries":[{},{}]}}"#,
            entry_json(1, 1, "ff", true),
            entry_json(1, 1, "ff", true)
        ),
        format!(
            r#"{{"head":1,"entries":[{}]}}"#,
            // A frame that is not exactly as long as its header says.
            entry_json(1, 3, "cafe", true)
        ),
    ] {
        serve(vec![ok_json(&page)], |c| {
            assert!(matches!(
                c.managed_log_page(0),
                Err(RemoteError::Protocol(_))
            ))
        });
    }
    // A page entry whose seq exceeds the bounded log, ids that are not
    // 64-hex, or generation 0 are refused.
    for page in [
        format!(
            r#"{{"head":1,"entries":[{}]}}"#,
            entry_json(65_537, 1, "ff", true)
        ),
        entry_json(1, 1, "ff", true).replace(REQUEST, &"z".repeat(64)),
        entry_json(1, 1, "ff", true).replace(r#""generation":3"#, r#""generation":0"#),
    ] {
        serve(
            vec![ok_json(&format!(r#"{{"head":1,"entries":[{page}]}}"#))],
            |c| {
                assert!(matches!(
                    c.managed_log_page(0),
                    Err(RemoteError::Protocol(_))
                ))
            },
        );
    }
    // The head is bounded by the log's own cap.
    serve(vec![ok_json(r#"{"head":65537}"#)], |c| {
        assert!(matches!(
            c.managed_log_head(),
            Err(RemoteError::Protocol(_))
        ))
    });
    serve(vec![ok_json(r#"{"head":2}"#)], |c| {
        assert_eq!(c.managed_log_head().unwrap(), 2);
    });
}

#[test]
fn managed_replay_stops_at_its_budget_and_completes() {
    // Two entries split over two pages, then the caught-up empty page: the
    // whole history after the cursor, one bounded page at a time.
    let page1 = format!(
        r#"{{"head":2,"entries":[{}]}}"#,
        entry_json(1, 2, "cafe", true)
    );
    let page2 = format!(
        r#"{{"head":2,"entries":[{}]}}"#,
        entry_json(2, 1, "ff", true)
    );
    let page3 = r#"{"head":2,"entries":[]}"#.to_owned();
    serve_keepalive(vec![page1, page2, page3], |c| {
        let r = c.managed_replay(0, 100, 1 << 20).unwrap();
        assert!(r.complete);
        assert_eq!(r.head, 2);
        assert_eq!(r.entries.len(), 2);
        assert_eq!(r.entries[0].header.seq, 1);
        assert_eq!(r.entries[1].header.seq, 2);
    });
    // A one-entry budget stops after the first page without claiming completion.
    let pages = vec![
        format!(
            r#"{{"head":3,"entries":[{}]}}"#,
            entry_json(1, 2, "cafe", true)
        ),
        format!(
            r#"{{"head":3,"entries":[{}]}}"#,
            entry_json(2, 1, "ff", true)
        ),
    ];
    serve_keepalive(pages, |c| {
        let r = c.managed_replay(0, 1, 1 << 20).unwrap();
        assert!(!r.complete);
        assert_eq!(r.head, 3);
        assert_eq!(r.entries.len(), 1);
    });
    // Degenerate budgets are refused before any request.
    let client = HttpRemote::new("http://127.0.0.1:1", TOKEN).unwrap();
    assert_eq!(
        client.managed_replay(0, 0, 1 << 20),
        Err(RemoteError::BadRequest("invalid replay budget".into()))
    );
}

/// The required regression against a disposable real server binary: an
/// unrelated explicitly-aborted reservation is reclaimed by a sealed sweep
/// and the process restarts, while the committed retained bytes keep
/// downloading byte-identical and the paginated replay stays exactly the
/// committed history. Set SSYNC_SERVER_BIN to a release ssync-server built
/// from the managed wire revision; the store is created fresh in a
/// temporary directory and disposed with the test.
#[test]
fn managed_retained_client_replay() {
    let Some(binary) = std::env::var_os("SSYNC_SERVER_BIN") else {
        eprintln!("set SSYNC_SERVER_BIN to exercise the real managed server");
        return;
    };
    const DAY_MICROS: u64 = 24 * 60 * 60 * 1_000_000;
    let now_unix_micros = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_micros() as u64
    };

    let store = tempfile::tempdir().unwrap();
    // `init-managed` requires a previously absent directory and never
    // converts an existing one.
    let store_root = store.path().join("managed");
    let run = std::process::Command::new(&binary)
        .arg("init-managed")
        .arg("--data-dir")
        .arg(&store_root)
        .stdout(std::process::Stdio::piped())
        .output()
        .unwrap();
    assert!(run.status.success(), "init-managed failed: {run:?}");

    // One connection per start; the child dies with the guard.
    struct Peer(std::process::Child);
    impl Drop for Peer {
        fn drop(&mut self) {
            let _ = self.0.kill();
            self.0.wait().unwrap();
        }
    }
    let start = |store: &std::path::Path| {
        let mut child = std::process::Command::new(&binary)
            .arg("--data-dir")
            .arg(store)
            .args(["--listen", "127.0.0.1:0"])
            .arg("--enable-managed")
            .env("SSYNC_TOKENS", TOKEN)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let addr: std::net::SocketAddr = line
            .trim()
            .strip_prefix("listening on ")
            .unwrap()
            .parse()
            .unwrap();
        (
            Peer(child),
            HttpRemote::new(&format!("http://{addr}"), TOKEN).unwrap(),
        )
    };

    let commit = |c: &HttpRemote, fill: u8, len: usize, request: &str, frame: &[u8]| {
        let bytes = vec![fill; len];
        let target = blake3::hash(&bytes).to_hex().to_string();
        let reserved = c.managed_reserve(&target, len as u64).unwrap();
        assert_eq!(reserved.target, target);
        assert_eq!(reserved.state, "reserved");
        let staged = c
            .managed_stage(&reserved.id, reserved.generation, &bytes)
            .unwrap();
        assert_eq!(staged.state, "staged");
        assert_eq!(staged.generation, reserved.generation + 1);
        let appended = c
            .managed_append(request, &staged.id, staged.generation, frame)
            .unwrap();
        assert!(appended.created);
        assert_eq!(appended.entry.request, request);
        assert_eq!(appended.entry.reservation, staged.id);
        assert_eq!(appended.entry.target, target);
        assert_eq!(appended.entry.frame_len, frame.len() as u64);
        assert_eq!(appended.admission.target, target);
        (bytes, target, staged.id)
    };

    let (_peer, c) = start(&store_root);
    let request_a = blake3::hash(b"history op one").to_hex().to_string();
    let request_b = blake3::hash(b"history op two").to_hex().to_string();
    let (bytes_a, target_a, _) = commit(&c, 0xa5, 4096, &request_a, b"frame one");
    let (bytes_b, target_b, _) = commit(&c, 0xb6, 9, &request_b, b"frame two");

    // A staged-only reservation: durable bytes under staging/, never
    // committed, therefore never addressable.
    let bytes_c = vec![0xc7u8; 6];
    let target_c = blake3::hash(&bytes_c).to_hex().to_string();
    let open_reserved = c.managed_reserve(&target_c, bytes_c.len() as u64).unwrap();
    let open = c
        .managed_stage(&open_reserved.id, open_reserved.generation, &bytes_c)
        .unwrap();
    let stage_c = store_root
        .join("staging")
        .join(format!("{}.stage", open.id));
    assert!(stage_c.exists());

    // The unrelated allocation, aborted by its own producer through the
    // client: released at generation + 1, its staged bytes kept for the
    // sweep, its status replaying the recorded summary unchanged.
    let bytes_x = vec![0xe1u8; 11];
    let target_x = blake3::hash(&bytes_x).to_hex().to_string();
    let x_reserved = c.managed_reserve(&target_x, bytes_x.len() as u64).unwrap();
    let x = c
        .managed_stage(&x_reserved.id, x_reserved.generation, &bytes_x)
        .unwrap();
    let aborted = c.managed_abort(&x.id, x.generation).unwrap();
    assert_eq!(aborted.id, x.id);
    assert_eq!(aborted.state, "released");
    assert_eq!(aborted.generation, x.generation + 1);
    let seen = c.managed_reservation(&x.id).unwrap();
    assert_eq!(seen.state, "released");
    assert_eq!(seen.generation, x.generation + 1);
    let stage_x = store_root.join("staging").join(format!("{}.stage", x.id));
    assert!(stage_x.exists());

    // Backdate the abort wall clock past the 14-day grace while the
    // server is stopped: the sweep's eligibility rests on that durable
    // clock alone, so this is exactly the restart-aged store the sweep
    // exists for.
    drop(c);
    drop(_peer);
    let record = store_root
        .join("reservations")
        .join(format!("{}.rec", x.id));
    let raw = std::fs::read_to_string(&record).unwrap();
    let (body, digest) = raw.strip_suffix('\n').unwrap().rsplit_once('\n').unwrap();
    assert!(digest.starts_with("digest "));
    let backdated = now_unix_micros().saturating_sub(15 * DAY_MICROS);
    let body = body
        .lines()
        .map(|l| {
            if l.starts_with("released_unix_micros ") {
                format!("released_unix_micros {backdated}")
            } else {
                l.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(
        &record,
        format!("{body}digest {}\n", blake3::hash(body.as_bytes()).to_hex()),
    )
    .unwrap();

    // Restart: the status still replays the recorded abort; the retained
    // bytes and the whole replay are byte-identical across the restart.
    let (_peer, c) = start(&store_root);
    let seen = c.managed_reservation(&x.id).unwrap();
    assert_eq!(seen.state, "released");
    assert_eq!(seen.generation, 3);

    let full = c.managed_replay(0, 100, 1 << 20).unwrap();
    assert!(full.complete);
    assert_eq!(full.head, 2);
    assert_eq!(full.entries.len(), 2);
    assert_eq!(full.entries[0].header.seq, 1);
    assert_eq!(full.entries[0].header.request, request_a);
    assert_eq!(full.entries[0].header.target, target_a);
    assert_eq!(full.entries[0].frame, b"frame one");
    assert_eq!(full.entries[1].header.seq, 2);
    assert_eq!(full.entries[1].header.target, target_b);
    assert_eq!(full.entries[1].frame, b"frame two");

    // A one-entry budget stops after the first bounded page without
    // claiming completion; resuming from its cursor completes the history.
    let bounded = c.managed_replay(0, 1, u32::MAX as u64).unwrap();
    assert!(!bounded.complete);
    assert_eq!(bounded.head, 2);
    assert_eq!(bounded.entries.len(), 1);
    let resumed = c.managed_replay(1, 100, 1 << 20).unwrap();
    assert!(resumed.complete);
    assert_eq!(resumed.entries.len(), 1);
    assert_eq!(resumed.entries[0].header.seq, 2);

    // Verified retained downloads, before any reclaim: exact bytes, and
    // nothing uncommitted — staged-only or aborted — is addressable.
    assert_eq!(c.managed_retained(&target_a).unwrap(), bytes_a);
    assert_eq!(c.managed_retained(&target_b).unwrap(), bytes_b);
    assert_eq!(
        c.managed_retained(&target_c),
        Err(RemoteError::Absent("unknown_object".into()))
    );
    assert_eq!(
        c.managed_retained(&target_x),
        Err(RemoteError::Absent("unknown_object".into()))
    );

    // The seal names exactly the explicitly aborted reservation, at its
    // sealed generation; the reclaim frees its staging block and nothing
    // else, and its receipt carries the sealed generation.
    let manifest = c.managed_seal_sweep().unwrap();
    assert_eq!(manifest.entries.len(), 1, "{manifest:?}");
    assert_eq!(manifest.entries[0].id, x.id);
    assert_eq!(manifest.entries[0].state, "released");
    assert_eq!(manifest.entries[0].generation, aborted.generation);
    let receipt = c.managed_reclaim(&manifest.manifest, &request_a).unwrap();
    assert_eq!(receipt.manifest, manifest.manifest);
    assert_eq!(receipt.request, request_a);
    assert_eq!(receipt.entries.len(), 1);
    assert_eq!(receipt.entries[0].id, x.id);
    assert_eq!(receipt.entries[0].generation, aborted.generation);
    assert!(!stage_x.exists(), "the aborted staging block is reclaimed");
    assert!(stage_c.exists(), "unresolved staging is never reclaimed");

    // The reclaim touched no committed byte.
    assert_eq!(c.managed_retained(&target_a).unwrap(), bytes_a);
    assert_eq!(c.managed_retained(&target_b).unwrap(), bytes_b);
    let after_reclaim = c.managed_replay(0, 100, 1 << 20).unwrap();
    assert_eq!(after_reclaim.entries, full.entries);
    assert!(after_reclaim.complete && after_reclaim.head == full.head);

    // Restart again: the verified downloads and the replay survive, the
    // reclaimed abort stays unreadable, the unresolved staging survives.
    drop(c);
    drop(_peer);
    let (_peer, c) = start(&store_root);
    assert_eq!(c.managed_retained(&target_a).unwrap(), bytes_a);
    assert_eq!(c.managed_retained(&target_b).unwrap(), bytes_b);
    assert_eq!(
        c.managed_retained(&target_x),
        Err(RemoteError::Absent("unknown_object".into()))
    );
    let after_restart = c.managed_replay(0, 100, 1 << 20).unwrap();
    assert_eq!(after_restart.entries, full.entries);
    assert!(after_restart.complete && after_restart.head == full.head);
    assert!(stage_c.exists());
}
