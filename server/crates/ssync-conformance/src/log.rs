mod pages;
mod wait;

use crate::{
    Checks,
    client::{Client, FRAMES, OCTETS, Reply, equal, exact_bytes, number},
    parallel,
    wire::{Frame, frames, random_bytes, record_id},
};
use anyhow::{Context, Result, ensure};

const MAX: usize = 8 * 1024 * 1024;
const ID: &str = "x-ssync-record-id";
const EXPECT: &str = "x-ssync-expect-head";
const DEVICE: &str = "x-ssync-device";

fn post(c: &Client, headers: &[(&str, &str)], b: &[u8]) -> Result<Reply> {
    c.upload("POST", "/log", headers, OCTETS, b)
}
fn seq(r: Reply, status: u16) -> Result<u64> {
    number(&r.json(status)?, "seq")
}
fn next(n: u64) -> Result<u64> {
    n.checked_add(1)
        .context("expected head with room for next record, got u64::MAX")
}
fn append(c: &Client, id: &str, b: &[u8]) -> Result<u64> {
    seq(post(c, &[(ID, id)], b)?, 201)
}
fn since(c: &Client, after: u64, query: &str) -> Result<Reply> {
    c.get(&format!("/log?after={after}{query}"))
}
fn head_header(r: &Reply) -> Result<u64> {
    let s = r.header("x-ssync-head-seq")?;
    s.parse()
        .with_context(|| format!("expected numeric X-SSync-Head-Seq, got {s:?}"))
}

// Check the entire page, including sequence, id and payload, not just a frame count.
fn page(r: &Reply, after: u64, head: u64, records: &[(&str, &[u8])]) -> Result<()> {
    r.status(200)?;
    r.media(FRAMES)?;
    equal(head, head_header(r)?).context("X-SSync-Head-Seq")?;
    let got = frames(&r.body)?;
    equal(records.len(), got.len()).context("frame count")?;
    for (i, (frame, (id, bytes))) in got.iter().zip(records).enumerate() {
        let seq = after
            .checked_add(1 + i as u64)
            .context("expected representable frame sequence, got overflow")?;
        matches_record(frame, seq, id, bytes)?;
    }
    Ok(())
}
fn matches_record(f: &Frame<'_>, seq: u64, id: &str, bytes: &[u8]) -> Result<()> {
    equal(seq, f.seq).context("frame sequence")?;
    equal(id, hex::encode(f.id).as_str()).with_context(|| format!("record ID at seq {seq}"))?;
    exact_bytes(bytes, f.payload).with_context(|| format!("payload at seq {seq}"))
}

