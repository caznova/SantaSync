use super::*;
use futures_util::future::join_all;
use std::time::Instant;

fn append(s: &Running, id: u128, data: Vec<u8>) -> RequestBuilder {
    s.post("log")
        .header("x-ssync-record-id", format!("{id:032x}"))
        .body(data)
}

fn frame(seq: u64, id: u128, data: &[u8]) -> Vec<u8> {
    [
        &seq.to_be_bytes()[..],
        &(data.len() as u32).to_be_bytes(),
        &id.to_be_bytes(),
        data,
    ]
    .concat()
}

async fn page(s: &Running, query: &str, head: u64, expected: &[u8]) {
    let r = send(s.get(&format!("log{query}")), 200).await;
    assert_eq!(r.headers()["x-ssync-head-seq"], head.to_string());
    assert_eq!(
        r.headers()["content-type"],
        "application/vnd.ssync.log-frames"
    );
    assert_eq!(&r.bytes().await.unwrap()[..], expected);
}

#[tokio::test]
async fn retry_and_conflict_precede_expect_head_and_survive_restart() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    create_header(s.addr).await;
    page(&s, "", 0, &[]).await;
    assert_eq!(json_ok(s.get("log/head"), 200).await, json!({"seq":0}));
    let id = u128::MAX;
    let a = b"\x00\xffrecord";
    let req = || append(&s, id, a.to_vec()).header("x-ssync-expect-head", "0");
    assert_eq!(
        json_ok(req().header("x-ssync-device", "test.device_1-2"), 201).await,
        json!({"seq":1})
    );
    assert_eq!(
        json_ok(append(&s, 2, vec![0]).header("x-ssync-expect-head", 1), 201).await,
        json!({"seq":2})
    );
    assert_eq!(json_ok(req(), 200).await, json!({"seq":1}));
    error(
        append(&s, id, vec![0]).header("x-ssync-expect-head", 0),
        409,
        "record_id_conflict",
    )
    .await;
    let mismatch = error(
        append(&s, 3, vec![0]).header("x-ssync-expect-head", 0),
        409,
        "head_mismatch",
    )
    .await;
    assert_eq!(mismatch["head"], 2);
    let stats = json_ok(s.get("stats"), 200).await;
    assert_eq!(stats["log_head"], 2);
    assert_eq!(stats["log_bytes"], a.len() + 1);
    s.stop().await;
    {
        let bytes = std::fs::read(dir.path().join("journal")).unwrap();
        let mut frames = bytes.as_slice();
        while frames[8] != 1 {
            let n = u32::from_be_bytes(frames[4..8].try_into().unwrap());
            frames = &frames[9 + n as usize / 256 + n as usize + 32..];
        }
        let d = 9 + 24 + 8;
        assert_eq!(
            &frames[d + 1..d + 1 + frames[d] as usize],
            b"test.device_1-2"
        );
    }
    let s = Running::start(dir.path()).await;
    page(&s, "", 2, &[frame(1, id, a), frame(2, 2, &[0])].concat()).await;
    assert_eq!(
        json_ok(append(&s, id, a.to_vec()), 200).await,
        json!({"seq":1})
    );
    s.stop().await;
}

#[tokio::test]
async fn sixty_four_concurrent_appenders_get_a_gapless_visible_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    create_header(s.addr).await;
    let mut frames = join_all((1..=64u128).map(|id| {
        let s = &s;
        async move {
            let bytes = id.to_le_bytes();
            let seq = json_ok(append(s, id, bytes.to_vec()), 201).await["seq"]
                .as_u64()
                .unwrap();
            let expected = frame(seq, id, &bytes);
            let r = send(s.get(&format!("log?after={}&limit=1", seq - 1)), 200).await;
            assert!(
                r.headers()["x-ssync-head-seq"]
                    .to_str()
                    .unwrap()
                    .parse::<u64>()
                    .unwrap()
                    >= seq
            );
            assert_eq!(r.bytes().await.unwrap(), expected);
            (seq, expected)
        }
    }))
    .await;
    frames.sort_by_key(|p| p.0);
    assert_eq!(
        frames.iter().map(|p| p.0).collect::<Vec<_>>(),
        (1..=64).collect::<Vec<_>>()
    );
    page(
        &s,
        "",
        64,
        &frames.into_iter().flat_map(|p| p.1).collect::<Vec<_>>(),
    )
    .await;
    s.stop().await;
}

