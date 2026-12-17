use super::*;

pub(super) fn run(c: &Client, t: &mut Checks) {
    let start = t.check("log.page.before_known_records", || c.head());
    let base = || start.context("expected pagination start cursor, got failed GET /log/head");
    let records: Vec<_> = [7, 11, 5]
        .into_iter()
        .map(|n| (record_id(), random_bytes(n)))
        .collect();
    let refs: Vec<_> = records
        .iter()
        .map(|(id, b)| (id.as_str(), b.as_slice()))
        .collect();
    let end = t.check("log.page.append_known_lengths", || {
        let mut prev = base()?;
        for &(id, b) in &refs {
            let n = append(c, id, b)?;
            equal(next(prev)?, n)?;
            prev = n;
        }
        Ok(prev)
    });
    let head = || end.context("expected page fixture head, got failed append");
    t.check("log.page.content_type_frames", || {
        since(c, base()?, "")?.media(FRAMES)
    });
    t.check("log.page.head_header_includes_unreturned_records", || {
        equal(head()?, head_header(&since(c, base()?, "&limit=1")?)?)
    });
    for (name, query, count) in [
        ("limit_two", "&limit=2", 2),
        (
            "max_bytes_exact_payload_sum_ignores_framing",
            "&max_bytes=18",
            2,
        ),
        (
            "max_bytes_excludes_record_crossing_budget",
            "&max_bytes=17",
            1,
        ),
        ("first_even_with_zero_budget", "&max_bytes=0", 1),
        ("first_even_when_larger_than_budget", "&max_bytes=1", 1),
        ("limit_and_budget_both_apply", "&limit=1&max_bytes=18", 1),
        ("max_limit_4096_accepted", "&limit=4096", 3),
        ("max_budget_256_mib_accepted", "&max_bytes=268435456", 3),
    ] {
        t.check(format!("log.page.{name}"), || {
            page(&since(c, base()?, query)?, base()?, head()?, &refs[..count])
        });
    }
    t.check("log.page.resume_after_last_seq_exclusive", || {
        let start = next(next(base()?)?)?;
        page(&since(c, start, "")?, start, head()?, &refs[2..])
    });
    for (name, cursor) in [
        ("at_head", end),
        ("beyond_head", end.and_then(|n| n.checked_add(1))),
    ] {
        t.check(format!("log.page.{name}.empty_body_with_head"), || {
            let start = cursor.context("expected known head, got failed fixture append")?;
            page(&since(c, start, "")?, start, head()?, &[])
        });
    }
    t.check("log.page.unknown_query_ignored", || {
        page(
            &since(c, base()?, "&limit=1&future=true")?,
            base()?,
            head()?,
            &refs[..1],
        )
    });
    for (name, q) in [
        ("zero_limit", "&limit=0"),
        ("limit_over_max", "&limit=4097"),
        ("max_bytes_over_max", "&max_bytes=268435457"),
    ] {
        t.check(format!("log.page.{name}.400_bad_request"), || {
            since(c, base()?, q)?.error(400, "bad_request")
        });
    }
    defaults(c, t);
}

fn defaults(c: &Client, t: &mut Checks) {
    t.check("log.page.default_limit_is_256", || {
        let start = c.head()?;
        let mut records = Vec::with_capacity(257);
        for _ in 0..257 {
            let id = record_id();
            let b = random_bytes(3);
            append(c, &id, &b)?;
            records.push((id, b));
        }
        let refs: Vec<_> = records[..256]
            .iter()
            .map(|(id, b)| (id.as_str(), b.as_slice()))
            .collect();
        page(&since(c, start, "")?, start, c.head()?, &refs)
    });
    // Four legal maximum-length records fill the default payload budget exactly. A fifth
    // small one distinguishes enforcing the budget from ignoring max_bytes entirely.
    let start = t.check("log.page.before_large_records", || c.head());
    let data = random_bytes(MAX);
    let ids: [String; 4] = std::array::from_fn(|_| record_id());
    t.check("log.append.maximum_eight_mib", || append(c, &ids[0], &data));
    t.check("log.page.default_max_bytes_is_32_mib_of_payload", || {
        let start = start.context("expected baseline head, got failed request")?;
        for id in &ids[1..] {
            append(c, id, &data)?;
        }
        append(c, &record_id(), b"!")?;
        let refs: Vec<_> = ids
            .iter()
            .map(|id| (id.as_str(), data.as_slice()))
            .collect();
        page(&since(c, start, "")?, start, c.head()?, &refs)
    });
}
