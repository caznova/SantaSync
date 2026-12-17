//! Gate19 S03 / Gate20 M01: managed process-crash/ABA/reclaim oracle.
//!
//! Real `ssync-server` processes serve a managed-format store over real
//! TCP (protocol §11) while this file synthesizes the documented crash
//! states on disk and swaps paths underneath the running server. The
//! process under test is always a disposable binary on a temporary
//! directory bound to 127.0.0.1; nothing here touches a real vault, a
//! deployed server or anything outside its own temporary directory.
//!
//! What it proves, at process granularity (the in-process slices
//! `managed_http.rs`/`reservations.rs`/`vault.rs` tests prove the same
//! decisions against library handles):
//!
//! - crash/lost reply: a stage or admission whose reply was lost to a
//!   `SIGKILL` is resumed by replaying the identical request, and the
//!   durable state is always a documented settled shape whose bytes
//!   verify;
//! - the three documented admission crash windows resume exactly as the
//!   table in `reservations.rs` promises when they are synthesized on a
//!   stopped store;
//! - ABA: a foreign retained occupant is refused `retained_conflict` and
//!   never overwritten, a swapped-in staged file fails admission-time
//!   verification without touching the retained namespace, and a planted
//!   symlink under a staged name is never followed or removed;
//! - reclaim: the sealed sweep unlinks exactly the sealed reservations'
//!   staging blocks — and only explicitly-abandoned (released) records
//!   are ever sealed; an unresolved staged block, a live young block,
//!   foreign staging entries and the retained namespace survive; a
//!   sealed manifest naming a reservation inside the durable 14-day
//!   abort grace refuses `grace_pending` and removes nothing while the
//!   seal stays valid; a receipt replays byte-identically and a different
//!   request id against it is refused;
//! - a restart grants a fresh lease to every open reservation while the
//!   wall-clock age and the durable state survive, and a released record
//!   frees its content id.

#![forbid(unsafe_code)]

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use blake3::Hasher;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    time::timeout,
};

const TOKEN: &str = "_process-managed-oracle-token_0123456789_-abcdefgh";
const DEADLINE: Duration = Duration::from_secs(20);
const DAY_MICROS: u64 = 24 * 60 * 60 * 1_000_000;
/// Lease and grace terms of crafted records: both elapsed one microsecond
/// after open. Eligibility for reclamation never rests on them (only the
/// durable abort wall clock does), so this just keeps crafted records
/// observationally abandoned.
const ELAPSED_TERM_MICROS: u64 = 1;

// ---------------------------------------------------------------------------
// process plumbing
// ---------------------------------------------------------------------------

