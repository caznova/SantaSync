//! Frame and classify a single response from one buffered header view. The
//! checker uses fresh connections, so bytes beyond a reply are never reused.
use super::{Reply, reply_codings};
use anyhow::{Context, Result, ensure};
use std::io::{BufRead, Read};
use ureq::http::{HeaderMap, HeaderName, HeaderValue};

fn line(r: &mut impl BufRead, limit: usize) -> Result<Vec<u8>> {
    let mut line = Vec::new();
    r.take(limit as u64).read_until(b'\n', &mut line)?;
    ensure!(line.ends_with(b"\r\n"), "incomplete or oversized HTTP line");
    Ok(line)
}

pub(crate) fn head(r: &mut impl BufRead) -> Result<Reply> {
    let mut bytes = Vec::new();
    let mut fields = 0;
    loop {
        let ln = line(r, 32768 - bytes.len())?;
        bytes.extend(&ln);
        if ln == b"\r\n" {
            break;
        }
        fields += 1;
    }
    let mut storage = vec![httparse::EMPTY_HEADER; fields];
    let mut parsed = httparse::Response::new(&mut storage);
    ensure!(
        parsed.parse(&bytes)?.is_complete() && parsed.version == Some(1),
        "invalid HTTP/1.1 response"
    );
    let mut headers = HeaderMap::new();
    for h in parsed.headers {
        headers.append(
            HeaderName::from_bytes(h.name.as_bytes())?,
            HeaderValue::from_bytes(h.value)?,
        );
    }
    reply_codings(&headers)?;
    ensure!(
        headers.get_all("content-length").iter().count() <= 1,
        "ambiguous response length"
    );
    ensure!(
        !(headers.contains_key("content-length") && headers.contains_key("transfer-encoding")),
        "conflicting response framing"
    );
    Ok(Reply {
        status: parsed.code.context("missing HTTP status")?,
        headers,
        body: Vec::new(),
    })
}

pub(crate) fn body(
    r: &mut impl BufRead,
    mut reply: Reply,
    method: &str,
    limit: usize,
) -> Result<Reply> {
    if method == "HEAD" || matches!(reply.status, 204 | 304) {
        return Ok(reply);
    }
    if reply.headers.contains_key("transfer-encoding") {
        loop {
            let header = line(r, 8192)?;
            let httparse::Status::Complete((used, n)) = httparse::parse_chunk_size(&header)
                .map_err(|_| anyhow::anyhow!("invalid chunk size"))?
            else {
                anyhow::bail!("incomplete chunk size")
            };
            ensure!(used == header.len(), "invalid chunk size");
            if n == 0 {
                ensure!(
                    line(r, 2)? == b"\r\n",
                    "unexpected trailer or incomplete final chunk"
                );
                break;
            }
            let start = reply.body.len();
            ensure!(n <= (limit - start) as u64, "oversized reply");
            reply.body.resize(start + n as usize, 0);
            r.read_exact(&mut reply.body[start..])?;
            ensure!(line(r, 2)? == b"\r\n", "invalid chunk terminator");
        }
    } else if let Some(cl) = reply.headers.get("content-length") {
        let cl = cl.to_str()?;
        ensure!(cl.bytes().all(|b| b.is_ascii_digit()), "invalid length");
        let n: usize = cl.parse()?;
        ensure!(n <= limit, "oversized reply");
        reply.body.resize(n, 0);
        r.read_exact(&mut reply.body)?;
    } else {
        r.take(limit as u64 + 1).read_to_end(&mut reply.body)?;
        ensure!(reply.body.len() <= limit, "oversized reply");
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_error_needs_an_empty_trailer_section_and_correct_put_tag() {
        let tag = format!("\"{}\"", crate::wire::blob_id(b"sent"));
        for (end, valid) in [
            ("\r\n", true),
            ("", false),
            ("X-Trailer: value\r\n\r\n", false),
        ] {
            let wire = format!(
                "HTTP/1.1 412 refusal\r\nTransfer-Encoding: chunked\r\nETag: {tag}\r\n\r\n2\r\n{{}}\r\n0\r\n{end}"
            );
            let mut r = wire.as_bytes();
            let h = head(&mut r).unwrap();
            let reply = body(&mut r, h, "PUT", 1024);
            assert_eq!(reply.is_ok(), valid);
            if let Ok(reply) = reply {
                assert!(reply.check_put_etag("PUT", b"other").is_err());
                assert!(reply.check_put_etag("PUT", b"sent").is_ok());
            }
        }
    }

    #[test]
    fn unknown_fields_have_no_separate_count_limit() {
        let wire = format!(
            "HTTP/1.1 200 OK\r\n{}Content-Length: 0\r\n\r\n",
            "Future: x\r\n".repeat(500)
        );
        let mut r = wire.as_bytes();
        let h = head(&mut r).unwrap();
        assert!(
            body(&mut r, h, "PUT", 1024)
                .unwrap()
                .validate_envelope("PUT")
                .is_ok()
        );
    }
}
