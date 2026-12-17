//! M03 checkpoint sidecar restore and crash invariants.
//!
//! The checkpoint is an optional cache beside the vault: a copied or
//! restored directory must start and serve with an intact sidecar, an
//! absent one, or a corrupt one (explicitly omitted, never silently
//! implied valid), a lost acknowledgement must be reconciled by exact
//! content with the original CAS token, and the publication turn must
//! leave no scratch behind on any failure path.

#![forbid(unsafe_code)]

use std::{
    ffi::OsStr,
    net::SocketAddr,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use ssync_server::{Server, StorageConfig, Tokens, verify_with_options};
use tokio::sync::oneshot;

const RW: &str = "rw-token-aaaaaaaaaaaaaaaaaaaaaaaa";
const PUB: &str = "pub-token-aaaaaaaaaaaaaaaaaaaaaa";

struct TestServer {
    addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl TestServer {
    async fn start(dir: &Path, config: StorageConfig) -> Self {
        let tokens = Tokens::new([RW, PUB]).unwrap();
        let (tx, rx) = oneshot::channel::<()>();
        let server =
            Server::bind_with_config(dir, "127.0.0.1:0".parse().unwrap(), tokens, config, |_| {
                Ok(())
            })
            .await
            .unwrap();
        let addr = server.local_addr().unwrap();
        let task = tokio::spawn(async move {
            server
                .serve(async move {
                    let _ = rx.await;
                })
                .await
        });
        Self {
            addr,
            shutdown: Some(tx),
            task,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    async fn stop(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        self.task.await.unwrap().unwrap();
    }
}

fn client() -> reqwest::Client {
    reqwest::Client::new()
}

fn cfg() -> StorageConfig {
    StorageConfig {
        enable_checkpoint: true,
        checkpoint_publishers: Some(Tokens::new([PUB]).unwrap()),
        ..Default::default()
    }
}

/// Publish a vault header and one log record, returning the stored vault
/// ETag (unquoted) and the canonical checkpoint prefix at seq 1.
async fn seed(srv: &TestServer) -> (String, String) {
    let vault_res = client()
        .put(srv.url("/v1/vault"))
        .bearer_auth(PUB)
        .header("if-none-match", "*")
        .body(vec![1u8; 64])
        .send()
        .await
        .unwrap();
    assert_eq!(vault_res.status(), 201);
    // The checkpoint header grammar wants the quoted form, so keep the
    // ETag exactly as the vault reply carried it.
    let vault_etag = vault_res
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let res = client()
        .post(srv.url("/v1/log"))
        .bearer_auth(PUB)
        .header("content-type", "application/octet-stream")
        .header("x-ssync-device", "sidecar-tests")
        .header("x-ssync-vault-etag", &vault_etag)
        .header("x-ssync-expect-head", "0")
        .header("x-ssync-record-id", format!("{:032x}", 1))
        .body(vec![42u8; 16])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 201);
    let mut d = *blake3::hash(b"ssync/checkpoint-prefix/1").as_bytes();
    let payload = [42u8; 16];
    let id = 1u128.to_be_bytes();
    let mut h = blake3::Hasher::new();
    h.update(&d);
    h.update(&1u64.to_be_bytes());
    h.update(&(payload.len() as u32).to_be_bytes());
    h.update(&id);
    h.update(&payload);
    d = *h.finalize().as_bytes();
    (vault_etag, hex::encode(d))
}

fn copy_dir(source: &Path, target: &Path) {
    fn walk(src: &Path, dst: &Path) {
        std::fs::create_dir_all(dst).unwrap();
        for entry in std::fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let to = dst.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                walk(&entry.path(), &to);
            } else {
                std::fs::copy(entry.path(), &to).unwrap();
            }
        }
    }
    walk(source, target);
}

fn sidecar_files(root: &Path) -> Vec<PathBuf> {
    let ckpt = root.join("checkpoints");
    let mut out: Vec<PathBuf> = match std::fs::read_dir(&ckpt) {
        Ok(entries) => entries.map(|e| e.unwrap().path()).collect(),
        Err(_) => Vec::new(),
    };
    out.sort();
    out
}

/// A lost acknowledgement is not a refusal: the exact same publication
/// replayed against the current slot with its CAS token reproduces the
/// identical stored representation and answers 200.
#[tokio::test]
async fn lost_ack_replays_exactly_with_the_original_cas() {
    let dir = tempfile::tempdir().unwrap();
    let srv = TestServer::start(dir.path(), cfg()).await;
    let (vault_etag, prefix) = seed(&srv).await;
    let body = b"acknowledged-then-lost".to_vec();

    let created = client()
        .put(srv.url("/v1/checkpoint"))
        .bearer_auth(PUB)
        .header("content-type", "application/octet-stream")
        .header("if-none-match", "*")
        .header("x-ssync-checkpoint-seq", "1")
        .header("x-ssync-vault-etag", &vault_etag)
        .header("x-ssync-prefix", &prefix)
        .body(body.clone())
        .send()
        .await
        .unwrap();
    let etag = created
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();

    let stored = dir.path().join("checkpoints").join("current");
    let before = std::fs::read(&stored).unwrap();

    // The 201 never reached the publisher; it reconciles by exact content.
    let replay = client()
        .put(srv.url("/v1/checkpoint"))
        .bearer_auth(PUB)
        .header("content-type", "application/octet-stream")
        .header("if-match", &etag)
        .header("x-ssync-checkpoint-seq", "1")
        .header("x-ssync-vault-etag", &vault_etag)
        .header("x-ssync-prefix", &prefix)
        .body(body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), 200, "exact replay with original CAS");
    assert_eq!(
        replay.headers().get("etag").unwrap().to_str().unwrap(),
        etag
    );
    assert_eq!(std::fs::read(&stored).unwrap(), before, "bytes unchanged");

    // The same ciphertext with different bindings stays refused.
    let relabel = client()
        .put(srv.url("/v1/checkpoint"))
        .bearer_auth(PUB)
        .header("content-type", "application/octet-stream")
        .header("if-match", &etag)
        .header("x-ssync-checkpoint-seq", "1")
        .header("x-ssync-vault-etag", &vault_etag)
        .header("x-ssync-prefix", &"c".repeat(64))
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(relabel.status(), 412);
    assert_eq!(std::fs::read(&stored).unwrap(), before);
    srv.stop().await;
}