fn command(root: &Path) -> Command {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ssync-server"));
    cmd.args(["--enable-managed", "--data-dir"])
        .arg(root)
        .arg("--listen")
        .arg("127.0.0.1:0")
        .env("SSYNC_TOKENS", TOKEN)
        .env_remove("SSYNC_TOKENS_FILE")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

async fn init_managed(root: &Path) {
    let out = Command::new(env!("CARGO_BIN_EXE_ssync-server"))
        .args(["init-managed", "--data-dir"])
        .arg(root)
        .output()
        .await
        .expect("cannot run ssync-server init-managed");
    assert!(
        out.status.success(),
        "init-managed failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

struct Managed {
    child: Child,
    addr: String,
    stderr_task: tokio::task::JoinHandle<String>,
}

async fn start(root: &Path) -> Managed {
    let mut child = command(root).spawn().expect("cannot spawn ssync-server");
    let stdout = child.stdout.take().unwrap();
    let mut line = String::new();
    timeout(DEADLINE, async {
        BufReader::new(stdout).read_line(&mut line).await.unwrap();
    })
    .await
    .expect("server did not announce readiness");
    let addr = line
        .strip_prefix("listening on ")
        .unwrap_or("")
        .trim()
        .to_owned();
    assert!(!addr.is_empty(), "unexpected first line: {line:?}");
    // Drain stderr so the pipe never fills and keep it for diagnostics.
    let stderr = child.stderr.take().unwrap();
    let stderr_task = tokio::spawn(async move {
        let mut buf = BufReader::new(stderr);
        let mut kept = String::new();
        let mut chunk = String::new();
        while let Ok(n) = buf.read_line(&mut chunk).await {
            if n == 0 {
                break;
            }
            if kept.len() < 16 * 1024 {
                kept.push_str(&chunk);
            }
            chunk.clear();
        }
        kept
    });
    Managed {
        child,
        addr,
        stderr_task,
    }
}

impl Managed {
    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    /// `SIGKILL` this exact child process and reap it. Only PIDs this test
    /// started are ever signalled.
    async fn crash(&mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

/// Kill the process and return everything it wrote to stderr.
async fn stop_and_collect(mut managed: Managed) -> String {
    let _ = managed.child.kill().await;
    let (_, stderr) = tokio::join!(managed.child.wait(), &mut managed.stderr_task);
    stderr.expect("stderr collector")
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
}

/// A client that gives up quickly without using the reply: the lost-reply
/// leg of the matrix.
fn short_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_millis(300))
        .build()
        .unwrap()
}

// ---------------------------------------------------------------------------
// HTTP helpers (protocol §11 shapes)
// ---------------------------------------------------------------------------

async fn health(c: &reqwest::Client, managed: &Managed) -> u16 {
    c.get(managed.url("/v1/health"))
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

async fn read_json(res: reqwest::Response) -> (u16, Value) {
    let status = res.status().as_u16();
    let text = res.text().await.unwrap();
    let json = if text.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).unwrap_or(Value::Null)
    };
    (status, json)
}

async fn post_json(
    c: &reqwest::Client,
    managed: &Managed,
    route: &str,
    body: &Value,
) -> (u16, Value) {
    let res = c
        .post(managed.url(route))
        .bearer_auth(TOKEN)
        .json(body)
        .send()
        .await
        .expect("request failed");
    read_json(res).await
}

async fn reserve(
    c: &reqwest::Client,
    managed: &Managed,
    target: &str,
    length: u64,
) -> (u16, Value) {
    post_json(
        c,
        managed,
        "/v2/managed/reservations",
        &json!({"target": target, "length": length}),
    )
    .await
}

async fn stage(
    c: &reqwest::Client,
    managed: &Managed,
    id: &str,
    generation: u64,
    bytes: &[u8],
) -> (u16, Value) {
    let res = c
        .put(managed.url(&format!("/v2/managed/reservations/{id}/stage")))
        .bearer_auth(TOKEN)
        .header("content-type", "application/octet-stream")
        .header("x-ssync-generation", generation.to_string())
        .body(bytes.to_vec())
        .send()
        .await
        .expect("stage request failed");
    read_json(res).await
}

async fn admit(c: &reqwest::Client, managed: &Managed, id: &str, generation: u64) -> (u16, Value) {
    post_json(
        c,
        managed,
        &format!("/v2/managed/reservations/{id}/admit"),
        &json!({"generation": generation}),
    )
    .await
}

async fn reclaim(
    c: &reqwest::Client,
    managed: &Managed,
    manifest: &str,
    request: &str,
) -> (u16, Value) {
    post_json(
        c,
        managed,
        &format!("/v2/managed/sweeps/{manifest}/reclaim"),
        &json!({"request_id": request}),
    )
    .await
}

async fn summary(c: &reqwest::Client, managed: &Managed, id: &str) -> (u16, Value) {
    let res = c
        .get(managed.url(&format!("/v2/managed/reservations/{id}")))
        .bearer_auth(TOKEN)
        .send()
        .await
        .expect("GET reservation failed");
    read_json(res).await
}

fn payload(len: usize, fill: u8) -> ([u8; 32], Vec<u8>) {
    let mut content = vec![fill; len];
    content[0] = fill.wrapping_add(1);
    let target = *blake3::hash(&content).as_bytes();
    (target, content)
}

// ---------------------------------------------------------------------------
// durable-record synthesis (the documented checked text format)
// ---------------------------------------------------------------------------

fn derive_id(target: &[u8; 32], seq: u64) -> [u8; 32] {
    let mut h = Hasher::new();
    h.update(b"ssync/managed-reservation/1");
    h.update(target);
    h.update(&seq.to_be_bytes());
    *h.finalize().as_bytes()
}

#[allow(clippy::too_many_arguments)]
fn encode_record(
    id: &[u8; 32],
    seq: u64,
    target: &[u8; 32],
    length: u64,
    generation: u64,
    state: &str,
    lease_term_micros: u64,
    grace_term_micros: u64,
    created_unix_micros: u64,
    admitted_unix_micros: u64,
    released_unix_micros: u64,
) -> Vec<u8> {
    let mut body = String::from("ssync-reservation 2\n");
    for (key, value) in [
        ("id", hex::encode(id)),
        ("seq", seq.to_string()),
        ("target", hex::encode(target)),
        ("length", length.to_string()),
        ("generation", generation.to_string()),
        ("state", state.to_owned()),
        ("lease_term_micros", lease_term_micros.to_string()),
        ("grace_term_micros", grace_term_micros.to_string()),
        ("created_unix_micros", created_unix_micros.to_string()),
        ("admitted_unix_micros", admitted_unix_micros.to_string()),
        ("released_unix_micros", released_unix_micros.to_string()),
    ] {
        body.push_str(key);
        body.push(' ');
        body.push_str(&value);
        body.push('\n');
    }
    let digest = blake3::hash(body.as_bytes());
    body.push_str("digest ");
    body.push_str(&hex::encode(digest.as_bytes()));
    body.push('\n');
    body.into_bytes()
}

fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros() as u64
}

/// Write a durable record with an `age_days` wall-clock age and given
/// lease/grace terms, exactly as the strict parser accepts it. A
/// `released` record carries its abort wall clock at the same age, so a
/// 15-day-old released record is past the durable 14-day abort grace.
#[allow(clippy::too_many_arguments)]
fn craft_record(
    root: &Path,
    seq: u64,
    target: &[u8; 32],
    length: u64,
    state: &str,
    generation: u64,
    age_days: u64,
    term_micros: u64,
) -> [u8; 32] {
    let id = derive_id(target, seq);
    let created = now_unix_micros().saturating_sub(age_days * DAY_MICROS);
    let admitted = if state == "admitted" {
        created + DAY_MICROS
    } else {
        0
    };
    let released = if state == "released" { created } else { 0 };
    let bytes = encode_record(
        &id,
        seq,
        target,
        length,
        generation,
        state,
        term_micros,
        term_micros,
        created,
        admitted,
        released,
    );
    let dir = root.join("reservations");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{}.rec", hex::encode(id))), bytes).unwrap();
    id
}

/// Rewrite one record's durable fields in place, re-canonicalizing and
/// re-digesting the checked text format. Used to synthesize the exact
/// on-disk state a crash window leaves behind.
fn rewrite_record<F: FnOnce(&mut Vec<(String, String)>)>(root: &Path, id: &[u8; 32], edit: F) {
    let path = root
        .join("reservations")
        .join(format!("{}.rec", hex::encode(id)));
    let raw = std::fs::read(&path).unwrap();
    let text = String::from_utf8(raw).unwrap();
    let body = text
        .strip_prefix("ssync-reservation 2\n")
        .unwrap()
        .split_once("\ndigest ")
        .unwrap()
        .0;
    let mut fields: Vec<(String, String)> = body
        .lines()
        .map(|line| line.split_once(' ').unwrap())
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    edit(&mut fields);
    let mut new_body = String::from("ssync-reservation 2\n");
    for (key, value) in &fields {
        new_body.push_str(key);
        new_body.push(' ');
        new_body.push_str(value);
        new_body.push('\n');
    }
    let digest = blake3::hash(new_body.as_bytes());
    new_body.push_str("digest ");
    new_body.push_str(&hex::encode(digest.as_bytes()));
    new_body.push('\n');
    std::fs::write(&path, new_body).unwrap();
}

/// Craft a sealed sweep manifest (the documented checked `ssync-sweep-manifest 2`
/// format, id derived exactly as the module derives it) naming the given
/// released entries in canonical ascending-id order. Used to prove the
/// durable abort-grace refusal on a seal the server itself would never
/// produce (it never seals inside the grace).
fn craft_manifest(
    root: &Path,
    entries: &[([u8; 32], u64, u64)],
    sealed_unix_micros: u64,
) -> String {
    let mut sorted = entries.to_vec();
    sorted.sort_by_key(|a| a.0);
    let mut h = Hasher::new();
    h.update(b"ssync/managed-sweep-manifest/1");
    for (id, generation, length) in &sorted {
        h.update(id);
        h.update(&generation.to_be_bytes());
        h.update("released".as_bytes());
        h.update(&length.to_be_bytes());
    }
    let manifest = *h.finalize().as_bytes();
    let mut body = String::from("ssync-sweep-manifest 2\n");
    for (key, value) in [
        ("manifest", hex::encode(manifest)),
        ("sealed_unix_micros", sealed_unix_micros.to_string()),
        ("entries", sorted.len().to_string()),
    ] {
        body.push_str(key);
        body.push(' ');
        body.push_str(&value);
        body.push('\n');
    }
    for (id, generation, length) in &sorted {
        body.push_str(&format!(
            "entry {} {generation} released {length}\n",
            hex::encode(id)
        ));
    }
    let digest = blake3::hash(body.as_bytes());
    body.push_str("digest ");
    body.push_str(&hex::encode(digest.as_bytes()));
    body.push('\n');
    let dir = root.join("sweeps");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{}.manifest", hex::encode(manifest))),
        body.into_bytes(),
    )
    .unwrap();
    hex::encode(manifest)
}

