use crate::{
    Checks,
    client::{Client, JSON, OCTETS, Reply, equal, exact_bytes, number},
    parallel,
    wire::{ByteRange, blob_id, random_bytes},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::Shutdown,
};

const MAX: usize = 16_781_312;
fn path(id: &str) -> String {
    format!("/blobs/{id}")
}
fn put(c: &Client, id: &str, bytes: &[u8]) -> Result<Reply> {
    c.upload("PUT", &path(id), &[], OCTETS, bytes)
}
fn missing(c: &Client, ids: &[&str]) -> Result<Reply> {
    c.upload(
        "POST",
        "/blobs/missing",
        &[],
        JSON,
        &serde_json::to_vec(&json!({"ids": ids}))?,
    )
}

pub fn run(c: &Client, t: &mut Checks) {
    let bytes = random_bytes(193);
    let id = blob_id(&bytes);
    let url = path(&id);
    let absent = blob_id(&random_bytes(32));
    let absent2 = blob_id(&random_bytes(32));
    t.check("blob.unknown.get.404_not_found", || {
        c.get(&path(&absent))?.error(404, "not_found")
    });
    t.check("blob.unknown.head.404", || {
        c.read("HEAD", &path(&absent), &[])?.status(404)
    });
    for (name, bad) in [
        ("short", id[..63].to_owned()),
        ("long", format!("{id}0")),
        ("uppercase", "A".repeat(64)),
        ("nonhex", "z".repeat(64)),
    ] {
        t.check(format!("blob.id.{name}.get.400_bad_request"), || {
            c.get(&path(&bad))?.error(400, "bad_request")
        });
        t.check(format!("blob.id.{name}.put.400_bad_request"), || {
            put(c, &bad, &bytes)?.error(400, "bad_request")
        });
        t.check(format!("blob.id.{name}.head.400"), || {
            c.read("HEAD", &path(&bad), &[])?.status(400)
        });
        t.check(format!("blob.missing.{name}_id.400_bad_request"), || {
            missing(c, &[&bad])?.error(400, "bad_request")
        });
    }
    t.check(
        "blob.put.chunked_without_content_length.411_length_required",
        || {
            let reader = bytes.as_slice();
            c.send(
                "PUT",
                &url,
                &[("content-type", OCTETS), ("transfer-encoding", "chunked")],
                Some(&c.token),
                reader,
            )?
            .error(411, "length_required")
        },
    );
    t.check("blob.put.zero_bytes.413_too_large", || {
        put(c, &blob_id(&[]), &[])?.error(413, "too_large")
    });
    t.check("blob.put.hash_mismatch.422", || {
        put(c, &absent, &bytes)?.error(422, "hash_mismatch")
    });
    t.check("blob.put.hash_mismatch_stores_nothing", || {
        c.get(&path(&absent))?.error(404, "not_found")
    });
    let baseline = t.check("blob.stats.before_upload", || c.stats());
    t.check("blob.put.new.201", || put(c, &id, &bytes)?.status(201));
    t.check("blob.put.idempotent_retry.200", || {
        put(c, &id, &bytes)?.status(200)
    });
    for (key, delta) in [("blob_count", 1), ("blob_bytes", bytes.len() as u64)] {
        t.check(format!("stats.{key}.counts_unique_blob_once"), || {
            let before = number(
                baseline
                    .as_ref()
                    .context("expected initial stats, got failed request")?,
                key,
            )?;
            equal(Some(delta), number(&c.stats()?, key)?.checked_sub(before))
        });
    }
    t.check("blob.put.existing_id_wrong_bytes.422_hash_mismatch", || {
        put(c, &id, &[1])?.error(422, "hash_mismatch")
    });
    t.check("blob.delete.not_supported", || {
        c.read("DELETE", &url, &[])?.error(404, "not_found")
    });
    t.check("blob.get.full_immutable_bytes", || {
        let r = c.get(&url)?;
        r.status(200)?;
        exact_bytes(&bytes, &r.body)
    });
    for method in ["GET", "HEAD"] {
        for (header, expected) in [
            ("etag", format!("\"{id}\"")),
            ("content-length", bytes.len().to_string()),
            ("accept-ranges", "bytes".into()),
        ] {
            t.check(format!("blob.{method}.{header}"), || {
                let r = c.read(method, &url, &[])?;
                r.status(200)?;
                equal(expected.as_str(), r.header(header)?)
            });
        }
        t.check(format!("blob.{method}.content-type_octets"), || {
            c.read(method, &url, &[])?.media(OCTETS)
        });
    }
    for (label, url, expected) in [
        ("no_body", url.clone(), 200),
        ("error_no_body", path(&absent), 404),
    ] {
        t.check(format!("blob.head.{label}"), || {
        // An HTTP library is allowed to hide illegal HEAD payloads. Inspect the wire.
        let mut s = c.socket()?;
        write!(s, "HEAD /v1{url} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n", c.authority, c.token)?;
        let mut reader = std::io::BufReader::new(s);
        crate::client::response::head(&mut reader)?.status(expected)?;
        equal(0, reader.read(&mut [0])?)
    });
    }
    for (name, range) in [
        ("closed", ByteRange::Closed(5, 20)),
        ("open", ByteRange::From(171)),
        ("suffix", ByteRange::Suffix(9)),
        ("clipped", ByteRange::Closed(185, 200)),
    ] {
        let header = range.header();
        for method in ["GET", "HEAD"] {
            t.check(
                format!("blob.{method}.range.{name}.206_content_range"),
                || {
                    let span = range.slice(bytes.len()).context("invalid fixture range")?;
                    let r = c.read(method, &url, &[("range", &header)])?;
                    r.status(206)?;
                    equal(
                        format!("bytes {}-{}/{}", span.start, span.end - 1, bytes.len()).as_str(),
                        r.header("content-range")?,
                    )?;
                    // 206 requires Content-Range; unlike the full 200, it may be chunked.
                    exact_bytes(if method == "HEAD" { &[] } else { &bytes[span] }, &r.body)
                },
            );
        }
    }
    t.check("blob.range.multiple_returns_full_200", || {
        let r = c.read("GET", &url, &[("range", "bytes=0-5,8-9")])?;
        r.status(200)?;
        exact_bytes(&bytes, &r.body)
    });
    for (name, range) in [
        ("past_end", "bytes=999-"),
        ("backwards", "bytes=10-5"),
        ("malformed", "bytes=abc"),
    ] {
        t.check(
            format!("blob.range.{name}.416_range_not_satisfiable"),
            || {
                c.read("GET", &url, &[("range", range)])?
                    .error(416, "range_not_satisfiable")
            },
        );
    }
    t.check("blob.missing.only_absent_in_request_order", || {
        let (a, b) = if absent > absent2 {
            (&absent, &absent2)
        } else {
            (&absent2, &absent)
        };
        let j = missing(c, &[&id, a, b])?.fields(200, &["missing"])?;
        equal(json!([a, b]), j["missing"].clone())
    });
    t.check("blob.missing.empty_request", || {
        equal(
            json!([]),
            missing(c, &[])?.fields(200, &["missing"])?["missing"].clone(),
        )
    });
    t.check("blob.missing.malformed_json.400_bad_request", || {
        c.upload("POST", "/blobs/missing", &[], JSON, b"{]")?
            .error(400, "bad_request")
    });
    t.check("blob.missing.10000_ids_accepted", || {
        let j = missing(c, &vec![id.as_str(); 10000])?.fields(200, &["missing"])?;
        equal(Some(0), j["missing"].as_array().map(Vec::len))
    });
    t.check("blob.missing.10001_ids_rejected", || {
        missing(c, &vec![id.as_str(); 10001])?.error(413, "too_large")
    });
    t.check("blob.missing.maximum_one_mib", || {
        let mut body = br#"{"ids":[]}"#.to_vec();
        body.resize(1_048_576, b' ');
        equal(
            json!([]),
            c.upload("POST", "/blobs/missing", &[], JSON, &body)?
                .fields(200, &["missing"])?["missing"]
                .clone(),
        )
    });
    t.check("blob.missing.over_one_mib.413_too_large", || {
        let mut body = br#"{"ids":[]}"#.to_vec();
        body.resize(1_048_577, b' ');
        c.upload("POST", "/blobs/missing", &[], JSON, &body)?
            .error(413, "too_large")
    });
    t.check("blob.missing.over_one_mib.413_before_body", || {
        let mut s = c.socket()?;
        write!(s, "POST /v1/blobs/missing HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Length: 1048577\r\nConnection: close\r\n\r\n", c.authority, c.token)?;
        let mut status = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(s), &mut status)?;
        equal(Some("413"), status.split_whitespace().nth(1))
    });
    t.check("blob.missing.chunked_without_length.411", || {
        let bytes = br#"{"ids":[]}"#.as_slice();
        c.send(
            "POST",
            "/blobs/missing",
            &[("content-type", JSON), ("transfer-encoding", "chunked")],
            Some(&c.token),
            bytes,
        )?
        .error(411, "length_required")
    });
    t.check("blob.put.minimum_one_byte", || {
        let b = random_bytes(1);
        let id = blob_id(&b);
        let expected = match c.get(&path(&id))?.status {
            200 => 200,
            404 => 201,
            s => anyhow::bail!("expected GET 200 or 404, got HTTP {s}"),
        };
        put(c, &id, &b)?.status(expected)
    });
    t.check("blob.put.maximum_framed", || {
        let b = random_bytes(MAX);
        let id = blob_id(&b);
        put(c, &id, &b)?.status(201)?;
        let r = c.get(&path(&id))?;
        r.status(200)?;
        exact_bytes(&b, &r.body)
    });
    t.check("blob.put.over_framed_max.413_too_large", || {
        let b = random_bytes(MAX + 1);
        put(c, &blob_id(&b), &b)?.error(413, "too_large")
    });
    let b = random_bytes(256 * 1024);
    let hash = blob_id(&b);
    t.check("blob.parallel_put.exactly_one_201_rest_200", || {
        let mut statuses = parallel(8, |_| Ok(put(c, &hash, &b)?.status))?;
        statuses.sort();
        equal(vec![200, 200, 200, 200, 200, 200, 200, 201], statuses)
    });
    t.check("blob.parallel_put.complete_immutable_bytes", || {
        let r = c.get(&path(&hash))?;
        r.status(200)?;
        exact_bytes(&b, &r.body)
    });
    truncated(c, t);
}