#[tokio::test]
async fn same_head_concurrent_compare_and_append_has_one_winner() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    create_header(s.addr).await;
    let mut winners = 0;
    for r in join_all((0..16).map(|id| {
        append(&s, id, vec![0])
            .header("x-ssync-expect-head", 0)
            .send()
    }))
    .await
    {
        let r = r.unwrap();
        if r.status() == 201 {
            winners += 1;
        } else {
            assert_eq!(r.status(), 409);
            let e: Value = r.json().await.unwrap();
            assert_eq!(e["head"], 1);
            assert_eq!(e["error"]["code"], "head_mismatch");
        }
    }
    assert_eq!(winners, 1);
    assert_eq!(json_ok(s.get("log/head"), 200).await, json!({"seq":1}));
    s.stop().await;
}

#[tokio::test]
async fn paging_respects_payload_budget_and_frame_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    create_header(s.addr).await;
    let mut frames = Vec::new();
    for (i, bytes) in [b"12345".as_slice(), b"\xff\0", b"aaa", b"x"]
        .into_iter()
        .enumerate()
    {
        let seq = (i + 1) as u64;
        let id = ((seq as u128) << 116) | 0xff01;
        assert_eq!(
            json_ok(append(&s, id, bytes.to_vec()), 201).await,
            json!({"seq":seq})
        );
        frames.push(frame(seq, id, bytes));
    }
    for (q, range) in [
        ("", 0..4),
        ("?limit=2", 0..2),
        ("?after=2&limit=2", 2..4),
        ("?max_bytes=0", 0..1),
        ("?max_bytes=6", 0..1),
        ("?max_bytes=7", 0..2),
        ("?after=1&limit=3&max_bytes=5", 1..3),
        ("?after=4", 0..0),
        ("?after=18446744073709551615", 0..0),
    ] {
        page(&s, q, 4, &frames[range].concat()).await;
    }
    s.stop().await;
}

#[tokio::test]
async fn validates_log_inputs_and_enforces_limits() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    create_header(s.addr).await;
    for req in [
        s.post("log").body("no id"),
        s.post("log")
            .header("x-ssync-record-id", "A".repeat(32))
            .body("bad"),
        append(&s, 0, vec![0]).header("x-ssync-expect-head", "-1"),
        append(&s, 0, vec![0]).header("x-ssync-device", "bad space"),
        append(&s, 0, vec![0]).header("x-ssync-device", "x".repeat(65)),
    ] {
        error(req, 400, "bad_request").await;
    }
    // PROTOCOL.md section 3: a record below the one-byte minimum is out of range, like one above the maximum.
    error(
        append(&s, 0, vec![]).header("content-length", 0),
        413,
        "too_large",
    )
    .await;
    error(append(&s, 0, vec![1; 8_388_609]), 413, "too_large").await;
    for q in [
        "log?after=bad",
        "log?after=-1",
        "log?after=18446744073709551616",
        "log?limit=4097",
        "log?limit=0",
        "log?max_bytes=268435457",
        "log?limit=1&limit=2",
        "log/wait?after=0&timeout_s=61",
    ] {
        error(s.get(q), 400, "bad_request").await;
    }
    let bytes = vec![0x9c; 8_388_608];
    assert_eq!(
        json_ok(append(&s, 1, bytes.clone()), 201).await,
        json!({"seq":1})
    );
    page(&s, "?max_bytes=1", 1, &frame(1, 1, &bytes)).await;
    s.stop().await;
}

#[tokio::test]
async fn long_poll_times_out_and_wakes_on_append() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    create_header(s.addr).await;
    let before = Instant::now();
    assert_eq!(
        json_ok(s.get("log/wait?after=0&timeout_s=1"), 200).await,
        json!({"seq":0})
    );
    assert!(before.elapsed() >= Duration::from_secs(1));
    let req = s.get("log/wait?after=0&timeout_s=60");
    let poll = tokio::spawn(json_ok(req, 200));
    wait_for_poll(s.addr).await;
    assert!(!poll.is_finished());
    assert_eq!(
        json_ok(append(&s, 1, vec![42]), 201).await,
        json!({"seq":1})
    );
    assert_eq!(
        timeout(DEADLINE, poll).await.unwrap().unwrap(),
        json!({"seq":1})
    );
    assert_eq!(
        json_ok(s.get("log/wait?after=0"), 200).await,
        json!({"seq":1})
    );
    s.stop().await;
}