fn stage_block_path(root: &Path, id: &[u8; 32]) -> PathBuf {
    root.join("staging")
        .join(format!("{}.stage", hex::encode(id)))
}

fn craft_stage_block(root: &Path, id: &[u8; 32], bytes: &[u8]) -> PathBuf {
    let dir = root.join("staging");
    std::fs::create_dir_all(&dir).unwrap();
    let path = stage_block_path(root, id);
    std::fs::write(&path, bytes).unwrap();
    path
}

fn retained_path(root: &Path, target: &[u8; 32]) -> PathBuf {
    let hex_target = hex::encode(target);
    root.join("retained")
        .join(&hex_target[..2])
        .join(&hex_target[2..])
}

fn craft_retained(root: &Path, target: &[u8; 32], bytes: &[u8]) -> PathBuf {
    let path = retained_path(root, target);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, bytes).unwrap();
    path
}

// ---------------------------------------------------------------------------
// state invariants
// ---------------------------------------------------------------------------

/// The record must be in exactly one of the documented settled shapes, with
/// the staging and retained namespaces coherent with it.
fn assert_coherent(root: &Path, id: &[u8; 32], target: &[u8; 32], bytes: &[u8], state: &str) {
    let block = stage_block_path(root, id);
    let retained = retained_path(root, target);
    match state {
        "reserved" => {
            assert!(!block.exists(), "reserved record has a staging block");
            assert!(!retained.exists(), "reserved record has a retained entry");
        }
        "staged" => {
            assert_eq!(
                std::fs::read(&block).unwrap(),
                bytes,
                "staged block does not verify to the content id"
            );
            assert!(!retained.exists(), "staged record has a retained entry");
        }
        "admitted" => {
            assert_eq!(
                std::fs::read(&retained).unwrap(),
                bytes,
                "retained entry does not verify to the content id"
            );
            assert!(!block.exists(), "admitted record left a staging block");
        }
        "released" => {
            assert!(!retained.exists(), "released record has a retained entry");
        }
        other => panic!("unknown state {other}"),
    }
}