/// An intact sidecar copies with the vault: offline verify reports no
/// problems and a restored server serves the identical slot.
#[tokio::test]
async fn restored_directory_with_intact_sidecar_serves_the_slot() {
    let dir = tempfile::tempdir().unwrap();
    let srv = TestServer::start(dir.path(), cfg()).await;
    let (vault_etag, prefix) = seed(&srv).await;
    let created = client()
        .put(srv.url("/v1/checkpoint"))
        .bearer_auth(PUB)
        .header("content-type", "application/octet-stream")
        .header("if-none-match", "*")
        .header("x-ssync-checkpoint-seq", "1")
        .header("x-ssync-vault-etag", &vault_etag)
        .header("x-ssync-prefix", &prefix)
        .body(b"copied slot".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let etag = created
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    srv.stop().await;

    let copy = tempfile::tempdir().unwrap();
    copy_dir(dir.path(), copy.path());
    assert!(
        verify_with_options(copy.path(), false),
        "intact copy verifies cleanly"
    );
    // The copy is not an alias: sidecar entries exist beside the journal.
    assert!(copy.path().join("checkpoints").join("current").exists());

    let restored = TestServer::start(copy.path(), cfg()).await;
    let g = client()
        .get(restored.url("/v1/checkpoint"))
        .bearer_auth(RW)
        .send()
        .await
        .unwrap();
    assert_eq!(g.status(), 200);
    assert_eq!(g.headers().get("etag").unwrap().to_str().unwrap(), etag);
    assert_eq!(g.headers().get("x-ssync-checkpoint-seq").unwrap(), "1");
    assert_eq!(g.bytes().await.unwrap().as_ref(), b"copied slot");
    restored.stop().await;
}

/// A corrupt sidecar copy is never silently implied valid: offline verify
/// reports the problem, and a restored server explicitly omits the cache
/// (GET 404), quarantines the damaged object as evidence, and lets a fresh
/// publisher re-establish the slot.
#[tokio::test]
async fn restored_directory_with_corrupt_sidecar_serves_absent() {
    let dir = tempfile::tempdir().unwrap();
    let srv = TestServer::start(dir.path(), cfg()).await;
    let (vault_etag, prefix) = seed(&srv).await;
    let created = client()
        .put(srv.url("/v1/checkpoint"))
        .bearer_auth(PUB)
        .header("content-type", "application/octet-stream")
        .header("if-none-match", "*")
        .header("x-ssync-checkpoint-seq", "1")
        .header("x-ssync-vault-etag", &vault_etag)
        .header("x-ssync-prefix", &prefix)
        .body(b"will be damaged".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    srv.stop().await;

    let copy = tempfile::tempdir().unwrap();
    copy_dir(dir.path(), copy.path());
    let current = copy.path().join("checkpoints").join("current");
    let original = std::fs::read(&current).unwrap();
    let mut damaged = original.clone();
    let last = damaged.len() - 1;
    damaged[last] ^= 0xff;
    std::fs::write(&current, &damaged).unwrap();
    assert!(
        !verify_with_options(copy.path(), false),
        "verify must report the corrupt sidecar"
    );

    let restored = TestServer::start(copy.path(), cfg()).await;
    let g = client()
        .get(restored.url("/v1/checkpoint"))
        .bearer_auth(RW)
        .send()
        .await
        .unwrap();
    assert_eq!(g.status(), 404, "corrupt cache is explicitly absent");

    // The damaged object was quarantined as evidence, byte for byte.
    let evidence: Vec<PathBuf> = sidecar_files(copy.path())
        .into_iter()
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("damaged-")
        })
        .collect();
    assert_eq!(evidence.len(), 1, "one quarantined evidence object");
    assert_eq!(std::fs::read(&evidence[0]).unwrap(), damaged);

    // A fresh create re-establishes the slot on the restored copy.
    let again = client()
        .put(restored.url("/v1/checkpoint"))
        .bearer_auth(PUB)
        .header("content-type", "application/octet-stream")
        .header("if-none-match", "*")
        .header("x-ssync-checkpoint-seq", "1")
        .header("x-ssync-vault-etag", &vault_etag)
        .header("x-ssync-prefix", &prefix)
        .body(b"re-established".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), 201);
    let g2 = client()
        .get(restored.url("/v1/checkpoint"))
        .bearer_auth(RW)
        .send()
        .await
        .unwrap();
    assert_eq!(g2.status(), 200);
    assert_eq!(g2.bytes().await.unwrap().as_ref(), b"re-established");
    restored.stop().await;
}