pub fn run(c: &Client, t: &mut Checks, fresh: bool) {
    let start = t.check("log.head.before_append", || c.head());
    let base = || start.context("expected initial log head, got failed GET /log/head");
    let id = record_id();
    let bytes = random_bytes(81);
    t.check("log.chunked.411_length_required", || {
        let reader = bytes.as_slice();
        c.send(
            "POST",
            "/log",
            &[
                (ID, &id),
                ("content-type", OCTETS),
                ("transfer-encoding", "chunked"),
            ],
            Some(&c.token),
            reader,
        )?
        .error(411, "length_required")
    });
    t.check("log.content_encoding.400_bad_request", || {
        post(c, &[(ID, &id), ("content-encoding", "gzip")], &bytes)?.error(400, "bad_request")
    });
    t.check("log.rejected_encoding.nothing_stored", || {
        equal(base()?, c.head()?)
    });
    let first = t.check("log.new_id.201_assigns_head_plus_one", || {
        let n = seq(
            post(c, &[(ID, &id), ("content-encoding", "identity")], &bytes)?,
            201,
        )?;
        equal(next(base()?)?, n)?;
        Ok(n)
    });
    let written = || first.context("expected first append sequence, got failed append");
    if fresh {
        t.check("fresh.log.first_seq_one", || equal(1, written()?));
    }
    t.check("log.get.read_after_ack_exact_frame", || {
        page(
            &since(c, base()?, "&limit=1")?,
            base()?,
            written()?,
            &[(&id, &bytes)],
        )
    });
    t.check("log.head.reflects_ack", || equal(written()?, c.head()?));
    t.check("log.retry.identical.200_original_seq", || {
        equal(written()?, seq(post(c, &[(ID, &id)], &bytes)?, 200)?)
    });
    t.check("log.retry.stale_expect_head_ignored", || {
        equal(
            written()?,
            seq(
                post(c, &[(ID, &id), (EXPECT, &base()?.to_string())], &bytes)?,
                200,
            )?,
        )
    });
    t.check("log.retry.different_bytes.409_record_id_conflict", || {
        post(c, &[(ID, &id)], b"different")?.error(409, "record_id_conflict")
    });
    t.check("log.retry.conflict_precedes_stale_expect_head", || {
        post(
            c,
            &[(ID, &id), (EXPECT, &base()?.to_string())],
            b"different",
        )?
        .error(409, "record_id_conflict")
    });
    let new_id = record_id();
    let mismatch = t.check("log.append.stale_expect_head.409_head_mismatch", || {
        post(c, &[(ID, &new_id), (EXPECT, &base()?.to_string())], &bytes)?
            .error(409, "head_mismatch")
    });
    t.check("log.head_mismatch.top_level_current_head", || {
        equal(
            written()?,
            number(
                mismatch
                    .as_ref()
                    .context("expected head_mismatch JSON, got failed request")?,
                "head",
            )?,
        )
    });
    t.check("log.retry_conflict_mismatch.do_not_advance_head", || {
        equal(written()?, c.head()?)
    });
    t.check("log.conflict_preserves_original_record", || {
        page(
            &since(c, base()?, "")?,
            base()?,
            written()?,
            &[(&id, &bytes)],
        )
    });
    t.check("log.append.matching_expect_head.201", || {
        let n = c.head()?;
        equal(
            next(n)?,
            seq(
                post(c, &[(ID, &new_id), (EXPECT, &n.to_string())], &bytes)?,
                201,
            )?,
        )
    });
    t.check("log.get.after_defaults_to_zero", || {
        let r = c.get("/log?limit=1")?;
        r.status(200)?;
        let f = frames(&r.body)?;
        equal(1, f.len())?;
        let explicit = since(c, 0, "&limit=1")?;
        explicit.status(200)?;
        exact_bytes(&explicit.body, &r.body)
    });
    validation(c, t);
    concurrent(c, t);
    pages::run(c, t);
    wait::run(c, t);
}

fn validation(c: &Client, t: &mut Checks) {
    let id = record_id();
    t.check("log.id.missing.400_bad_request", || {
        post(c, &[], b"a")?.error(400, "bad_request")
    });
    for (name, bad) in [
        ("too_short", id[..31].to_owned()),
        ("too_long", format!("{id}0")),
        ("uppercase", "A".repeat(32)),
        ("nonhex", "z".repeat(32)),
    ] {
        t.check(format!("log.id.{name}.400_bad_request"), || {
            post(c, &[(ID, &bad)], b"a")?.error(400, "bad_request")
        });
    }
    for (name, bad) in [
        ("nonnumeric", "abc"),
        ("negative", "-1"),
        ("overflow", "18446744073709551616"),
    ] {
        t.check(format!("log.expect_head.{name}.400_bad_request"), || {
            post(c, &[(ID, &record_id()), (EXPECT, bad)], b"a")?.error(400, "bad_request")
        });
    }
    for (name, label) in [
        ("empty", String::new()),
        ("over_64", "x".repeat(65)),
        ("invalid_char", "a/b".to_owned()),
    ] {
        t.check(format!("log.device.{name}.400_bad_request"), || {
            post(c, &[(ID, &record_id()), (DEVICE, &label)], b"z")?.error(400, "bad_request")
        });
    }
    for (name, label) in [
        ("one_char", "A".to_owned()),
        ("64_valid_chars", "Ab_0.-xy".repeat(8)),
    ] {
        t.check(format!("log.device.{name}.accepted"), || {
            seq(post(c, &[(ID, &record_id()), (DEVICE, &label)], b"z")?, 201)
        });
    }
    let before = t.check("log.stats.before_one_byte_record", || c.stats());
    let one = record_id();
    let b = random_bytes(1);
    t.check("log.append.minimum_one_byte", || append(c, &one, &b));
    t.check("log.retry.one_byte_does_not_store_again", || {
        seq(post(c, &[(ID, &one)], &b)?, 200)
    });
    for key in ["log_bytes", "log_head"] {
        t.check(format!("stats.{key}.counts_record_once"), || {
            let n = number(
                before
                    .as_ref()
                    .context("expected baseline stats, got failed request")?,
                key,
            )?;
            equal(next(n)?, number(&c.stats()?, key)?)
        });
    }
    t.check("log.append.empty.413_too_large", || {
        post(c, &[(ID, &record_id())], &[])?.error(413, "too_large")
    });
    t.check("log.append.over_eight_mib.413_too_large", || {
        post(c, &[(ID, &record_id())], &random_bytes(MAX + 1))?.error(413, "too_large")
    });
    for (name, q) in [
        ("after_malformed", "/log?after=NaN"),
        ("after_negative", "/log?after=-1"),
        ("after_overflow", "/log?after=18446744073709551616"),
        ("limit_malformed", "/log?limit=x"),
        ("max_bytes_malformed", "/log?max_bytes=-1"),
        ("wait_after_malformed", "/log/wait?after=x&timeout_s=1"),
        ("timeout_s_malformed", "/log/wait?after=0&timeout_s=x"),
    ] {
        t.check(format!("log.query.{name}.400_bad_request"), || {
            c.get(q)?.error(400, "bad_request")
        });
    }
}

