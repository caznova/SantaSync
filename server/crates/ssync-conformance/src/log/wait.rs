use super::*;
use std::{
    io::Write,
    thread,
    time::{Duration, Instant},
};

fn timed(c: &Client, after: u64, timeout: &str) -> Result<(Reply, Duration)> {
    let start = Instant::now();
    let r = c.get(&format!("/log/wait?after={after}{timeout}"))?;
    Ok((r, start.elapsed()))
}

fn elapsed_in(got: Duration, low: Duration, high: Duration) -> Result<()> {
    ensure!(
        (low..=high).contains(&got),
        "expected wait duration {low:?}..={high:?}, got {got:?}"
    );
    Ok(())
}

pub(super) fn run(c: &Client, t: &mut Checks) {
    t.check(
        "log.wait.already_ahead_returns_immediately_accepts_max_60",
        || {
            let n = c.head()?;
            let previous = n
                .checked_sub(1)
                .context("expected nonempty log, got head zero")?;
            let (r, elapsed) = timed(c, previous, "&timeout_s=60&future=true")?;
            equal(n, seq(r, 200)?)?;
            elapsed_in(elapsed, Duration::ZERO, Duration::from_secs(5))
        },
    );
    t.check("log.wait.wakes_on_append_with_new_seq", || {
        let before = c.head()?;
        let count = c.stats()?["waiting_polls"].as_u64();
        let mut socket = c.socket()?;
        write!(socket, "GET /v1/log/wait?after={before}&timeout_s=15 HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n", c.authority,c.token)?;
        // For any v1 server the complete poll is on the wire first. When the
        // diagnostic count is available, also observe the pending handler.
        if let Some(count) = count {
            let deadline = Instant::now() + Duration::from_secs(15);
            while number(&c.stats()?, "waiting_polls")? <= count {
                ensure!(Instant::now() < deadline, "long poll did not become pending");
            }
        }
        let stamp = Instant::now();
        let appended = append(c, &record_id(), b"wake")?;
        let r = crate::raw::reply(socket,false)?;
        equal(appended, seq(r, 200)?)?;
        elapsed_in(stamp.elapsed(), Duration::ZERO, Duration::from_secs(5))
    });
    for (name, path) in [
        ("missing_after", "/log/wait?timeout_s=0"),
        ("above_max", "/log/wait?after=0&timeout_s=61"),
    ] {
        t.check(format!("log.wait.{name}.400_bad_request"), || {
            c.get(path)?.error(400, "bad_request")
        });
    }
    let n = t.check("log.wait.before_idle_timeouts", || c.head());
    // No more appends during this group. Overlap the timers instead of waiting for each
    // deadline sequentially. Leave scheduling/network slack without accepting immediate replies.
    thread::scope(|s| {
        let mut jobs = Vec::new();
        for (name, param, seconds) in [
            ("one_second", "&timeout_s=1", 1),
            ("default_30_seconds", "", 30),
            ("maximum_60_seconds", "&timeout_s=60", 60),
        ] {
            jobs.push((
                name,
                s.spawn(move || -> Result<()> {
                    let n = n.context("expected idle head, got failed request")?;
                    let (r, got) = timed(c, n, param)?;
                    equal(n, seq(r, 200)?)?;
                    let target = Duration::from_secs(seconds);
                    elapsed_in(
                        got,
                        target - Duration::from_millis(100),
                        target + Duration::from_secs(5),
                    )
                }),
            ));
        }
        for (name, job) in jobs {
            t.check(format!("log.wait.timeout.{name}"), || {
                job.join()
                    .map_err(|_| anyhow::anyhow!("expected timeout response, got worker panic"))?
            });
        }
    });
}