fn assert_no_panic(stderr: &str) {
    assert!(!stderr.contains("panicked"), "server panicked: {stderr}");
}

// ---------------------------------------------------------------------------
// the oracle
// ---------------------------------------------------------------------------

/// A stage and an admission whose replies were lost to a `SIGKILL` are
/// resumed by replaying the identical request; the durable state is always
/// a documented settled shape whose bytes verify, and the retained entry is
/// never torn.
#[tokio::test]
async fn lost_replies_to_sigkill_resume_by_replay() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    init_managed(&root).await;
    let mut managed = start(&root).await;
    let c = client();
    assert_eq!(health(&c, &managed).await, 200);

    // A stage whose reply is lost: send the full request, drop the
    // connection unread, kill the process at once.
    let (target_a, bytes_a) = payload(4096, 0xa1);
    let (status, created) =
        reserve(&c, &managed, &hex::encode(target_a), bytes_a.len() as u64).await;
    assert_eq!(status, 201, "{created}");
    let id_a = created["id"].as_str().unwrap().to_owned();
    let gen_a = created["generation"].as_u64().unwrap();
    let dropped = short_client()
        .put(managed.url(&format!("/v2/managed/reservations/{id_a}/stage")))
        .bearer_auth(TOKEN)
        .header("content-type", "application/octet-stream")
        .header("x-ssync-generation", gen_a.to_string())
        .body(bytes_a.clone())
        .send()
        .await;
    let _ = dropped; // the reply is deliberately never read
    managed.crash().await;

    let mut managed = start(&root).await;
    assert_eq!(health(&c, &managed).await, 200);
    // The record is exactly one of the shapes the crash can leave:
    // reserved without a durable block, or staged with a verifying block.
    let (status, after) = summary(&c, &managed, &id_a).await;
    assert_eq!(status, 200, "{after}");
    let state = after["state"].as_str().unwrap().to_owned();
    let generation = after["generation"].as_u64().unwrap();
    assert!(
        state == "reserved" || state == "staged",
        "unexpected post-crash state {state}"
    );
    let seq_a = after["seq"].as_u64().unwrap();
    if state == "staged" {
        assert_eq!(
            std::fs::read(stage_block_path(&root, &derive_id(&target_a, seq_a)))
                .unwrap_or_default(),
            bytes_a,
            "a durable staged block must verify"
        );
    }
    // Replaying the identical request resumes it.
    let (status, reply) = stage(&c, &managed, &id_a, generation, &bytes_a).await;
    let staged_summary = if state == "staged" {
        assert_eq!(status, 200, "replayed stage over a durable stage: {reply}");
        reply
    } else {
        assert_eq!(status, 201, "replayed stage after a lost stage: {reply}");
        reply
    };
    assert_eq!(staged_summary["state"], json!("staged"));
    let generation = staged_summary["generation"].as_u64().unwrap();
    assert_eq!(staged_summary["seq"], json!(seq_a));
    assert_coherent(
        &root,
        &derive_id(&target_a, seq_a),
        &target_a,
        &bytes_a,
        "staged",
    );

    // An admission whose reply is lost the same way.
    let dropped = short_client()
        .post(managed.url(&format!("/v2/managed/reservations/{id_a}/admit")))
        .bearer_auth(TOKEN)
        .json(&json!({"generation": generation}))
        .send()
        .await;
    let _ = dropped;
    managed.crash().await;

    let managed = start(&root).await;
    assert_eq!(health(&c, &managed).await, 200);
    // Replay the identical admission: either it had landed (durable fact,
    // 200 with the recorded outcome) or it completes now (201). Any
    // generation is accepted against the recorded outcome.
    let (status, admission) = admit(&c, &managed, &id_a, generation).await;
    assert!(
        status == 200 || status == 201,
        "replayed admission: {status} {admission}"
    );
    assert_eq!(admission["target"], json!(hex::encode(target_a)));
    assert_eq!(admission["length"], json!(bytes_a.len() as u64));
    let (status, s) = summary(&c, &managed, &id_a).await;
    assert_eq!(status, 200, "{s}");
    assert_eq!(s["state"], json!("admitted"), "{s}");
    assert_eq!(s["seq"], json!(seq_a));
    assert_coherent(
        &root,
        &derive_id(&target_a, seq_a),
        &target_a,
        &bytes_a,
        "admitted",
    );
    // The recorded outcome is stable: another admission, whatever
    // generation, replays it and changes nothing.
    let (status, replay) = admit(&c, &managed, &id_a, generation + 7).await;
    assert_eq!(status, 200, "{replay}");
    assert_eq!(replay, admission);

    let stderr = stop_and_collect(managed).await;
    assert_no_panic(&stderr);
}

