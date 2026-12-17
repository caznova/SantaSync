//! Raw requests because an HTTP client would supply the missing length or
//! normalize the transfer coding. Check the reply *and* the visible state.
use crate::{
    Checks,
    client::{Client, JSON, OCTETS, equal},
    wire::{blob_id, random_bytes, record_id},
};
use anyhow::{Context, Result};
use std::io::Write;

fn raw(c: &Client, method: &str, path: &str, extra: &str, other_coding: bool) -> Result<()> {
    let mut s = c.socket()?;
    write!(
        s,
        "{method} /v1{path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n{extra}",
        c.authority, c.token
    )?;
    if other_coding {
        write!(s, "Transfer-Encoding: gzip\r\n")?;
    }
    write!(s, "\r\n")?;
    let reply = crate::raw::reply(s, other_coding)?;
    reply.check_put_etag(method, &[])?;
    if other_coding && reply.status == 400 && reply.body.is_empty() {
        return Ok(());
    }
    reply.validate_envelope(method)?;
    reply.error(411, "length_required")?;
    Ok(())
}

// A phone may finish sending a buffered upload before it reads the status.
// Sending the entire legal body must not erase an early final response.
pub fn early_replies(c: &Client, t: &mut Checks) {
    for (status, path, auth, extra, code) in [
        (401, "/vault", "invalid", "", "unauthorized"),
        (404, "/absent", c.token.as_str(), "", "not_found"),
        (
            412,
            "/vault",
            c.token.as_str(),
            "If-None-Match: *\r\n",
            "precondition_failed",
        ),
    ] {
        t.check(format!("transport.large_body_early_{status}"), || {
            let mut s = c.socket()?;
            write!(s, "PUT /v1{path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {auth}\r\n{extra}Content-Length: 1048576\r\n\r\n", c.authority)?;
            for _ in 0..16 { s.write_all(&[0; 65536])?; }
            let reply = crate::raw::reply(s, false)?;
            reply.check_put_etag("PUT", &vec![0; 1048576])?;
            reply.validate_envelope("PUT")?;
            reply.error(status, code)
        });
    }
}

pub fn run(c: &Client, t: &mut Checks) {
    let bytes = random_bytes(64);
    let url = format!("/blobs/{}", blob_id(&bytes));
    let rid = record_id();
    let before = t.check("framing.stats_before", || c.stats());
    let vault = t.check("framing.vault_before", || c.get("/vault"));
    for (label, method, path, extra) in [
        ("vault", "PUT", "/vault", "If-None-Match: *\r\n".to_owned()),
        ("blob", "PUT", &url, "".into()),
        (
            "missing",
            "POST",
            "/blobs/missing",
            format!("Content-Type: {JSON}\r\n"),
        ),
        (
            "log",
            "POST",
            "/log",
            format!("X-SSync-Record-Id: {rid}\r\n"),
        ),
    ] {
        t.check(format!("{label}.no_content_length_or_te.411"), || {
            raw(c, method, path, &extra, false)
        });
    }
    t.check(
        "blob.other_transfer_coding.411_or_bare_400_and_close",
        || raw(c, "PUT", &url, "", true),
    );
    for (label, method, path, media, body) in [
        ("blob", "PUT", url.as_str(), OCTETS, bytes.as_slice()),
        ("missing", "POST", "/blobs/missing", JSON, br#"{"ids":[]}"#),
    ] {
        t.check(format!("{label}.content_encoding.400_bad_request"), || {
            c.upload(method, path, &[("content-encoding", "gzip")], media, body)?
                .error(400, "bad_request")
        });
    }
    t.check("framing.rejected_blob_absent", || {
        c.get(&url)?.error(404, "not_found")
    });
    t.check("framing.rejected_writes_leave_storage_unchanged", || {
        let after = c.stats()?;
        let before = before.context("initial stats unavailable")?;
        for key in [
            "blob_count",
            "blob_bytes",
            "log_head",
            "log_bytes",
            "vault_initialized",
        ] {
            equal(&before[key], &after[key])?;
        }
        let old = vault.context("initial vault unavailable")?;
        let new = c.get("/vault")?;
        new.status(old.status)?;
        if old.status == 200 {
            crate::client::exact_bytes(&old.body, &new.body)?;
        }
        Ok(())
    });
}
