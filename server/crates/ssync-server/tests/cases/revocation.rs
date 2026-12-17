//! Immediate revocation: an atomic hot reload of the named registry retires
//! affected grants at once. New requests see the new registry immediately;
//! long polls wake on their lease signal; active reads are aborted before
//! handing off further chunks; a retired lease never enters a storage
//! decision. Unchanged grants keep their lease; re-adding a name never
//! revives an old lease.

use axum::http::Method;
use reqwest::RequestBuilder;
use serde_json::Value;

use crate::{DEADLINE, Running, error, hash, send};

const ALICE: &str = "ALICE-in-process-named-bearer-0123456789_abcdefghij";
const BOB: &str = "BOB-in-process-named-bearer-9876543210_hgfedcba-xyz";
const CAROL: &str = "CAROL-in-process-named-bearer-qrstuvwxyz_11223344556677";

fn registry_file(dir: &std::path::Path, revision: u64, rows: &[(&str, &str, &str)]) {
    let mut text = format!("ssync-named-tokens 1\nrevision {revision}\n");
    for (name, role, secret) in rows {
        text.push_str(&format!("{name} {role} {secret}\n"));
    }
    std::fs::write(dir.join("tokens"), text).unwrap();
    // The loader refuses non-private files.
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(dir.join("tokens"), std::fs::Permissions::from_mode(0o600)).unwrap();
}

fn named(
    dir: &std::path::Path,
    revision: u64,
    rows: &[(&str, &str, &str)],
) -> ssync_server::Policy {
    registry_file(dir, revision, rows);
    ssync_server::Policy::Named(ssync_server::NamedPolicy::load(dir.join("tokens")).unwrap())
}

fn req(s: &Running, method: Method, route: &str, bearer: &str) -> RequestBuilder {
    s.client
        .request(method, format!("http://{}/v1/{route}", s.addr))
        .bearer_auth(bearer)
}

async fn reload(s: &Running) -> ssync_server::ReloadOutcome {
    s.named.as_ref().unwrap().reload().unwrap()
}

#[tokio::test]
async fn reload_swaps_revokes_and_keeps_unchanged_grants() {
    let dir: &'static tempfile::TempDir = Box::leak(Box::new(tempfile::tempdir().unwrap()));
    let s = Running::start_policy(
        &dir.path().join("data"),
        named(dir.path(), 1, &[("alice", "rw", ALICE), ("bob", "ro", BOB)]),
    )
    .await;
    // Baseline: both grants work.
    send(
        req(&s, Method::PUT, "vault", ALICE)
            .header("if-none-match", "*")
            .body("wrapped"),
        201,
    )
    .await;
    send(req(&s, Method::GET, "stats", BOB), 200).await;
    // Revision 2 drops bob and adds carol; alice's grant is unchanged.
    registry_file(
        dir.path(),
        2,
        &[("alice", "rw", ALICE), ("carol", "rw", CAROL)],
    );
    assert_eq!(
        reload(&s).await,
        ssync_server::ReloadOutcome::Applied {
            revision: 2,
            draining: false
        }
    );
    // Bob is revoked: 401 everywhere, including HEAD-after-auth semantics.
    error(req(&s, Method::GET, "stats", BOB), 401, "unauthorized").await;
    error(
        req(&s, Method::POST, "log", BOB).body("x"),
        401,
        "unauthorized",
    )
    .await;
    // Alice keeps her lease; carol writes with hers.
    send(req(&s, Method::GET, "stats", ALICE), 200).await;
    send(
        req(&s, Method::PUT, &format!("blobs/{}", hash(b"photo")), CAROL).body("photo"),
        201,
    )
    .await;
    // Re-adding the name with the old secret at revision 3 is a new grant.
    registry_file(dir.path(), 3, &[("bob", "ro", BOB)]);
    assert!(matches!(
        reload(&s).await,
        ssync_server::ReloadOutcome::Applied {
            revision: 3,
            draining: false
        }
    ));
    send(req(&s, Method::GET, "stats", BOB), 200).await;
    s.stop().await;
}

#[tokio::test]
async fn refused_reload_leaves_the_last_valid_policy_live() {
    let dir: &'static tempfile::TempDir = Box::leak(Box::new(tempfile::tempdir().unwrap()));
    let s = Running::start_policy(
        &dir.path().join("data"),
        named(dir.path(), 5, &[("alice", "rw", ALICE)]),
    )
    .await;
    send(req(&s, Method::GET, "stats", ALICE), 200).await;
    // Same revision with identical contents: an idempotent probe.
    registry_file(dir.path(), 5, &[("alice", "rw", ALICE)]);
    assert_eq!(
        reload(&s).await,
        ssync_server::ReloadOutcome::Idempotent { revision: 5 }
    );
    // Equal revision with differing contents is refused.
    registry_file(dir.path(), 5, &[("alice", "ro", ALICE)]);
    assert_eq!(
        s.named.as_ref().unwrap().reload(),
        Err(ssync_server::ReloadRefusal::ConflictingContents)
    );
    // An older revision is refused.
    registry_file(dir.path(), 4, &[("alice", "rw", ALICE)]);
    assert_eq!(
        s.named.as_ref().unwrap().reload(),
        Err(ssync_server::ReloadRefusal::StaleRevision)
    );
    // A missing file is refused.
    std::fs::remove_file(dir.path().join("tokens")).unwrap();
    assert_eq!(
        s.named.as_ref().unwrap().reload(),
        Err(ssync_server::ReloadRefusal::Unreadable)
    );
    // In every case the last valid policy is still live and unchanged.
    send(req(&s, Method::GET, "stats", ALICE), 200).await;
    assert_eq!(s.named.as_ref().unwrap().revision(), 5);
    s.stop().await;
}