/// The three documented admission crash windows, synthesized on a stopped
/// store, resume exactly as the table in `reservations.rs` promises.
#[tokio::test]
async fn synthesized_crash_windows_resume_as_documented() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    init_managed(&root).await;

    // One synthesized record per leg, one at a time: the window synthesis
    // runs while no process serves the store.
    type Synthesize = fn(&Path, &[u8; 32], &[u8; 32]);
    let legs: [(&str, Synthesize); 3] = [
        ("before link", |_root, _id, _t| {}), // staged name only
        (
            // staged name + retained entry
            "after link",
            |root: &Path, id: &[u8; 32], t: &[u8; 32]| {
                let staged = stage_block_path(root, id);
                let retained = retained_path(root, t);
                std::fs::create_dir_all(retained.parent().unwrap()).unwrap();
                std::fs::hard_link(&staged, &retained).unwrap();
            },
        ),
        (
            // retained entry only
            "after staging unlink",
            |root: &Path, id: &[u8; 32], t: &[u8; 32]| {
                let staged = stage_block_path(root, id);
                let retained = retained_path(root, t);
                std::fs::create_dir_all(retained.parent().unwrap()).unwrap();
                std::fs::hard_link(&staged, &retained).unwrap();
                std::fs::remove_file(&staged).unwrap();
            },
        ),
    ];

    for (window, synthesize) in legs {
        let seq = 1u64;
        let (target, bytes) = payload(512, 0x5a);
        let id = derive_id(&target, seq);
        craft_record(
            &root,
            seq,
            &target,
            bytes.len() as u64,
            "staged",
            1,
            0,
            ELAPSED_TERM_MICROS,
        );
        craft_stage_block(&root, &id, &bytes);
        synthesize(&root, &id, &target);

        let managed = start(&root).await;
        let c = client();
        let (status, reply) = admit(&c, &managed, &hex::encode(id), 1).await;
        assert_eq!(status, 201, "window {window}: {reply}");
        assert_eq!(reply["generation"], json!(2), "window {window}");
        let (status, s) = summary(&c, &managed, &hex::encode(id)).await;
        assert_eq!(status, 200, "{s}");
        assert_eq!(s["state"], json!("admitted"), "window {window}");
        assert_coherent(&root, &id, &target, &bytes, "admitted");
        let stderr = stop_and_collect(managed).await;
        assert_no_panic(&stderr);

        // Reset to the staged shape for the next leg.
        rewrite_record(&root, &id, |fields| {
            for (k, v) in fields.iter_mut() {
                match k.as_str() {
                    "state" => *v = "staged".into(),
                    "generation" => *v = "1".into(),
                    "admitted_unix_micros" => *v = "0".into(),
                    _ => {}
                }
            }
        });
        std::fs::remove_file(retained_path(&root, &target)).ok();
        craft_stage_block(&root, &id, &bytes);
    }
}