/// A restored directory without the optional cache starts and serves 404,
/// verifies cleanly, and a publisher can create the slot anew.
#[tokio::test]
async fn restored_directory_with_absent_sidecar_starts_and_allows_create() {
    let dir = tempfile::tempdir().unwrap();
    let srv = TestServer::start(dir.path(), cfg()).await;
    let (vault_etag, prefix) = seed(&srv).await;
    srv.stop().await;

    let copy = tempfile::tempdir().unwrap();
    copy_dir(dir.path(), copy.path());
    std::fs::remove_dir_all(copy.path().join("checkpoints")).unwrap();
    assert!(
        verify_with_options(copy.path(), false),
        "an absent cache is not a verify problem"
    );

    let restored = TestServer::start(copy.path(), cfg()).await;
    let g = client()
        .get(restored.url("/v1/checkpoint"))
        .bearer_auth(RW)
        .send()
        .await
        .unwrap();
    assert_eq!(g.status(), 404);
    let created = client()
        .put(restored.url("/v1/checkpoint"))
        .bearer_auth(PUB)
        .header("content-type", "application/octet-stream")
        .header("if-none-match", "*")
        .header("x-ssync-checkpoint-seq", "1")
        .header("x-ssync-vault-etag", &vault_etag)
        .header("x-ssync-prefix", &prefix)
        .body(b"fresh on restore".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    restored.stop().await;
}

/// Two concurrent publishers racing on the same CAS token: both may finish
/// staging, but the fenced commit serializes them — one wins, the loser is
/// 412 with its staged scratch discarded and no leftovers.
#[tokio::test]
async fn failed_publication_leaves_no_staging_leftovers() {
    let dir = tempfile::tempdir().unwrap();
    let srv = TestServer::start(dir.path(), cfg()).await;
    let (vault_etag, prefix) = seed(&srv).await;
    let first = client()
        .put(srv.url("/v1/checkpoint"))
        .bearer_auth(PUB)
        .header("content-type", "application/octet-stream")
        .header("if-none-match", "*")
        .header("x-ssync-checkpoint-seq", "1")
        .header("x-ssync-vault-etag", &vault_etag)
        .header("x-ssync-prefix", &prefix)
        .body(b"seed".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), 201);
    let etag = first.headers().get("etag").unwrap().to_str().unwrap();

    // Both racers pass their cheap precheck against the same current slot;
    // only one fenced commit can win.
    let racer = |body: &'static [u8]| {
        client()
            .put(srv.url("/v1/checkpoint"))
            .bearer_auth(PUB)
            .header("content-type", "application/octet-stream")
            .header("if-match", etag)
            .header("x-ssync-checkpoint-seq", "1")
            .header("x-ssync-vault-etag", &vault_etag)
            .header("x-ssync-prefix", &prefix)
            .body(body.to_vec())
    };
    let (a, b) = tokio::join!(racer(b"racer-a").send(), racer(b"racer-b").send());
    let statuses = vec![a.unwrap().status(), b.unwrap().status()];
    let mut sorted = statuses.clone();
    sorted.sort();
    assert_eq!(sorted, vec![200, 412], "one fenced winner, one loser");

    let stored = dir.path().join("checkpoints").join("current");
    let current = std::fs::read(&stored).unwrap();
    let published = &current[152..];
    assert!(
        published == b"racer-a" || published == b"racer-b",
        "a complete winner slot is published"
    );
    let staging = dir.path().join("checkpoints").join(".staging");
    let leftovers: Vec<PathBuf> = std::fs::read_dir(&staging)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(leftovers.len(), 0, "no scratch left behind");
    srv.stop().await;
}

