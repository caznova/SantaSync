use super::*;
use std::{collections::BTreeMap, fs, path::PathBuf};
use tokio::process::Command;

fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            files.extend(snapshot(&entry.path()));
        } else if entry.file_type().unwrap().is_file() {
            files.insert(entry.path(), fs::read(entry.path()).unwrap());
        }
    }
    files
}
async fn verify(dir: &Path, ok: bool) -> String {
    let before = snapshot(dir);
    let out = Command::new(env!("CARGO_BIN_EXE_ssync-server"))
        .args(["verify", "--data-dir"])
        .arg(dir)
        .output()
        .await
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert_eq!(
        out.status.success(),
        ok,
        "{stdout} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout
            .lines()
            .last()
            .unwrap()
            .starts_with("verified blobs=")
    );
    assert_eq!(before, snapshot(dir));
    stdout
}

#[tokio::test]
async fn verify_checks_hash_shape_size_lock_database_and_log_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let s = Running::start(root).await;
    let data = vec![b'a'; 70 * 1024];
    let id = hash(&data);
    send(s.put(&format!("blobs/{id}")).body(data.clone()), 201).await;
    assert!(verify(root, false).await.contains("LOCK"));
    s.stop().await;
    assert_eq!(
        verify(root, true).await.trim(),
        format!(
            "verified blobs=1 bytes={} log_head=0 problems=0",
            data.len()
        )
    );
    let file = root.join("blobs").join(&id[..2]).join(&id[2..4]).join(&id);
    fs::write(&file, b"dcba").unwrap();
    assert!(verify(root, false).await.contains("hash mismatch"));
    fs::write(&file, b"").unwrap();
    std::os::unix::fs::symlink(root.join("tmp"), root.join("blobs/0a")).unwrap();
    fs::write(root.join("blobs/oops"), b"x").unwrap();
    let journal = root.join("journal");
    fs::write(&journal, b"damaged").unwrap();
    let result = verify(root, false).await;
    for problem in [
        "size 0",
        "invalid shard",
        "not a shard directory",
        "journal",
        "offset 0",
        "log_head=0 problems=5",
    ] {
        assert!(result.contains(problem), "{result}");
    }
}

#[tokio::test]
async fn verify_compares_the_checked_index_to_mixed_store_authority() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let s = Running::start(root).await;
    let packed = b"packed verify payload";
    let loose = vec![b'L'; 70 * 1024];
    for data in [packed.as_slice(), loose.as_slice()] {
        send(
            s.put(&format!("blobs/{}", hash(data))).body(data.to_vec()),
            201,
        )
        .await;
    }
    s.stop().await;
    let clean = format!(
        "verified blobs=2 bytes={} log_head=0 problems=0",
        packed.len() + loose.len()
    );
    assert_eq!(verify(root, true).await.trim(), clean);

    let index = root.join("packs/index");
    let original = fs::read_to_string(&index).unwrap();
    let (body, _) = original.split_once("checksum ").unwrap();
    let checked = |body: &str| {
        let hashed = body.strip_prefix("ssync-pack-index 2\n").unwrap_or(body);
        format!("{body}checksum {}\n", blake3::hash(hashed.as_bytes()))
    };
    let wrong_offset = body.replacen(" 0 40 ", " 0 41 ", 1);
    assert_ne!(body, wrong_offset);
    for bad in [
        checked(&wrong_offset),          // internally checksummed, but wrong location
        checked("ssync-pack-index 1\n"), // internally checksummed, but missing record
        format!("{body}checksum {}\n", "0".repeat(64)),
        format!("{original}trailing bytes"),
    ] {
        fs::write(&index, bad).unwrap();
        let report = verify(root, false).await;
        assert!(report.contains("pack index"), "{report}");
        assert!(report.contains("blobs=2"), "{report}");
    }
    fs::rename(&index, root.join("packs/.saved-index")).unwrap();
    assert!(verify(root, false).await.contains("pack index"));
    fs::rename(root.join("packs/.saved-index"), &index).unwrap();
    // A pre-upgrade v1 sidecar is still verified without rewriting it.
    let legacy = checked(&format!(
        "ssync-pack-index 1\n{} 0 40 {}\n",
        hash(packed),
        packed.len()
    ));
    fs::write(&index, legacy).unwrap();
    assert_eq!(verify(root, true).await.trim(), clean);
    fs::write(&index, original).unwrap();
    assert_eq!(verify(root, true).await.trim(), clean);
}

#[tokio::test]
async fn verify_sees_synced_journal_without_recovering_in_place() {
    let dir = tempdata();
    let root = dir.path();
    let (mut child, _, addr) =
        process::start(process::command(root).env("SSYNC_TOKENS", TOKEN)).await;
    let c = client();
    send(
        c.put(format!("http://{addr}/v1/vault"))
            .bearer_auth(TOKEN)
            .header("if-none-match", "*")
            .body("wrapped"),
        201,
    )
    .await;
    send(
        c.post(format!("http://{addr}/v1/log"))
            .bearer_auth(TOKEN)
            .header("x-ssync-record-id", "0".repeat(32))
            .body("record"),
        201,
    )
    .await;
    child.kill().await.unwrap();
    assert!(fs::metadata(root.join("journal")).unwrap().len() > 0);
    assert_eq!(
        verify(root, true).await.trim(),
        "verified blobs=0 bytes=0 log_head=1 problems=0"
    );
    let path = root.join("journal");
    let bytes = fs::read(&path).unwrap();
    fs::write(path, [bytes.as_slice(), b"partial"].concat()).unwrap();
    let result = verify(root, true).await;
    assert!(result.contains("7 bytes"));
    assert!(result.contains("log_head=1 problems=0"));
}