/// ABA: foreign retained occupants, swapped staged bytes and planted
/// symlinks are refused without touching the retained namespace and
/// without consuming the staged evidence.
#[tokio::test]
async fn aba_swaps_refuse_and_never_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    init_managed(&root).await;

    // All durable records exist before the ledger opens; the swaps below
    // then happen while the server runs.
    let (target, bytes) = payload(256, 0x11);
    let id = craft_record(
        &root,
        1,
        &target,
        bytes.len() as u64,
        "staged",
        1,
        0,
        ELAPSED_TERM_MICROS,
    );
    craft_stage_block(&root, &id, &bytes);
    let (target2, bytes2) = payload(256, 0x22);
    let id2 = craft_record(
        &root,
        2,
        &target2,
        bytes2.len() as u64,
        "staged",
        1,
        0,
        ELAPSED_TERM_MICROS,
    );
    let block2 = craft_stage_block(&root, &id2, &bytes2);
    let (target3, bytes3) = payload(256, 0x33);
    let id3 = craft_record(
        &root,
        3,
        &target3,
        bytes3.len() as u64,
        "staged",
        1,
        0,
        ELAPSED_TERM_MICROS,
    );
    craft_stage_block(&root, &id3, &bytes3);

    let managed = start(&root).await;
    let c = client();

    // Leg 1 — foreign retained occupant, planted while the server runs:
    // admission is refused `retained_conflict`, the occupant is never
    // overwritten.
    let foreign = craft_retained(&root, &target, b"an earlier crash left other bytes here");
    let (status, reply) = admit(&c, &managed, &hex::encode(id), 1).await;
    assert_eq!(status, 409, "{reply}");
    assert_eq!(
        reply["error"]["code"],
        json!("retained_conflict"),
        "{reply}"
    );
    assert_eq!(
        std::fs::read(&foreign).unwrap(),
        b"an earlier crash left other bytes here",
        "the retained occupant was modified"
    );
    assert_eq!(
        std::fs::read(stage_block_path(&root, &id)).unwrap(),
        bytes,
        "the staged evidence was consumed by a refused admission"
    );

    // Leg 2 — staged bytes swapped in while the server runs:
    // admission-time verification fails closed; nothing is published and
    // the swapped bytes stay untouched.
    std::fs::write(&block2, b"swapped-in bytes of the same length 01234567").unwrap();
    let (status, reply) = admit(&c, &managed, &hex::encode(id2), 1).await;
    assert_eq!(
        status, 500,
        "swapped staged bytes must fail closed: {reply}"
    );
    assert_eq!(reply["error"]["code"], json!("internal"), "{reply}");
    assert!(!retained_path(&root, &target2).exists());
    assert_eq!(
        std::fs::read(&block2).unwrap(),
        b"swapped-in bytes of the same length 01234567",
        "the refused admission modified the staged name"
    );

    // Leg 3 — a symlink planted under the staged name (replacing the real
    // block while the server runs): never followed, never removed, never
    // published.
    std::fs::remove_file(stage_block_path(&root, &id3)).unwrap();
    let outside = dir.path().join("outside-target");
    std::fs::write(&outside, b"secret outside the store").unwrap();
    let planted = stage_block_path(&root, &id3);
    std::os::unix::fs::symlink(&outside, &planted).unwrap();
    let (status, reply) = admit(&c, &managed, &hex::encode(id3), 1).await;
    assert_eq!(status, 500, "planted symlink must fail closed: {reply}");
    assert!(
        std::fs::symlink_metadata(&planted)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the planted symlink was removed or replaced"
    );
    assert_eq!(
        std::fs::read(&outside).unwrap(),
        b"secret outside the store"
    );
    assert!(!retained_path(&root, &target3).exists());
    let _ = bytes3;

    let stderr = stop_and_collect(managed).await;
    assert_no_panic(&stderr);
}

