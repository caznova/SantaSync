use super::*;
use futures_util::future::join_all;

#[tokio::test]
async fn preconditions_are_atomic_and_old_versions_survive_restart() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    let old = b"\x00wrapped-keys\xff";
    let etag = format!("\"{}\"", hash(old));
    error(s.get("vault"), 404, "not_found").await;
    error(s.put("vault").body("no condition"), 400, "bad_request").await;
    error(
        s.put("vault")
            .header("if-match", &etag)
            .header("if-none-match", "*")
            .body("both"),
        400,
        "bad_request",
    )
    .await;
    error(
        s.put("vault").header("if-match", "unquoted").body("bad"),
        400,
        "bad_request",
    )
    .await;
    error(
        s.put("vault").header("if-match", &etag).body("no current"),
        412,
        "precondition_failed",
    )
    .await;
    error(
        s.put("vault")
            .header("if-none-match", "*")
            .header("content-length", "0")
            .body(""),
        413,
        "too_large",
    )
    .await;
    error(
        s.put("vault")
            .header("if-none-match", "*")
            .body(vec![1; 1_048_577]),
        413,
        "too_large",
    )
    .await;
    let r = send(
        s.put("vault")
            .header("if-none-match", "*")
            .body(old.as_slice()),
        201,
    )
    .await;
    assert_eq!(r.headers()["etag"], etag);
    error(
        s.put("vault")
            .header("if-none-match", "*")
            .body("create again"),
        412,
        "precondition_failed",
    )
    .await;
    assert_eq!(
        send(s.get("vault"), 200).await.bytes().await.unwrap(),
        old.as_slice()
    );
    let responses = join_all((0..8).map(|i| {
        s.put("vault")
            .header("if-match", &etag)
            .body(vec![i; 100])
            .send()
    }))
    .await;
    let mut winner = None;
    for (i, response) in responses.into_iter().enumerate() {
        let r = response.unwrap();
        if r.status() == 200 {
            assert!(winner.replace(vec![i as u8; 100]).is_none());
        } else {
            assert_eq!(r.status(), 412);
            assert_eq!(
                r.json::<Value>().await.unwrap()["error"]["code"],
                "precondition_failed"
            );
        }
    }
    let winner = winner.unwrap();
    error(
        s.put("vault")
            .header("if-match", &etag)
            .body(old.as_slice()),
        412,
        "precondition_failed",
    )
    .await;
    s.stop().await;
    let bytes = std::fs::read(dir.path().join("journal")).unwrap();
    let mut versions = Vec::new();
    let mut frames = bytes.as_slice();
    while !frames.is_empty() {
        let len = u32::from_be_bytes(frames[4..8].try_into().unwrap()) as usize;
        if frames[8] == 2 {
            versions.push(&frames[9 + len / 256 + 24 + 40..9 + len / 256 + len]);
        }
        frames = &frames[9 + len / 256 + len + 32..];
    }
    assert_eq!(versions, [old.as_slice(), winner.as_slice()]);
    let s = Running::start(dir.path()).await;
    let r = send(s.get("vault"), 200).await;
    assert_eq!(r.headers()["etag"], format!("\"{}\"", hash(&winner)));
    assert_eq!(r.headers()["content-type"], "application/octet-stream");
    assert_eq!(r.bytes().await.unwrap(), winner);
    assert_eq!(
        json_ok(s.get("stats"), 200).await["vault_initialized"],
        true
    );
    s.stop().await;
}