fn truncated(c: &Client, t: &mut Checks) {
    // The prefix itself hashes to the target. An implementation mistaking EOF for
    // successful completion would therefore publish it despite the length mismatch.
    let body = random_bytes(4096);
    let id = blob_id(&body);
    let url = path(&id);
    // Hold an upload open after a prefix, probe visibility, then deliver EOF instead of the suffix.
    let stream=t.check("blob.partial_upload.send_prefix", || {
        let mut stream = c.socket()?;
        let length = 2 * body.len();
        write!(stream, "PUT /v1{url} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: {OCTETS}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n", c.authority, c.token)?;
        stream.write_all(&body)?;
        stream.flush()?;
        Ok(stream)
    });
    for phase in ["in_progress", "truncated"] {
        if phase == "truncated" {
            t.check("blob.truncated_upload.not_acknowledged", || {
                let s = stream
                    .as_ref()
                    .context("expected open partial upload, got no socket")?;
                s.shutdown(Shutdown::Write)?;
                let mut response = Vec::new();
                match s.take(65536).read_to_end(&mut response) {
                    Ok(_) => (),
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                        ) => {}
                    Err(e) => return Err(e.into()),
                }
                if response.is_empty() {
                    return Ok(());
                } // Closing without a response is normal for incomplete HTTP.
                let first = String::from_utf8_lossy(
                    response.split(|b| *b == b'\n').next().unwrap_or_default(),
                );
                let status = first
                    .split_whitespace()
                    .nth(1)
                    .and_then(|s| s.parse::<u16>().ok());
                ensure!(
                    status.is_some_and(|s| (400..600).contains(&s)),
                    "expected close or HTTP error after truncated upload, got {first:?}"
                );
                Ok(())
            });
        }
        let started = || {
            stream
                .as_ref()
                .context("expected prefix sent, got failed raw upload")
        };
        t.check(format!("blob.{phase}.invisible_to_get"), || {
            started()?;
            c.get(&url)?.error(404, "not_found")
        });
        t.check(format!("blob.{phase}.invisible_to_head"), || {
            started()?;
            c.read("HEAD", &url, &[])?.status(404)
        });
        t.check(format!("blob.{phase}.reported_missing"), || {
            started()?;
            equal(
                json!([id]),
                missing(c, &[&id])?
                    .fields(200, &["missing"])?
                    .get("missing")
                    .cloned()
                    .unwrap_or(Value::Null),
            )
        });
    }
    drop(stream);
    t.check("blob.truncated_upload.full_retry_new_201", || {
        put(c, &id, &body)?.status(201)
    });
}