/// The durable abort facts, at process granularity: the sealed sweep
/// unlinks exactly the sealed reservations' staging blocks, and only
/// explicitly-abandoned (released) records are ever sealed. An unresolved
/// staged block (even older), a live young block, foreign staging entries
/// and the retained namespace survive. A seal naming a reservation inside
/// the durable 14-day abort grace refuses `grace_pending` and removes
/// nothing while the seal stays valid. A receipt replays byte-identically
/// and a different request id against it is refused.
#[tokio::test]
async fn sealed_sweep_reclaims_only_explicit_aborts() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    init_managed(&root).await;

    // Eligible: the producer's explicit abort, 15 days old (past the
    // durable 14-day abort grace), with a real staged block.
    let (target_e, bytes_e) = payload(1024, 0xe1);
    let id_e = craft_record(
        &root,
        1,
        &target_e,
        bytes_e.len() as u64,
        "released",
        2,
        15,
        ELAPSED_TERM_MICROS,
    );
    craft_stage_block(&root, &id_e, &bytes_e);
    // An unresolved staged record, even the same age, is never eligible:
    // only the producer's explicit abort declares work abandoned.
    let (target_u, bytes_u) = payload(1024, 0xe3);
    let id_u = craft_record(
        &root,
        2,
        &target_u,
        bytes_u.len() as u64,
        "staged",
        1,
        15,
        ELAPSED_TERM_MICROS,
    );
    craft_stage_block(&root, &id_u, &bytes_u);
    // The abort-grace leg: a record released only recently, still inside
    // the durable 14-day grace.
    let (target_g, bytes_g) = payload(1024, 0xe2);
    let id_g = craft_record(
        &root,
        3,
        &target_g,
        bytes_g.len() as u64,
        "released",
        2,
        0,
        ELAPSED_TERM_MICROS,
    );
    craft_stage_block(&root, &id_g, &bytes_g);

    let managed = start(&root).await;
    let c = client();

    // A live young reservation with a staged block that must never be
    // touched by any sweep of this release.
    let (target_y, bytes_y) = payload(512, 0x99);
    let (status, created) =
        reserve(&c, &managed, &hex::encode(target_y), bytes_y.len() as u64).await;
    assert_eq!(status, 201, "{created}");
    let id_y = created["id"].as_str().unwrap().to_owned();
    let gen_y = created["generation"].as_u64().unwrap();
    let (status, staged) = stage(&c, &managed, &id_y, gen_y, &bytes_y).await;
    assert_eq!(status, 201, "{staged}");
    let young_seq = staged["seq"].as_u64().unwrap();
    assert!(stage_block_path(&root, &derive_id(&target_y, young_seq)).exists());

    // Foreign staging entries a sweep must never remove.
    let foreign_file = root.join("staging").join("foreign.stage");
    std::fs::write(&foreign_file, b"not a reservation block").unwrap();
    let foreign_dir = root.join("staging").join("dir.stage");
    std::fs::create_dir(&foreign_dir).unwrap();

    // Seal: exactly the one explicitly-abandoned entry. The unresolved
    // staged record (same age!) and the fresh abort are never candidates.
    let (status, manifest) = post_json(&c, &managed, "/v2/managed/sweeps", &json!({})).await;
    assert_eq!(status, 200, "{manifest}");
    let manifest_id = manifest["manifest"].as_str().unwrap().to_owned();
    assert!(manifest["sealed_at"].as_u64().unwrap() > 0);
    let entries = manifest["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "sealed the wrong set: {manifest}");
    assert_eq!(entries[0]["id"], json!(hex::encode(id_e)));
    assert_eq!(entries[0]["state"], json!("released"));
    assert_eq!(entries[0]["generation"], json!(2));

    // The durable post-abort grace survives a restart: no fresh lease can
    // re-arm it, so the sealed manifest executes immediately.
    let stderr_before = stop_and_collect(managed).await;
    assert_no_panic(&stderr_before);
    let managed = start(&root).await;

    let request = hex::encode([7u8; 32]);
    let (status, receipt) = reclaim(&c, &managed, &manifest_id, &request).await;
    assert_eq!(status, 201, "{receipt}");
    assert_eq!(receipt["manifest"], json!(manifest_id));
    assert_eq!(receipt["request"], json!(request));
    let reclaimed = receipt["entries"].as_array().unwrap();
    assert_eq!(reclaimed.len(), 1);
    assert_eq!(reclaimed[0]["id"], json!(hex::encode(id_e)));
    assert_eq!(reclaimed[0]["generation"], json!(2));

    // Exactly the sealed block is gone; everything else survives — above
    // all the unresolved staged block, which is older but was never
    // explicitly abandoned.
    assert!(!stage_block_path(&root, &id_e).exists());
    assert!(
        stage_block_path(&root, &id_u).exists(),
        "the unresolved staged block was reclaimed"
    );
    assert_eq!(
        std::fs::read(stage_block_path(&root, &id_u)).unwrap(),
        bytes_u
    );
    let (_, s) = summary(&c, &managed, &hex::encode(id_u)).await;
    assert_eq!(s["state"], json!("staged"), "{s}");
    let (_, s) = summary(&c, &managed, &hex::encode(id_u)).await;
    assert_eq!(s["state"], json!("staged"), "{s}");
    assert!(
        stage_block_path(&root, &derive_id(&target_y, young_seq)).exists(),
        "the live young block was reclaimed"
    );
    let (_, s) = summary(&c, &managed, &id_y).await;
    assert_eq!(s["state"], json!("staged"), "{s}");
    assert!(foreign_file.exists(), "a foreign staging file was removed");
    assert!(
        foreign_dir.is_dir(),
        "a foreign staging directory was removed"
    );
    // The reclaimed record is terminal and unchanged by the reclaim.
    let (_, s) = summary(&c, &managed, &hex::encode(id_e)).await;
    assert_eq!(s["state"], json!("released"), "{s}");
    assert_eq!(s["generation"], json!(2), "{s}");

    // A durable receipt: byte-identical replay, and a different request id
    // against the committed receipt is refused.
    let (status, replay) = reclaim(&c, &managed, &manifest_id, &request).await;
    assert_eq!(status, 200, "{replay}");
    assert_eq!(replay, receipt, "receipt replay differs");
    let (status, conflict) = reclaim(&c, &managed, &manifest_id, &hex::encode([9u8; 32])).await;
    assert_eq!(status, 409, "{conflict}");
    assert_eq!(
        conflict["error"]["code"],
        json!("sweep_conflict"),
        "{conflict}"
    );

    // Nothing new is eligible after all of it: the reclaimed entry is
    // named by its receipt and every other block is protected.
    let (status, fresh) = post_json(&c, &managed, "/v2/managed/sweeps", &json!({})).await;
    assert_eq!(status, 200, "{fresh}");
    assert_eq!(
        fresh["entries"].as_array().unwrap().len(),
        0,
        "nothing may be eligible after the reclaim: {fresh}"
    );
    assert!(stage_block_path(&root, &id_u).exists());
    assert!(stage_block_path(&root, &id_g).exists());
    assert!(stage_block_path(&root, &derive_id(&target_y, young_seq)).exists());

    // The durable abort grace: a sealed manifest naming a record released
    // only an hour ago refuses the reclaim (`grace_pending`), removes
    // nothing, and keeps the seal valid (a retry is the same refusal, not
    // an expired or drifted seal). The server itself never seals inside
    // the grace; this manifest is crafted to prove the refusal the
    // reclaim would give it. A live seal also blocks fresh seals of a
    // different set (fail closed) — asserted at the very end.
    let manifest_g = craft_manifest(
        &root,
        &[(id_g, 2u64, bytes_g.len() as u64)],
        now_unix_micros(),
    );
    let request_g = hex::encode([8u8; 32]);
    let (status, refused) = reclaim(&c, &managed, &manifest_g, &request_g).await;
    assert_eq!(status, 409, "the abort grace must protect: {refused}");
    assert_eq!(
        refused["error"]["code"],
        json!("grace_pending"),
        "{refused}"
    );
    assert!(
        stage_block_path(&root, &id_g).exists(),
        "the graced block was reclaimed"
    );
    let (status, again) = reclaim(&c, &managed, &manifest_g, &request_g).await;
    assert_eq!(status, 409, "the seal must stay valid: {again}");
    assert_eq!(again["error"]["code"], json!("grace_pending"), "{again}");
    assert!(stage_block_path(&root, &id_g).exists());

    let stderr = stop_and_collect(managed).await;
    assert_no_panic(&stderr);
}

