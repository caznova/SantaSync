use crate::{
    Checks,
    client::{Client, OCTETS, Reply, equal, exact_bytes},
    wire::{blob_id, random_bytes},
};
use anyhow::{Context, Result};

const MAX: usize = 1024 * 1024;
fn put(c: &Client, preconditions: &[(&str, &str)], bytes: &[u8]) -> Result<Reply> {
    c.upload("PUT", "/vault", preconditions, OCTETS, bytes)
}
fn tag(bytes: &[u8]) -> String {
    format!("\"{}\"", blob_id(bytes))
}

pub fn run(c: &Client, t: &mut Checks, fresh: bool) {
    let initial = t.check("vault.get.present_or_not_found", || {
        let r = c.get("/vault")?;
        if r.status == 404 {
            r.error(404, "not_found")?;
            Ok(None)
        } else {
            r.status(200)?;
            Ok(Some(r.body))
        }
    });
    let created = matches!(initial, Some(None));
    // Do not replace a pre-existing real vault with random bytes, even if --fresh was mistaken.
    let mut expected = initial.flatten();
    if created {
        for (label, framing, status) in [
            ("transfer_coding", "Transfer-Encoding: chunked", "411"),
            (
                "content_coding",
                "Content-Encoding: gzip\r\nContent-Length: 1",
                "400",
            ),
        ] {
            t.check(format!("vault.{label}.rejected_before_body"), || {
                use std::io::{BufRead, BufReader, Write};
                let mut socket = c.socket()?;
                write!(socket, "PUT /v1/vault HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nIf-None-Match: *\r\n{framing}\r\nConnection: close\r\n\r\n", c.authority, c.token)?;
                let mut first = String::new();
                BufReader::new(socket).read_line(&mut first)?;
                equal(Some(status), first.split_whitespace().nth(1))
            });
        }
        t.check("vault.chunked.411_length_required", || {
            let bytes = b"wrapped".as_slice();
            c.send(
                "PUT",
                "/vault",
                &[
                    ("if-none-match", "*"),
                    ("content-type", OCTETS),
                    ("transfer-encoding", "chunked"),
                ],
                Some(&c.token),
                bytes,
            )?
            .error(411, "length_required")
        });
        t.check("vault.content_encoding.400_bad_request", || {
            put(
                c,
                &[("if-none-match", "*"), ("content-encoding", "gzip")],
                b"wrapped",
            )?
            .error(400, "bad_request")
        });
        t.check("vault.encoding_rejections_store_nothing", || {
            c.get("/vault")?.error(404, "not_found")
        });
        t.check("vault.replace.absent.412_precondition_failed", || {
            put(c, &[("if-match", &tag(b"no prior version"))], b"new")?
                .error(412, "precondition_failed")
        });
    }
    if fresh || created {
        let b = random_bytes(1);
        t.check(
            "vault.create.if_none_match_star.201_minimum_one_byte",
            || put(c, &[("if-none-match", "*")], &b)?.status(201),
        );
        if created {
            expected = Some(b)
        }
    }
    let bytes = || {
        expected
            .as_deref()
            .context("expected known current vault bytes, got failed initial GET")
    };
    let new = random_bytes(64);
    t.check("vault.get.exact_bytes", || {
        let r = c.get("/vault")?;
        r.status(200)?;
        exact_bytes(bytes()?, &r.body)
    });
    t.check("vault.get.content_type_octets", || {
        c.get("/vault")?.media(OCTETS)
    });
    t.check("vault.get.quoted_blake3_etag", || {
        equal(tag(bytes()?).as_str(), c.get("/vault")?.header("etag")?)
    });
    t.check("stats.vault_initialized_after_create", || {
        equal(Some(true), c.stats()?["vault_initialized"].as_bool())
    });
    // Use a distinct value to detect failed preconditions that silently publish data.
    // For a pre-existing header, submit its original bytes to avoid clobbering it.
    let candidate = || if created { Ok(new.as_slice()) } else { bytes() };
    t.check("vault.put.no_precondition.400_bad_request", || {
        put(c, &[], candidate()?)?.error(400, "bad_request")
    });
    t.check("vault.put.both_preconditions.400_bad_request", || {
        put(
            c,
            &[("if-none-match", "*"), ("if-match", &tag(bytes()?))],
            candidate()?,
        )?
        .error(400, "bad_request")
    });
    t.check("vault.create.existing.412_precondition_failed", || {
        put(c, &[("if-none-match", "*")], candidate()?)?.error(412, "precondition_failed")
    });
    t.check("vault.replace.stale_etag.412_precondition_failed", || {
        put(c, &[("if-match", &tag(&new))], candidate()?)?.error(412, "precondition_failed")
    });
    t.check("vault.replace.malformed_etag.400_bad_request", || {
        put(c, &[("if-match", "unquoted")], candidate()?)?.error(400, "bad_request")
    });
    t.check(
        "vault.create.malformed_if_none_match.400_bad_request",
        || put(c, &[("if-none-match", "unquoted")], candidate()?)?.error(400, "bad_request"),
    );
    let unchanged = || -> Result<()> {
        let r = c.get("/vault")?;
        r.status(200)?;
        exact_bytes(bytes()?, &r.body)
    };
    t.check("vault.failed_preconditions_preserve_current", unchanged);
    if created {
        t.check("vault.delete.not_supported", || {
            c.read("DELETE", "/vault", &[])?.error(404, "not_found")?;
            unchanged()
        });
    }
    t.check("vault.replace.if_match_current.200", || {
        put(c, &[("if-match", &tag(bytes()?))], bytes()?)?.status(200)
    });
    t.check("vault.put.empty.413_too_large", || {
        put(c, &[("if-match", &tag(bytes()?))], &[])?.error(413, "too_large")
    });
    t.check("vault.put.over_one_mib.413_too_large", || {
        put(c, &[("if-match", &tag(bytes()?))], &random_bytes(MAX + 1))?.error(413, "too_large")
    });
    t.check("vault.failed_size_checks_preserve_current", unchanged);
    if created {
        let b = random_bytes(MAX);
        t.check("vault.replace.one_mib_new_bytes.200", || {
            put(c, &[("if-match", &tag(bytes()?))], &b)?.status(200)
        });
        t.check("vault.replace.old_etag_now_stale", || {
            put(c, &[("if-match", &tag(bytes()?))], &new)?.error(412, "precondition_failed")
        });
        t.check("vault.replace.visible_with_new_etag", || {
            let r = c.get("/vault")?;
            r.status(200)?;
            equal(tag(&b).as_str(), r.header("etag")?)?;
            exact_bytes(&b, &r.body)
        });
    }
}