#[tokio::test]
async fn revoked_long_poll_wakes_on_its_lease_signal() {
    let dir: &'static tempfile::TempDir = Box::leak(Box::new(tempfile::tempdir().unwrap()));
    let s = Running::start_policy(
        &dir.path().join("data"),
        named(dir.path(), 1, &[("alice", "rw", ALICE)]),
    )
    .await;
    send(
        req(&s, Method::PUT, "vault", ALICE)
            .header("if-none-match", "*")
            .body("wrapped"),
        201,
    )
    .await;
    send(
        req(&s, Method::POST, "log", ALICE)
            .header("x-ssync-record-id", "ab".repeat(16))
            .body("record"),
        201,
    )
    .await;
    // A long poll parked at the current head must wake when its lease is
    // retired, well before the 30 s timeout, and see 401 (no headers sent).
    let wait = req(&s, Method::GET, "log/wait?after=1&timeout_s=30", ALICE);
    let started = std::time::Instant::now();
    let task = tokio::spawn(async move {
        let r = wait.send().await.unwrap();
        (r.status(), r.json::<Value>().await)
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    registry_file(dir.path(), 2, &[("carol", "rw", CAROL)]);
    reload(&s).await;
    let (status, _) = tokio::time::timeout(DEADLINE, task).await.unwrap().unwrap();
    assert_eq!(status.as_u16(), 401);
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    s.stop().await;
}

#[tokio::test]
async fn active_blob_read_aborts_after_revoke() {
    let dir: &'static tempfile::TempDir = Box::leak(Box::new(tempfile::tempdir().unwrap()));
    let s = Running::start_policy(
        &dir.path().join("data"),
        named(dir.path(), 1, &[("alice", "rw", ALICE)]),
    )
    .await;
    let blob = vec![0xABu8; 8 * 1024 * 1024];
    let id = hash(&blob);
    send(
        req(&s, Method::PUT, &format!("blobs/{id}"), ALICE).body(blob.clone()),
        201,
    )
    .await;
    // Stream the blob slowly; revoke mid-flight; the read must abort instead
    // of emitting the remaining bytes under a retired lease.
    let response = send(req(&s, Method::GET, &format!("blobs/{id}"), ALICE), 200).await;
    let total = response.content_length().unwrap();
    let mut stream = response.bytes_stream();
    use futures_util::StreamExt as _;
    let mut received = 0usize;
    // Read exactly one bounded chunk, then revoke.
    while let Some(chunk) = tokio::time::timeout(DEADLINE, stream.next()).await.unwrap() {
        received += chunk.unwrap().len();
        if received >= 64 * 1024 {
            break;
        }
    }
    registry_file(dir.path(), 2, &[("carol", "rw", CAROL)]);
    reload(&s).await;
    // Drain the rest: either an error (aborted) or fewer bytes than declared.
    while let Some(item) = tokio::time::timeout(DEADLINE, stream.next()).await.unwrap() {
        match item {
            Ok(chunk) => received += chunk.len(),
            Err(_) => break,
        }
    }
    assert!(
        (received as u64) < total,
        "revoked read emitted {received} of {total} bytes"
    );
    s.stop().await;
}

#[tokio::test]
async fn revoked_lease_cannot_start_or_finish_a_write() {
    let dir: &'static tempfile::TempDir = Box::leak(Box::new(tempfile::tempdir().unwrap()));
    let s = Running::start_policy(
        &dir.path().join("data"),
        named(dir.path(), 1, &[("alice", "rw", ALICE)]),
    )
    .await;
    send(
        req(&s, Method::PUT, "vault", ALICE)
            .header("if-none-match", "*")
            .body("wrapped"),
        201,
    )
    .await;
    // Revoke, then confirm every write path denies before any decision.
    registry_file(dir.path(), 2, &[("carol", "rw", CAROL)]);
    reload(&s).await;
    error(
        req(&s, Method::POST, "log", ALICE)
            .header("x-ssync-record-id", "cd".repeat(16))
            .body("record"),
        401,
        "unauthorized",
    )
    .await;
    error(
        req(&s, Method::PUT, "vault", ALICE)
            .header("if-match", &format!("\"{}\"", hash(b"wrapped")))
            .body("wrapped2"),
        401,
        "unauthorized",
    )
    .await;
    error(
        req(&s, Method::PUT, &format!("blobs/{}", hash(b"photo")), ALICE).body("photo"),
        401,
        "unauthorized",
    )
    .await;
    // The carol lease writes normally.
    send(
        req(&s, Method::POST, "log", CAROL)
            .header("x-ssync-record-id", "ef".repeat(16))
            .body("record"),
        201,
    )
    .await;
    s.stop().await;
}

#[tokio::test]
async fn legacy_mode_has_no_reload_seam() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    // Legacy credentials cannot hot-reload: the control seam is absent.
    assert!(s.named.is_none());
    s.stop().await;
}