/// A staging namespace whose identity changes while the server runs is
/// refused safely: the pinned descriptor from startup no longer matches the
/// live path, so the publication refuses as damage before staging or
/// renaming anything, and the previously published slot is retained and
/// served byte for byte.
#[tokio::test]
async fn swapped_staging_namespace_refuses_publication_and_keeps_the_slot() {
    let dir = tempfile::tempdir().unwrap();
    let srv = TestServer::start(dir.path(), cfg()).await;
    let (vault_etag, prefix) = seed(&srv).await;
    let created = client()
        .put(srv.url("/v1/checkpoint"))
        .bearer_auth(PUB)
        .header("content-type", "application/octet-stream")
        .header("if-none-match", "*")
        .header("x-ssync-checkpoint-seq", "1")
        .header("x-ssync-vault-etag", &vault_etag)
        .header("x-ssync-prefix", &prefix)
        .body(b"original slot".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let etag = created
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();

    // Swap `.staging` for a different real directory while the server runs:
    // indistinguishable from the pinned one to a path-only check.
    let staging = dir.path().join("checkpoints").join(".staging");
    std::fs::rename(&staging, dir.path().join("staging-moved")).unwrap();
    std::fs::create_dir(&staging).unwrap();

    let refused = client()
        .put(srv.url("/v1/checkpoint"))
        .bearer_auth(PUB)
        .header("content-type", "application/octet-stream")
        .header("if-match", &etag)
        .header("x-ssync-checkpoint-seq", "1")
        .header("x-ssync-vault-etag", &vault_etag)
        .header("x-ssync-prefix", &prefix)
        .body(b"must not publish".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 500, "identity change refuses as damage");
    // Nothing was staged into the swapped-in directory, and the published
    // object on disk is still the original one, byte for byte.
    assert_eq!(std::fs::read_dir(&staging).unwrap().count(), 0);
    let kept = std::fs::read(dir.path().join("checkpoints").join("current")).unwrap();
    assert_eq!(&kept[152..], b"original slot");

    // The original slot is retained and served unchanged.
    let g = client()
        .get(srv.url("/v1/checkpoint"))
        .bearer_auth(RW)
        .send()
        .await
        .unwrap();
    assert_eq!(g.status(), 200);
    assert_eq!(g.headers().get("etag").unwrap().to_str().unwrap(), etag);
    assert_eq!(g.bytes().await.unwrap().as_ref(), b"original slot");
    srv.stop().await;
}

// --- M03: macOS ACLs are part of the exclusive-ownership invariant ---
//
// The mode bits do not carry the whole grant on macOS: an explicit ACL
// such as `group:everyone allow add_file,search,delete_child` leaves
// `st_mode` at 0700 while any principal can create or remove entries.
// Startup must refuse such a root before anything under the sidecar is
// created, cleaned or written, naming the ACL reason, and must never
// chmod or chown it to make it pass (the operator restores exclusivity).
// The fixtures here are disposable tempdirs; clearing the ACL with
// `chmod -N` restores acceptance without any other change.

/// Apply one ACL grant with macOS `chmod` and assert the mode bits still
/// look owner-only — the exact shape the gate review reproduced.
fn apply_gate_probe_acl(path: &Path) {
    let out = std::process::Command::new("chmod")
        .args([
            OsStr::new("+a#"),
            OsStr::new("0"),
            OsStr::new("everyone allow add_file,search,delete_child"),
            OsStr::new(path.as_os_str()),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "chmod +a failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mode = std::fs::metadata(path).unwrap().permissions().mode();
    assert_eq!(
        mode & 0o777,
        0o700,
        "the ACL must leave the mode bits clean"
    );
    let acl = std::process::Command::new("ls")
        .args(["-lde", path.to_str().unwrap()])
        .output()
        .unwrap();
    let listing = String::from_utf8_lossy(&acl.stdout);
    assert!(
        listing.contains("allow add_file"),
        "fixture ACL missing: {listing}"
    );
}

fn clear_acl(path: &Path) {
    let out = std::process::Command::new("chmod")
        .args([OsStr::new("-N"), OsStr::new(path.as_os_str())])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "chmod -N failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// An explicitly ACL-granted checkpoints root refuses startup, before
/// anything under the sidecar is touched, and the refusal repairs nothing.
/// After the operator clears the ACL the same directory starts and serves.
#[tokio::test]
async fn acl_granted_checkpoints_root_refuses_startup_and_clearing_restores() {
    if !cfg!(target_vendor = "apple") {
        eprintln!("macOS ACL probe; skipped on this platform");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    // First start initializes the store and creates the sidecar + staging,
    // owner-only — the state a copied/restored directory arrives in.
    let srv = TestServer::start(dir.path(), cfg()).await;
    srv.stop().await;
    let sidecar = dir.path().join("checkpoints");
    apply_gate_probe_acl(&sidecar);
    let before = sidecar_files(dir.path());

    let tokens = Tokens::new([RW]).unwrap();
    let err = Server::bind_with_config(
        dir.path(),
        "127.0.0.1:0".parse().unwrap(),
        tokens.clone(),
        cfg(),
        |_| Ok(()),
    )
    .await
    .err()
    .expect("an ACL-granted checkpoints root must refuse startup");
    let chain = format!("{err:#}");
    assert!(chain.contains("unsafe checkpoints root"), "{chain}");
    assert!(chain.contains("write-class"), "{chain}");
    // Refused before use: nothing under the sidecar was created, cleaned
    // or written, and nothing was repaired — the namespace and the ACL
    // and the mode are exactly as they were.
    assert_eq!(sidecar_files(dir.path()), before);
    apply_gate_probe_acl(&sidecar);
    assert_eq!(
        std::fs::metadata(&sidecar).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(sidecar_files(dir.path()), before);

    // The operator restores exclusivity; the server never does.
    clear_acl(&sidecar);
    let srv = TestServer::start(dir.path(), cfg()).await;
    let health = client().get(srv.url("/v1/health")).send().await.unwrap();
    assert_eq!(health.status(), 200);
    srv.stop().await;
    // Startup used the namespace and left it owner-only, never widened.
    assert_eq!(
        std::fs::metadata(&sidecar).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(sidecar.join(".staging"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
}

/// The same invariant on the staging directory: an ACL-granted
/// `.staging` refuses at open even when the root is clean, because
/// every publication and cleanup mutates that namespace by name.
#[tokio::test]
async fn acl_granted_checkpoints_staging_refuses_startup() {
    if !cfg!(target_vendor = "apple") {
        eprintln!("macOS ACL probe; skipped on this platform");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    // First start creates the sidecar and staging, owner-only.
    let srv = TestServer::start(dir.path(), cfg()).await;
    srv.stop().await;
    let staging = dir.path().join("checkpoints").join(".staging");
    apply_gate_probe_acl(&staging);

    let tokens = Tokens::new([RW]).unwrap();
    let err = Server::bind_with_config(
        dir.path(),
        "127.0.0.1:0".parse().unwrap(),
        tokens,
        cfg(),
        |_| Ok(()),
    )
    .await
    .err()
    .expect("an ACL-granted staging directory must refuse startup");
    let chain = format!("{err:#}");
    assert!(chain.contains("unsafe checkpoints staging"), "{chain}");
    assert!(chain.contains("write-class"), "{chain}");

    clear_acl(&staging);
    let srv = TestServer::start(dir.path(), cfg()).await;
    let health = client().get(srv.url("/v1/health")).send().await.unwrap();
    assert_eq!(health.status(), 200);
    srv.stop().await;
}