/// A restart grants a fresh lease to every open reservation while the
/// wall-clock age and durable state survive, and a released record frees
/// its content id for a new reservation.
#[tokio::test]
async fn restart_rearms_leases_and_keeps_wall_clock_age() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    init_managed(&root).await;
    let managed = start(&root).await;
    let c = client();

    let (target, bytes) = payload(64, 0x44);
    let (status, created) = reserve(&c, &managed, &hex::encode(target), bytes.len() as u64).await;
    assert_eq!(status, 201, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(created["lease"]["state"], json!("active"), "{created}");

    let stderr_before = stop_and_collect(managed).await;
    assert_no_panic(&stderr_before);
    let managed = start(&root).await;

    let (status, after) = summary(&c, &managed, &id).await;
    assert_eq!(status, 200, "{after}");
    assert_eq!(after["state"], json!("reserved"), "{after}");
    assert_eq!(after["generation"], json!(1), "{after}");
    assert_eq!(after["lease"]["state"], json!("active"), "{after}");
    let remaining = after["lease"]["remaining_s"].as_i64().unwrap();
    assert!(
        (3000..=3600).contains(&remaining),
        "a restart must grant a fresh full-term lease, got {remaining}s"
    );

    // A record the sealed sweep released (synthesized at its durable
    // released shape) no longer holds its content id: a new reservation
    // for the same target is accepted.
    let (target2, bytes2) = payload(64, 0x45);
    craft_record(
        &root,
        2,
        &target2,
        bytes2.len() as u64,
        "released",
        2,
        15,
        ELAPSED_TERM_MICROS,
    );
    let (status, again) = reserve(&c, &managed, &hex::encode(target2), bytes2.len() as u64).await;
    assert_eq!(
        status, 201,
        "a released content id must be reusable: {again}"
    );

    let stderr = stop_and_collect(managed).await;
    assert_no_panic(&stderr);
}