fn concurrent(c: &Client, t: &mut Checks) {
    let records: Vec<_> = (0..12).map(|_| (record_id(), random_bytes(67))).collect();
    let before = t.check("log.parallel.before_head", || c.head());
    let writes = t.check("log.parallel.distinct_ids_all_201", || {
        parallel(records.len(), |i| {
            Ok((append(c, &records[i].0, &records[i].1)?, i))
        })
    });
    let ordered = || -> Result<Vec<(u64, usize)>> {
        let mut order = writes
            .clone()
            .context("expected parallel append replies, got failed POST")?;
        order.sort_unstable();
        Ok(order)
    };
    t.check("log.parallel.seq_unique_gapless", || {
        let mut prev = before.context("expected baseline head, got failed request")?;
        for (n, _) in ordered()? {
            equal(next(prev)?, n)?;
            prev = n;
        }
        equal(prev, c.head()?)
    });
    t.check("log.parallel.all_acks_visible_in_sequence_order", || {
        let base = before.context("expected baseline head, got failed request")?;
        let order = ordered()?;
        let expected: Vec<_> = order
            .iter()
            .map(|&(_, i)| (records[i].0.as_str(), records[i].1.as_slice()))
            .collect();
        page(&since(c, base, "")?, base, c.head()?, &expected)
    });
    // Only one distinct append may win a compare-and-set against the same head.
    t.check("log.parallel.expect_head_only_one_winner", || {
        let n = c.head()?;
        let want = n.to_string();
        let outcomes = parallel(6, |_| {
            let r = post(c, &[(ID, &record_id()), (EXPECT, &want)], b"cas")?;
            if r.status == 201 {
                equal(next(n)?, seq(r, 201)?)?;
                Ok(true)
            } else {
                equal(next(n)?, number(&r.error(409, "head_mismatch")?, "head")?)?;
                Ok(false)
            }
        })?;
        equal(1, outcomes.into_iter().filter(|x| *x).count())?;
        equal(next(n)?, c.head()?)
    });
    t.check("log.delete.not_supported", || {
        let before = c.head()?;
        let id = record_id();
        let b = random_bytes(19);
        let n = append(c, &id, &b)?;
        // Target a test record, never attempt to delete an entire pre-existing log.
        c.read("DELETE", &format!("/log/{n}"), &[])?
            .error(404, "not_found")?;
        equal(n, c.head()?)?;
        page(&since(c, before, "")?, before, n, &[(&id, &b)])
    });
}
