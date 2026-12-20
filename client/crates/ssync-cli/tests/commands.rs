//! Black-box tests. Only setup, synchronization with an in-flight process, and
//! deliberate storage damage use TestServer's out-of-band test controls.
#[path = "support/phase3.rs"]
mod phase3;
#[path = "support/trace.rs"]
mod trace;
use ssync_format::{VaultHeader, record::op::Kind};
use ssync_net::{CallKind, Remote};
use ssync_testserver::{TEST_TOKEN, TestServer};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
};
use tempfile::TempDir;
use trace::{Gate, Trace};

const PASS: &str = "test-phrase !do not echo!";
const NEW: &str = "second test-phrase (do not echo)";
const WRONG: &str = "incorrect verification phrase";
const CHUNK: usize = ssync_format::blob::WRITER_CHUNK_SIZE as usize;

struct Lab {
    root: TempDir,
    server: TestServer,
    token: PathBuf,
    trace: Option<Trace>,
}
struct Lines {
    stdout: String,
    stderr: String,
}
fn checked(o: Output, ok: bool) -> Lines {
    let out = Lines {
        stdout: String::from_utf8(o.stdout).unwrap(),
        stderr: String::from_utf8(o.stderr).unwrap(),
    };
    for secret in [TEST_TOKEN, PASS, NEW, WRONG] {
        assert!(
            !out.stdout.contains(secret) && !out.stderr.contains(secret),
            "credential in child output"
        );
    }
    assert_eq!(
        o.status.success(),
        ok,
        "ssync exit {}; stdout: {}; stderr: {}",
        o.status,
        out.stdout,
        out.stderr
    );
    out
}
fn arg(path: &Path) -> &str {
    path.to_str().unwrap()
}
impl Lab {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let token = root.path().join("bearer");
        fs::write(&token, format!("{TEST_TOKEN}\r\n")).unwrap();
        Self {
            root,
            server: TestServer::start().unwrap(),
            token,
            trace: None,
        }
    }
    fn traced() -> Self {
        let mut lab = Self::new();
        lab.trace = Some(Trace::new(lab.server.url()));
        lab
    }
    fn gate(&self, method: &'static str, nth: usize) -> Gate {
        self.trace.as_ref().unwrap().gate(method, "/v1/blobs/", nth)
    }
    fn path(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }
    fn cmd(&self, state: &str, pw: &str, args: &[&str]) -> Command {
        for secret in [PASS, NEW, WRONG, TEST_TOKEN] {
            assert!(
                !args.iter().any(|s| s.contains(secret)),
                "credential in ssync argv"
            );
        }
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ssync"));
        cmd.env("SSYNC_STATE", self.path(state))
            .env("SSYNC_PASSWORD", pw)
            .env_remove("SSYNC_NEW_PASSWORD")
            .args(args)
            .stdin(Stdio::null());
        cmd
    }
    fn run(&self, state: &str, pw: &str, args: &[&str], ok: bool) -> Lines {
        checked(self.cmd(state, pw, args).output().unwrap(), ok)
    }
    fn setup(&self, state: &str, subcommand: &str, pw: &str, ok: bool) -> Lines {
        self.run(
            state,
            pw,
            &[
                subcommand,
                "--server",
                self.trace
                    .as_ref()
                    .map_or(self.server.url(), |t| t.url.as_str()),
                "--token-file",
                arg(&self.token),
                "--device-name",
                "Test CLI",
            ],
            ok,
        )
    }
    fn init(&self) -> String {
        let out = self.setup("writer", "init", PASS, true);
        assert!(out.stdout.contains("Store this recovery key"));
        let keys: Vec<_> = out
            .stdout
            .lines()
            .filter(|l| {
                l.len() == 64
                    && l.split('-').count() == 13
                    && l.split('-').all(|g| {
                        g.len() == 4
                            && g.bytes()
                                .all(|b| b.is_ascii_uppercase() || (b'2'..=b'7').contains(&b))
                    })
            })
            .collect();
        assert_eq!(keys.len(), 1);
        assert_eq!(out.stdout.matches(keys[0]).count(), 1);
        assert!(!out.stderr.contains(keys[0]));
        let h = self.header();
        h.open_with_recovery_key(&ssync_format::RecoveryKey::parse(keys[0]).unwrap())
            .unwrap();
        keys[0].to_owned()
    }
    /// Raw SQLCipher with the vault's K_local: what anyone holding the password could read.
    fn keyed(&self, rel: &str) -> rusqlite::Connection {
        let key = self.header().open_with_password(PASS).unwrap().local_key();
        let db = rusqlite::Connection::open(self.path(rel)).unwrap();
        db.execute_batch(&format!(
            "PRAGMA key = \"x'{}'\"; PRAGMA temp_store=MEMORY;",
            blake3::Hash::from_bytes(*key.as_bytes()).to_hex()
        ))
        .unwrap();
        db
    }
    fn header(&self) -> VaultHeader {
        VaultHeader::from_json(&self.server.store().get_vault().unwrap().unwrap().bytes).unwrap()
    }
}
fn pattern(path: &Path, len: usize, seed: u8) {
    let mut file = File::create(path).unwrap();
    let block: Vec<u8> = (0..65536)
        .map(|i| (i as u8).wrapping_mul(3).wrapping_add(seed))
        .collect();
    for i in (0..len).step_by(block.len()) {
        file.write_all(&block[..(len - i).min(block.len())])
            .unwrap();
    }
}
fn hash(path: &Path) -> blake3::Hash {
    let mut h = blake3::Hasher::new();
    io::copy(&mut File::open(path).unwrap(), &mut h).unwrap();
    h.finalize()
}
fn private_tree(path: &Path, rk: &str) {
    let m = path.symlink_metadata().unwrap();
    assert_eq!(m.permissions().mode() & 0o077, 0, "{}", path.display());
    if m.is_dir() {
        for p in fs::read_dir(path).unwrap() {
            private_tree(&p.unwrap().path(), rk);
        }
    } else if !path.ancestors().any(|a| a.ends_with("blobs")) {
        let bytes = fs::read(path).unwrap();
        for s in [PASS, NEW, rk] {
            assert!(
                !bytes.windows(s.len()).any(|w| w == s.as_bytes()),
                "plaintext password or recovery key in state"
            );
        }
    }
}

#[test]
fn restored_root_is_read_after_final_component_was_a_file() {
    check_root_replacement("Root");
}

#[test]
fn restored_root_after_suffixed_import_slash() {
    check_root_replacement("Root/");
}

#[test]
fn restored_root_after_suffixed_import_dot() {
    check_root_replacement("Root/.");
}

#[test]
fn restored_root_via_parent_alias_plain() {
    check_root_replacement_at("alias/Root", true);
}

#[test]
fn restored_root_via_parent_alias_slash() {
    check_root_replacement_at("alias/Root/", true);
}

#[test]
fn restored_root_via_parent_alias_dot() {
    check_root_replacement_at("alias/Root/.", true);
}

fn check_root_replacement(spelling: &str) {
    check_root_replacement_at(spelling, false);
}

fn check_root_replacement_at(spelling: &str, alias: bool) {
    let lab = Lab::new();
    lab.init();
    let root = if alias {
        fs::create_dir(lab.path("physical")).unwrap();
        symlink("physical", lab.path("alias")).unwrap();
        lab.path("physical/Root")
    } else {
        lab.path("Root")
    };
    let spelled = lab.path(spelling);
    fs::create_dir(&root).unwrap();
    fs::write(root.join("item"), b"data").unwrap();
    let import =
        |path: &Path, ok| lab.run("writer", PASS, &["import", arg(path), "--no-thumbs"], ok);
    let check = |path: &Path, expected| {
        let out = import(path, true);
        assert!(out.stdout.contains(expected), "{}", out.stdout);
    };
    let read = "files=1 bytes_read=4 skipped=0 unchanged=0 failed=0";
    let skip = "files=0 bytes_read=0 skipped=0 unchanged=1 failed=0";
    check(&root, read);
    check(&spelled, skip);

    let saved = lab.path("saved");
    fs::rename(&root, &saved).unwrap();
    fs::write(&root, b"replacement").unwrap();
    let failure = import(&spelled, false);
    assert!(
        failure.stderr.contains("Not a directory"),
        "{}",
        failure.stderr
    );
    fs::remove_file(&root).unwrap();
    fs::rename(saved, &root).unwrap();
    check(&root, read);
    check(&spelled, skip);
}

#[test]
fn root_via_parent_alias_requires_a_regular_leaf_in_the_observed_parent() {
    let lab = Lab::new();
    lab.init();
    let root = lab.path("physical/Root");
    let alias = lab.path("alias");
    let saved = lab.path("saved");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("item"), b"data").unwrap();
    symlink("physical", &alias).unwrap();
    symlink("Root", lab.path("physical/link")).unwrap();
    let import =
        |path: &Path, ok| lab.run("writer", PASS, &["import", arg(path), "--no-thumbs"], ok);
    import(&root, true);
    for directory in [true, false] {
        if !directory {
            fs::rename(&root, &saved).unwrap();
            fs::write(&root, b"replacement").unwrap();
        }
        for spelling in ["alias/link", "alias/link/", "alias/link/."] {
            import(&lab.path(spelling), false);
        }
    }
    // Neither a dangling parent nor a different parent proves anything about physical/Root.
    fs::remove_file(&alias).unwrap();
    symlink("other", &alias).unwrap();
    import(&lab.path("alias/Root"), false);
    fs::create_dir(lab.path("other")).unwrap();
    fs::write(lab.path("other/Root"), b"other").unwrap();
    import(&lab.path("alias/Root"), false);
    fs::remove_file(&root).unwrap();
    fs::rename(saved, &root).unwrap();
    let out = import(&root, true);
    assert!(
        out.stdout
            .contains("files=0 bytes_read=0 skipped=0 unchanged=1 failed=0"),
        "{}",
        out.stdout
    );
}

#[test]
fn suffixed_root_inside_state_is_refused_before_opening_vault() {
    let lab = Lab::new();
    let state = lab.path("writer");
    fs::create_dir(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(state.join("Root"), b"replacement").unwrap();
    for spelling in ["writer/Root/", "writer/Root/."] {
        let failure = lab.run(
            "writer",
            WRONG,
            &["import", arg(&lab.path(spelling))],
            false,
        );
        assert!(
            failure.stderr.contains("must be disjoint"),
            "{}",
            failure.stderr
        );
        assert_eq!(fs::read_dir(&state).unwrap().count(), 1);
    }
}

#[test]
fn failed_root_fences_only_the_observed_case_spelling() {
    let lab = Lab::new();
    lab.init();
    let root = lab.path("Root");
    let alias = lab.path("root");
    fs::create_dir(&root).unwrap();
    let case_alias = alias.try_exists().unwrap();
    fs::write(root.join("item"), b"data").unwrap();
    let import =
        |path: &Path, ok| lab.run("writer", PASS, &["import", arg(path), "--no-thumbs"], ok);
    let check = |path: &Path, expected| {
        let out = import(path, true);
        assert!(out.stdout.contains(expected), "{}", out.stdout);
    };
    let read = "files=1 bytes_read=4 skipped=0 unchanged=0 failed=0";
    let skip = "files=0 bytes_read=0 skipped=0 unchanged=1 failed=0";
    check(&root, read);
    check(if case_alias { &alias } else { &root }, skip);

    let saved = lab.path("saved");
    fs::rename(&root, &saved).unwrap();
    fs::write(&root, b"replacement").unwrap();
    let link = lab.path("link");
    symlink(&root, &link).unwrap();
    import(&link, false);
    import(&lab.path("link/"), false);
    import(&lab.path("link/."), false);
    fs::remove_file(&root).unwrap();
    fs::rename(&saved, &root).unwrap();
    check(&root, skip); // A final symlink must not fence its target's receipts.

    fs::rename(&root, &saved).unwrap();
    let replacement = if case_alias { &root } else { &alias };
    fs::write(replacement, b"replacement").unwrap();
    let failure = import(&alias, false);
    assert!(
        failure.stderr.contains("Not a directory"),
        "{}",
        failure.stderr
    );
    fs::remove_file(replacement).unwrap();
    fs::rename(saved, &root).unwrap();
    check(&root, if case_alias { read } else { skip });
    check(&root, skip);
}

#[test]
fn roundtrip_and_offline_pins() {
    let lab = Lab::new();
    let key = lab.init();
    let source = lab.path("src");
    let folder = source.join("cafe\u{301}");
    fs::create_dir_all(folder.join("โฟลเดอร์ว่าง")).unwrap();
    symlink("does-not-exist", source.join("symbolic")).unwrap();
    let files = [
        ("ก่อน", CHUNK - 1),
        ("พอดี", CHUNK),
        ("เกิน", CHUNK + 1),
        ("ze\u{301}ro", 0),
    ];
    for (i, (name, size)) in files.iter().enumerate() {
        pattern(&folder.join(name), *size, i as u8);
    }
    let import = [
        "import",
        arg(&source),
        "--to",
        "/photos",
        "--jobs",
        "2",
        "--no-thumbs",
    ];
    let out = lab.run("writer", PASS, &import, true);
    assert!(out.stdout.contains(
        "files=4 bytes_read=12582912 skipped=1 unchanged=0 failed=0 thumbnail_failures=0"
    ));
    assert!(out.stderr.contains("skipped\tsymbolic\tsymlink"));
    let head = lab.server.store().log_head().unwrap();
    let rerun = lab.run("writer", PASS, &import, true);
    assert!(
        rerun
            .stdout
            .contains("files=0 bytes_read=0 skipped=1 unchanged=4")
    );
    assert_eq!(lab.server.store().log_head().unwrap(), head);
    lab.run("writer", PASS, &["sync"], true);
    let ls = lab.run("writer", PASS, &["ls", "-l", "/photos/cafe\u{301}"], true);
    let rows: Vec<_> = ls
        .stdout
        .lines()
        .map(|l| l.split('\t').collect::<Vec<_>>())
        .collect();
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[0][..2], ["dir", "0"]);
    assert!(
        rows.iter()
            .all(|r| r.len() == 4 && r[2].parse::<u64>().unwrap() > 0)
    );
    assert!(
        rows.iter()
            .any(|r| r[0] == "file" && r[1] == "4194305" && r[3] == "เกิน")
    );
    assert_eq!(
        lab.run("writer", PASS, &["find", "ZE\u{301}"], true).stdout,
        "/photos/café/zéro\n"
    );
    assert_eq!(
        lab.run("writer", PASS, &["find", "พอดี"], true).stdout,
        "/photos/café/พอดี\n"
    );
    lab.setup("reader", "join", PASS, true);
    let remote = "/photos/café";
    lab.run("reader", PASS, &["pin", remote], true);
    assert!(
        lab.run("reader", PASS, &["pull"], true)
            .stdout
            .contains("done=true")
    );
    let status = lab.run("reader", PASS, &["status"], true).stdout;
    let stats: HashMap<_, _> = status.lines().map(|l| l.split_once('=').unwrap()).collect();
    // A bare origin is accepted at setup; status shows the actual API base.
    assert_eq!(stats["server"], format!("{}/v1", lab.server.url()));
    assert_eq!(stats["head_seq"], head.to_string());
    assert_eq!(
        (stats["files"], stats["directories"], stats["cache_bytes"]),
        ("4", "3", "0")
    );
    assert!(stats["pinned_bytes"].parse::<usize>().unwrap() > CHUNK * 3);
    assert!(stats["index_bytes"].parse::<usize>().unwrap() > 0);
    let before = lab.server.store().call_count(CallKind::GetBlob);
    let restored = lab.path("restored");
    lab.run("reader", PASS, &["get", remote, arg(&restored)], true);
    assert_eq!(lab.server.store().call_count(CallKind::GetBlob), before);
    for (raw, nfc) in [
        ("ก่อน", "ก่อน"),
        ("พอดี", "พอดี"),
        ("เกิน", "เกิน"),
        ("ze\u{301}ro", "zéro"),
    ] {
        assert_eq!(hash(&restored.join(nfc)), hash(&folder.join(raw)));
    }
    assert!(restored.join("โฟลเดอร์ว่าง").is_dir());
    let used = restored.join("พอดี");
    fs::write(&used, b"existing data").unwrap();
    assert!(
        lab.run(
            "reader",
            PASS,
            &["get", "/photos/café/พอดี", arg(&used)],
            false
        )
        .stderr
        .contains("overwrite")
    );
    assert_eq!(fs::read(&used).unwrap(), b"existing data");
    let file = lab.path("one.bin");
    lab.run(
        "reader",
        PASS,
        &["get", "/photos/café/เกิน", arg(&file)],
        true,
    );
    assert_eq!(hash(&file), hash(&folder.join("เกิน")));
    lab.run("reader", PASS, &["unpin", remote], true);
    let status = lab.run("reader", PASS, &["status"], true).stdout;
    assert!(status.contains("\npinned_bytes=0\n"));
    assert!(!status.contains("\ncache_bytes=0\n"));
    private_tree(&lab.path("writer"), &key);
    private_tree(&lab.path("reader"), &key);
}

#[test]
fn restore_changed_versions_under_display_names_without_following_links() {
    let lab = Lab::new();
    lab.init();
    let src = lab.path("src");
    fs::create_dir_all(src.join("dir")).unwrap();
    let file = src.join("dir/photo");
    let args = ["import", arg(&src), "--no-thumbs"];
    for bytes in ["one", "second version"] {
        fs::write(&file, bytes).unwrap();
        lab.run("writer", PASS, &args, true);
    }
    lab.run("writer", PASS, &["sync"], true);
    assert_eq!(
        lab.run("writer", PASS, &["ls", "/dir"], true).stdout,
        "photo\nphoto (2)\n"
    );
    let dest = lab.path("out");
    let outside = lab.path("outside");
    fs::create_dir(&dest).unwrap();
    fs::create_dir(&outside).unwrap();
    symlink(&outside, dest.join("dir")).unwrap();
    let get = ["get", "/", arg(&dest)];
    lab.run("writer", PASS, &get, false);
    assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
    fs::remove_file(dest.join("dir")).unwrap();
    lab.run("writer", PASS, &get, false); // Even an empty destination may not exist.
    fs::remove_dir(&dest).unwrap();
    lab.run("writer", PASS, &get, true);
    assert_eq!(fs::read(dest.join("dir/photo")).unwrap(), b"one");
    assert_eq!(
        fs::read(dest.join("dir/photo (2)")).unwrap(),
        b"second version"
    );
}

#[test]
fn authentication_and_state_boundaries() {
    let lab = Lab::new();
    lab.init();
    let h = lab.server.store().get_vault().unwrap();
    let existing = lab.setup("fresh", "init", PASS, false);
    assert!(existing.stderr.contains("already initialized"));
    assert!(!existing.stdout.contains("recovery"));
    assert_eq!(h, lab.server.store().get_vault().unwrap());
    assert!(
        lab.setup("fresh", "join", WRONG, false)
            .stderr
            .contains("wrong password")
    );
    assert!(
        lab.run("fresh", PASS, &["ls"], false)
            .stderr
            .contains("not configured")
    );
    lab.setup("fresh", "join", PASS, true);
    let mut change = lab.cmd("writer", PASS, &["passwd"]);
    checked(
        change.env("SSYNC_NEW_PASSWORD", NEW).output().unwrap(),
        true,
    );
    assert_ne!(h, lab.server.store().get_vault().unwrap());
    assert!(
        lab.setup("old", "join", PASS, false)
            .stderr
            .contains("wrong password")
    );
    assert!(
        lab.run("writer", PASS, &["ls"], false)
            .stderr
            .contains("wrong password")
    );
    lab.setup("old", "join", NEW, true);
    lab.run("writer", NEW, &["ls"], true);
    // CLIENT_API.md section 4: the server address is encrypted with the vault key, so a device
    // that has not synced since the change still opens with the old password, and its sync
    // replaces the cached header. Afterwards only the new password works there too.
    assert!(
        lab.run("fresh", NEW, &["ls"], false)
            .stderr
            .contains("wrong password")
    );
    lab.run("fresh", PASS, &["sync"], true);
    lab.run("fresh", NEW, &["ls"], true);
    assert!(
        lab.run("fresh", PASS, &["ls"], false)
            .stderr
            .contains("wrong password")
    );
    let prefix = lab.path("loose");
    fs::create_dir(&prefix).unwrap();
    fs::set_permissions(&prefix, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        lab.setup("loose", "join", NEW, false)
            .stderr
            .contains("owner-only")
    );
    assert_eq!(fs::read_dir(&prefix).unwrap().count(), 0);
    symlink(lab.path("writer"), lab.path("alias")).unwrap();
    assert!(
        lab.run("alias", NEW, &["ls"], false)
            .stderr
            .contains("symlink")
    );
    lab.run("writer", NEW, &["import", arg(lab.root.path())], false);
    let out = lab
        .cmd(
            "bad-nonexistent",
            NEW,
            &["ls", "--state", arg(&lab.path("writer"))],
        )
        .output()
        .unwrap();
    checked(out, true);
}

#[test]
fn per_path_import_errors_and_safe_output() {
    let lab = Lab::new();
    lab.init();
    let src = lab.path("src");
    fs::create_dir(&src).unwrap();
    // Valid on disk, but NFC expands this composition exclusion beyond 255 bytes.
    let invalid = "0\u{344}".repeat(55);
    fs::write(src.join(invalid), b"invalid").unwrap();
    let tricky = format!("line\n{PASS}\t{TEST_TOKEN}.jpg");
    fs::write(src.join(&tricky), b"not actually an image").unwrap();
    symlink("nowhere", src.join("skip\nlink")).unwrap();
    let out = lab.run("writer", PASS, &["import", arg(&src)], false);
    assert!(out.stderr.contains("invalid name"));
    assert!(out.stderr.contains("skipped\tskip\\nlink\tsymlink"));
    assert!(
        out.stdout
            .contains("skipped=1 unchanged=0 failed=1 thumbnail_failures=1")
    );
    lab.run("writer", PASS, &["sync"], true);
    assert_eq!(
        lab.run("writer", PASS, &["ls"], true).stdout,
        "line\\n[redacted]\\t[redacted].jpg\n"
    );
    assert_eq!(
        lab.run("writer", PASS, &["find", ".jpg"], true)
            .stdout
            .lines()
            .count(),
        1
    );
    let plain = lab.path("plain");
    lab.run("writer", PASS, &["get", "/", arg(&plain)], true);
    assert_eq!(
        fs::read(plain.join(tricky)).unwrap(),
        b"not actually an image"
    );
}

#[test]
fn get_tree_restores_later_files_after_a_repeated_display_name() {
    // FORMAT 5.2: `a.jpg`, a literal `a.jpg (2)` and a second `a.jpg` show as
    // `a.jpg`, `a.jpg (2)`, `a.jpg (2)`. On a case-insensitive disk `A.jpg` and
    // `a.jpg` also meet. Neither may stop the rest of the folder from restoring.
    let lab = Lab::new();
    lab.init();
    let src = lab.path("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("a.jpg"), b"first").unwrap();
    fs::write(src.join("a.jpg (2)"), b"literal").unwrap();
    fs::write(src.join("zz-last"), b"after the collision").unwrap();
    let args = ["import", arg(&src), "--to", "/album", "--no-thumbs"];
    lab.run("writer", PASS, &args, true);
    fs::write(src.join("a.jpg"), b"second version").unwrap();
    lab.run("writer", PASS, &args, true);
    lab.run("writer", PASS, &["sync"], true);
    assert_eq!(
        lab.run("writer", PASS, &["ls", "/album"], true).stdout,
        "a.jpg\na.jpg (2)\na.jpg (2)\nzz-last\n"
    );
    let dst = lab.path("restore");
    let out = lab
        .cmd("writer", PASS, &["get", "/album", arg(&dst)])
        .output()
        .unwrap();
    assert_eq!(
        fs::read(dst.join("zz-last")).ok().as_deref(),
        Some(b"after the collision".as_slice()),
        "tree restore stopped at the repeated display name: status={} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let out = checked(out, true);
    assert!(out.stdout.contains("renamed\ta.jpg (2)\ta.jpg (2) ["));
    let mut restored: Vec<_> = fs::read_dir(&dst)
        .unwrap()
        .map(|p| fs::read(p.unwrap().path()).unwrap())
        .collect();
    restored.sort();
    assert_eq!(
        restored,
        [
            b"after the collision".as_slice(),
            b"first",
            b"literal",
            b"second version"
        ]
    );
}

#[test]
fn a_taken_id_suffix_is_a_local_failure_and_restore_continues() {
    use ssync_format::{
        FileKey, LogRecord, NodeKind, Op, PutNode, ROOT_ID, random_id, record::FileInfo,
        seal_record,
    };
    let lab = Lab::new();
    lab.init();
    let h = lab.header();
    let key = h.open_with_password(PASS).unwrap().log_key();
    let names = [
        (1, "a", false),
        (2, "a", false),
        (3, "a (2)", false),
        // Directories precede files. Neither possible alternate is available.
        (4, "a (2) [02020202]", true),
        (5, "a (2) [03030303]", true),
        (6, "zz", false),
    ];
    let ops = names
        .into_iter()
        .map(|(id, name, dir)| {
            Op::put(PutNode {
                id: vec![id; 16],
                parent_id: ROOT_ID.to_vec(),
                name: name.into(),
                kind: if dir { NodeKind::Dir } else { NodeKind::File } as i32,
                file: (!dir).then(|| FileInfo {
                    format_version: 0,
                    key_slots: Vec::new(),
                    chunk_key_slots: Vec::new(),
                    size: 0,
                    content_hash: blake3::hash(b"").as_bytes().to_vec(),
                    file_key: FileKey::generate().unwrap().as_bytes().to_vec(),
                    chunk_size: CHUNK as u32,
                    chunk_ids: vec![],
                    thumb: None,
                    media: None,
                 chunk_lengths: Vec::new() }),
                ..Default::default()
            })
        })
        .collect();
    let id = random_id().unwrap();
    let payload = seal_record(
        &key,
        h.vault_id(),
        &id,
        &LogRecord {
            device_id: vec![1; 16],
            device_counter: 1,
            ops,
            ..Default::default()
        },
    )
    .unwrap();
    lab.server.store().append_log(&id, &payload, None).unwrap();
    lab.run("writer", PASS, &["sync"], true);
    let dest = lab.path("tree");
    let out = lab.run("writer", PASS, &["get", "/", arg(&dest)], false);
    assert!(out.stderr.contains("failed\ta (2)\t"));
    assert!(dest.join("a (2) [02020202]").is_dir() && dest.join("a (2) [03030303]").is_dir());
    assert!(dest.join("a (2)").is_file() && dest.join("zz").is_file());
    assert_eq!(fs::read_dir(dest).unwrap().count(), 5);
}

#[test]
fn interrupted_folder_get_keeps_all_plaintext_inside_the_requested_tree() {
    let lab = Lab::traced();
    lab.init();
    let src = lab.path("photos");
    fs::create_dir(&src).unwrap();
    let marker = b"private photo restore marker";
    let mut file = File::create(src.join("photo.bin")).unwrap();
    file.write_all(marker).unwrap();
    file.set_len(CHUNK as u64 + 1).unwrap();
    drop(file);
    lab.run("writer", PASS, &["import", arg(&src), "--no-thumbs"], true);
    lab.setup("reader", "join", PASS, true);
    let parent = lab.path("exports");
    fs::create_dir(&parent).unwrap();
    let dest = parent.join("album");
    // The sequential export has written chunk zero and is waiting for chunk one.
    let gate = lab.gate("GET", 2);
    let scratch = lab.path("system-temp-for-get");
    fs::create_dir(&scratch).unwrap();
    let mut child = lab
        .cmd("reader", PASS, &["get", "/", arg(&dest)])
        .env("TMPDIR", &scratch)
        .env("TEMP", &scratch)
        .env("TMP", &scratch)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    gate.wait(&mut child);
    child.kill().unwrap();
    gate.release();
    child.wait().unwrap();
    // The staging name, not the final name, is the interrupted export.
    assert!(!dest.exists());
    let partial = parent.join("album.ssync-part");
    assert!(partial.is_dir());
    let refused = lab.run("reader", PASS, &["get", "/", arg(&dest)], false);
    assert!(refused.stderr.contains("album.ssync-part"));
    fs::remove_dir_all(&partial).unwrap();
    let mut stack = vec![parent.clone(), scratch];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                let bytes = fs::read(&p).unwrap();
                assert!(
                    !bytes.windows(marker.len()).any(|w| w == marker),
                    "{} plaintext bytes remain at {} outside album",
                    bytes.len(),
                    p.strip_prefix(lab.root.path()).unwrap().display()
                );
            }
        }
    }
}

#[test]
fn a_generated_unacknowledged_thumbnail_cannot_vanish_from_a_resumed_file() {
    use std::process::Command;
    if Command::new("ffmpeg").arg("-version").output().is_err() {
        return; // Optional system integration.
    }
    let lab = Lab::traced();
    lab.init();
    let src = lab.path("src");
    fs::create_dir(&src).unwrap();
    // PPM is decoded by the external previewer, not the builtin JPEG/PNG/etc path.
    fs::write(src.join("red.ppm"), b"P6\n1 1\n255\n\xff\x00\x00").unwrap();
    let args = ["import", arg(&src), "--jobs", "1"];
    let gate = lab.gate("PUT", 2);
    let mut child = lab.cmd("writer", PASS, &args).spawn().unwrap();
    gate.wait(&mut child);
    child.kill().unwrap();
    gate.release();
    child.wait().unwrap();
    let thumb: [u8; 32] = lab
        .keyed("writer/writer.db")
        .query_row("SELECT blob FROM chunks WHERE idx=-1", [], |r| r.get(0))
        .unwrap();
    lab.server.store().remove_blob(&thumb);
    assert_eq!(lab.server.store().log_head().unwrap(), 0);
    // Same bytes, stamp, import options. The external tool is no longer installed.
    let no_tools = lab.path("empty-path");
    fs::create_dir(&no_tools).unwrap();
    let result = lab
        .cmd("writer", PASS, &args)
        .env("PATH", no_tools)
        .output()
        .unwrap();
    assert!(
        !result.status.success() && lab.server.store().log_head().unwrap() == 0,
        "committed the file without its staged thumbnail: {}",
        String::from_utf8_lossy(&result.stdout)
    );
}

#[test]
fn restore_uses_destination_case_rules_not_a_map_of_display_names() {
    let lab = Lab::new();
    lab.init();
    let probe = lab.path("case-probe");
    fs::write(&probe, b"x").unwrap();
    let folded = lab.path("CASE-PROBE").exists();
    for (dir, name) in [("one", "Photo.jpg"), ("two", "photo.jpg")] {
        let src = lab.path(dir);
        fs::create_dir(&src).unwrap();
        fs::write(src.join(name), name).unwrap();
        lab.run("writer", PASS, &["import", arg(&src), "--no-thumbs"], true);
    }
    lab.run("writer", PASS, &["sync"], true);
    let dest = lab.path("restored");
    let out = lab.run("writer", PASS, &["get", "/", arg(&dest)], true);
    assert_eq!(
        out.stdout
            .lines()
            .filter(|s| s.starts_with("renamed\t"))
            .count(),
        usize::from(folded)
    );
    let mut contents: Vec<_> = fs::read_dir(dest)
        .unwrap()
        .map(|p| fs::read_to_string(p.unwrap().path()).unwrap())
        .collect();
    contents.sort();
    assert_eq!(contents, ["Photo.jpg", "photo.jpg"]);
}

#[test]
fn get_restores_a_deep_but_representable_file_on_the_same_filesystem() {
    use rustix::fs::{Mode, OFlags, mkdirat, openat};
    let lab = Lab::new();
    lab.init();
    let src = lab.path("photos");
    fs::create_dir(&src).unwrap();
    let component = "x".repeat(220);
    let mut leaf = File::open(&src).unwrap();
    for _ in 0..20 {
        mkdirat(&leaf, component.as_str(), Mode::RWXU).unwrap();
        leaf = openat(
            &leaf,
            component.as_str(),
            OFlags::DIRECTORY | OFlags::RDONLY,
            Mode::empty(),
        )
        .unwrap()
        .into();
    }
    let mut file = File::from(
        openat(
            &leaf,
            "p",
            OFlags::CREATE | OFlags::WRONLY | OFlags::EXCL,
            Mode::RUSR | Mode::WUSR,
        )
        .unwrap(),
    );
    file.write_all(b"photo").unwrap();
    drop(file);
    lab.run("writer", PASS, &["import", arg(&src), "--no-thumbs"], true);
    lab.run("writer", PASS, &["sync"], true);
    let dst = lab.path("out");
    let restored = lab
        .cmd("writer", PASS, &["get", "/", arg(&dst)])
        .output()
        .unwrap();
    assert!(
        restored.status.success(),
        "get failed on the same filesystem that held the source: {}",
        String::from_utf8_lossy(&restored.stderr)
            .lines()
            .next()
            .unwrap_or("")
            .rsplit('\t')
            .next()
            .unwrap_or("")
    );
    let mut dir = File::open(dst).unwrap();
    for _ in 0..20 {
        dir = openat(
            &dir,
            component.as_str(),
            OFlags::DIRECTORY | OFlags::RDONLY,
            Mode::empty(),
        )
        .unwrap()
        .into();
    }
    let mut bytes = vec![];
    File::from(openat(dir, "p", OFlags::RDONLY, Mode::empty()).unwrap())
        .read_to_end(&mut bytes)
        .unwrap();
    assert_eq!(bytes, b"photo");
}

#[test]
fn get_accepts_a_destination_below_a_long_existing_path() {
    use rustix::fs::{Mode, OFlags, mkdirat, openat};
    let lab = Lab::new();
    lab.init();
    let src = lab.path("photos");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("photo"), b"original").unwrap();
    lab.run("writer", PASS, &["import", arg(&src), "--no-thumbs"], true);
    lab.run("writer", PASS, &["sync"], true);

    let component = "d".repeat(220);
    let mut dest = lab.path("restore");
    fs::create_dir(&dest).unwrap();
    let mut parent = File::open(&dest).unwrap();
    for _ in 0..20 {
        mkdirat(&parent, component.as_str(), Mode::RWXU).unwrap();
        parent = File::from(
            openat(
                &parent,
                component.as_str(),
                OFlags::DIRECTORY | OFlags::RDONLY,
                Mode::empty(),
            )
            .unwrap(),
        );
        dest.push(&component);
    }
    dest.push("out");
    lab.run("writer", PASS, &["get", "/photo", arg(&dest)], true);
    let mut bytes = Vec::new();
    File::from(openat(parent, "out", OFlags::RDONLY, Mode::empty()).unwrap())
        .read_to_end(&mut bytes)
        .unwrap();
    assert_eq!(bytes, b"original");
}

#[test]
fn get_tree_allows_a_representable_long_display_suffix() {
    let lab = Lab::new();
    let name = "ก".repeat(85);
    let suffix = format!("{name} (2)");
    let probe = lab.path(&suffix);
    match File::create(&probe) {
        Ok(f) => drop(f),
        Err(e) if e.raw_os_error() == Some(rustix::io::Errno::NAMETOOLONG.raw_os_error()) => return,
        Err(e) => panic!("probe: {e}"),
    }
    fs::remove_file(probe).unwrap();
    lab.init();
    let src = lab.path("src");
    fs::create_dir(&src).unwrap();
    for bytes in [b"a".as_slice(), b"bc"] {
        fs::write(src.join(&name), bytes).unwrap();
        lab.run(
            "writer",
            PASS,
            &["import", arg(&src), "--to", "/album", "--no-thumbs"],
            true,
        );
    }
    lab.run("writer", PASS, &["sync"], true);
    let dst = lab.path("restore");
    lab.run("writer", PASS, &["get", "/album", arg(&dst)], true);
    assert_eq!(fs::read(dst.join(suffix)).unwrap(), b"bc");
}

#[test]
fn unrepresentable_display_name_does_not_stop_restore_of_later_siblings() {
    let lab = Lab::new();
    let name = "m".repeat(255);
    let bad = format!("{name} (2)");
    // Check the destination, not an assumption about what a particular volume holds.
    match File::create(lab.path(&bad)) {
        Ok(_) => return,
        Err(e) => assert_eq!(
            e.raw_os_error(),
            Some(rustix::io::Errno::NAMETOOLONG.raw_os_error())
        ),
    }
    lab.init();
    let src = lab.path("src");
    fs::create_dir(&src).unwrap();
    let import = || lab.run("writer", PASS, &["import", arg(&src), "--no-thumbs"], true);
    fs::write(src.join(&name), b"first").unwrap();
    import();
    fs::write(src.join(&name), b"second version").unwrap();
    pattern(&src.join("z"), CHUNK + 1, 7);
    import();
    lab.run("writer", PASS, &["sync"], true);
    let dst = lab.path("out");
    let result = lab.run("writer", PASS, &["get", "/", arg(&dst)], false);
    assert!(result.stderr.contains(&format!("failed\t{bad}\t")));
    assert_eq!(fs::read(dst.join(name)).unwrap(), b"first");
    assert_eq!(hash(&dst.join("z")), hash(&src.join("z")));
    let status = lab.run("writer", PASS, &["status"], true).stdout;
    let cache = status
        .lines()
        .find(|l| l.starts_with("cache_bytes="))
        .unwrap();
    eprintln!(
        "restored {} plaintext bytes from a cold index; {cache}",
        CHUNK + 1 + 5
    );
}

#[cfg(target_os = "macos")]
#[test]
fn restore_never_publishes_an_unremovable_partial_child() {
    let lab = Lab::new();
    lab.init();
    let src = lab.path("src");
    fs::create_dir(&src).unwrap();
    pattern(&src.join("bad"), CHUNK + 1, 37);
    fs::write(src.join("good"), b"ok").unwrap();
    lab.run("writer", PASS, &["import", arg(&src), "--no-thumbs"], true);
    lab.run("writer", PASS, &["sync"], true);
    let store = lab.server.store();
    let log = store.read_log(0, 10, 8 << 20).unwrap();
    let entry = &log.entries[0];
    let h = lab.header();
    let key = h.open_with_password(PASS).unwrap().log_key();
    let record =
        ssync_format::open_record(&key, h.vault_id(), &entry.record_id, &entry.payload).unwrap();
    let last = record
        .ops
        .iter()
        .find_map(|op| match &op.kind {
            Some(Kind::Put(put)) if put.name == "bad" => put.file.as_ref()?.chunk_id(1),
            _ => None,
        })
        .unwrap();
    store.remove_blob(&last);
    let parent = lab.path("destination");
    fs::create_dir(&parent).unwrap();
    // An append-only destination: children may be created, but not unlinked. The
    // destination's parent still permits the staging directory's final rename.
    for acl in [
        "everyone deny delete_child,directory_inherit,only_inherit",
        "everyone deny delete,file_inherit,only_inherit",
    ] {
        assert!(
            Command::new("/bin/chmod")
                .args(["+a", acl])
                .arg(&parent)
                .status()
                .unwrap()
                .success()
        );
    }
    let dest = parent.join("restored");
    let out = lab.run("writer", PASS, &["get", "/", arg(&dest)], false);
    assert!(
        Command::new("/bin/chmod")
            .args(["-RN"])
            .arg(&parent)
            .status()
            .unwrap()
            .success()
    );
    assert!(out.stderr.contains("bad"), "{}", out.stderr);
    assert!(
        !dest.join("bad").exists(),
        "published a {}-byte partial file as restored/bad; expected {} verified bytes or no file. stderr: {}",
        fs::metadata(dest.join("bad")).unwrap().len(),
        CHUNK + 1,
        out.stderr
    );
    assert!(!dest.exists());
    assert!(out.stderr.contains("restored.ssync-part"), "{}", out.stderr);
    assert_eq!(
        fs::read(parent.join("restored.ssync-part/good")).unwrap(),
        b"ok"
    );
}

#[test]
fn pending_blob_probes_cannot_move_the_source_check_before_the_commit() {
    let lab = Lab::traced();
    lab.init();
    let src = lab.path("source");
    fs::create_dir(&src).unwrap();
    let file = src.join("photo");
    fs::write(&file, b"old").unwrap();
    let args = ["import", arg(&src), "--no-thumbs"];
    // Stop only the append. Its bytes and proposed receipts are durable locally.
    let gate = lab.gate("PUT", 1);
    let mut first = lab
        .cmd("writer", PASS, &args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    gate.wait(&mut first);
    lab.server
        .store()
        .fail_after(0, 1, ssync_net::RemoteError::InsufficientStorage);
    gate.release();
    checked(first.wait_with_output().unwrap(), false);
    assert_eq!(lab.server.store().log_head().unwrap(), 0);
    let gate = lab.gate("HEAD", 1);
    let mut resumed = lab
        .cmd("writer", PASS, &args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    gate.wait(&mut resumed);
    // Atomically save the edited photo while the recovery presence query is in flight.
    fs::write(src.join("next"), b"new").unwrap();
    fs::rename(src.join("next"), &file).unwrap();
    gate.release();
    let result = resumed.wait_with_output().unwrap();
    if !result.status.success() {
        lab.run("writer", PASS, &args, true);
    }
    lab.run("writer", PASS, &["sync"], true);
    let names = lab.run("writer", PASS, &["ls", "/"], true).stdout;
    let dest = lab.path("restore");
    lab.run("writer", PASS, &["get", "/photo", arg(&dest)], true);
    assert_eq!(
        (names, fs::read(dest).unwrap()),
        ("photo\n".into(), b"new".to_vec()),
        "the prior record was unaccepted; source changed before POST: {}",
        String::from_utf8_lossy(&result.stdout)
    );
}

#[test]
fn disappearing_scanned_folder_does_not_publish_or_stop_healthy_siblings() {
    let lab = Lab::traced();
    lab.init();
    let src = lab.path("src");
    fs::create_dir_all(src.join("gone")).unwrap();
    fs::write(src.join("good"), b"hello").unwrap();
    let gate = lab.trace.as_ref().unwrap().gate("GET", "/v1/log", 1);
    let mut child = lab
        .cmd("writer", PASS, &["import", arg(&src)])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    gate.wait(&mut child);
    fs::remove_dir(src.join("gone")).unwrap();
    gate.release();
    let out = checked(child.wait_with_output().unwrap(), false);
    assert!(out.stderr.contains("gone"));
    assert!(out.stdout.contains("source_files_confirmed=1"));
    lab.run("writer", PASS, &["sync"], true);
    assert_eq!(lab.run("writer", PASS, &["ls"], true).stdout, "good\n");
}

#[test]
fn ack_of_a_superseded_version_is_not_confirmation_of_this_original() {
    let lab = Lab::traced();
    lab.init();
    let src = lab.path("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("photo"), b"old").unwrap();
    let gate = lab.trace.as_ref().unwrap().gate("POST", "/v1/log", 1);
    let mut child = lab
        .cmd("writer", PASS, &["import", arg(&src), "--no-thumbs"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    gate.wait(&mut child);
    fs::write(src.join("next"), b"new").unwrap();
    fs::rename(src.join("next"), src.join("photo")).unwrap();
    gate.release();
    let result = checked(child.wait_with_output().unwrap(), false);
    assert!(result.stdout.contains("files_acked=1 bytes=3 thumbnails=0 source_files_confirmed=0 all_source_paths_confirmed=false"),"{}",result.stdout);
}

#[test]
fn unusable_append_reply_is_not_retried_after_the_source_check() {
    let lab = Lab::traced();
    lab.init();
    let src = lab.path("source");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("photo"), b"old").unwrap();
    let args = ["import", arg(&src), "--no-thumbs"];
    let trace = lab.trace.as_ref().unwrap();
    let gate = trace.gate("POST", "/v1/log", 1);
    let mut child = lab
        .cmd("writer", PASS, &args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    gate.wait(&mut child);
    fs::write(src.join("photo"), b"new").unwrap();
    gate.lose_ack();
    checked(child.wait_with_output().unwrap(), false);
    assert_eq!(
        trace
            .drain()
            .into_iter()
            .filter(|(m, p)| m == "POST" && p == "/v1/log")
            .count(),
        1
    );
    lab.run("writer", PASS, &args, true);
}

#[test]
fn competing_cli_creators_of_the_same_destination_converge_on_one_folder() {
    let lab = Lab::traced();
    lab.init();
    lab.setup("second", "join", PASS, true);
    let a = lab.path("a-tree");
    let b = lab.path("b-tree");
    for (dir, name) in [(&a, "one"), (&b, "two")] {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join(name), name).unwrap();
    }
    let to_a = ["import", arg(&a), "--to", "/albums/shared", "--no-thumbs"];
    let to_b = ["import", arg(&b), "--to", "/albums/shared", "--no-thumbs"];
    // B has read the empty log but has not yet planned/sent its directory puts.
    let gate = lab.trace.as_ref().unwrap().gate("GET", "/v1/log", 1);
    let mut losing = lab
        .cmd("second", PASS, &to_b)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    gate.wait(&mut losing);
    lab.run("writer", PASS, &to_a, true);
    gate.release();
    let first = losing.wait_with_output().unwrap();
    if !first.status.success() {
        let retry = lab.run("second", PASS, &to_b, true);
        assert!(retry.stdout.contains("directories=0 "), "{}", retry.stdout);
    }
    lab.run("second", PASS, &["sync"], true);
    for (path, expected) in [
        ("/", "albums\n"),
        ("/albums", "shared\n"),
        ("/albums/shared", "one\ntwo\n"),
    ] {
        assert_eq!(
            lab.run("second", PASS, &["ls", path], true).stdout,
            expected
        );
    }
    let dest = lab.path("restored");
    lab.run("second", PASS, &["get", "/albums/shared", arg(&dest)], true);
    for name in ["one", "two"] {
        assert_eq!(fs::read(dest.join(name)).unwrap(), name.as_bytes());
    }
}

#[test]
fn init_binds_local_state_to_the_recovery_key_it_prints() {
    let lab = Lab::traced();
    let trace = lab.trace.as_ref().unwrap();
    let gate = trace.gate("PUT", "/v1/vault", 1);
    let mut child = lab
        .cmd(
            "writer",
            PASS,
            &[
                "init",
                "--server",
                &trace.url,
                "--token-file",
                arg(&lab.token),
            ],
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    gate.wait(&mut child);
    // Restore a different genuine vault between successful create and local setup.
    let store = lab.server.store();
    let created = store.get_vault().unwrap().unwrap();
    let other = VaultHeader::create(PASS).unwrap().0.to_json().unwrap();
    store.replace_vault(&other, &created.etag).unwrap();
    gate.release();
    let out = child.wait_with_output().unwrap();
    if out.status.success() {
        assert_ne!(
            fs::read(lab.path("writer/header")).unwrap(),
            other,
            "init succeeded but configured the vault whose recovery key it did not print"
        );
    }
    let out = checked(out, false);
    assert!(out.stderr.contains("vault just created"));
    let rk = ssync_format::RecoveryKey::parse(out.stdout.lines().last().unwrap()).unwrap();
    VaultHeader::from_json(&created.bytes)
        .unwrap()
        .open_with_recovery_key(&rk)
        .unwrap();
    assert!(!lab.path("writer/store.db").exists());
    assert!(!lab.path("writer/header").exists());
    lab.setup("writer", "join", PASS, true);
}

#[test]
fn readable_other_vault_is_not_an_unconfirmed_vault_that_join_will_identify() {
    let lab = Lab::traced();
    let trace = lab.trace.as_ref().unwrap();
    let gate = trace.gate("PUT", "/v1/vault", 1);
    let mut child = lab
        .cmd(
            "writer",
            PASS,
            &[
                "init",
                "--server",
                &trace.url,
                "--token-file",
                arg(&lab.token),
            ],
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    gate.wait(&mut child);
    let created = lab.header();
    let store = lab.server.store();
    let other = VaultHeader::create(PASS).unwrap().0;
    store
        .replace_vault(
            &other.to_json().unwrap(),
            &store.get_vault().unwrap().unwrap().etag,
        )
        .unwrap();
    gate.lose_ack(); // Readback works but it serves a different genuine vault.
    let out = checked(child.wait_with_output().unwrap(), false);
    assert!(!lab.path("writer/store.db").exists());
    let key = ssync_format::RecoveryKey::parse(out.stdout.lines().last().unwrap()).unwrap();
    created.open_with_recovery_key(&key).unwrap();
    assert!(other.open_with_recovery_key(&key).is_err());
    let joined = lab.setup("writer", "join", PASS, true);
    let id = |h: &VaultHeader| {
        h.vault_id()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    assert!(out.stdout.contains(&id(&created)));
    assert!(out.stderr.contains(&id(&other)) && out.stderr.contains("not for"));
    assert!(joined.stdout.contains(&id(&other)));
    assert!(
        lab.run("writer", PASS, &["status"], true)
            .stdout
            .contains(&id(&other))
    );
    assert!(
        !out.stdout
            .contains("key of the vault if join later accepts"),
        "join accepted the password but the served header provably rejects the printed key; status={}",
        out.stderr.trim()
    );
}

#[test]
fn init_keeps_the_only_recovery_key_on_an_unconfirmed_create() {
    let mut lab = Lab::traced();
    let trace = lab.trace.as_ref().unwrap();
    let gate = trace.gate("PUT", "/v1/vault", 1);
    let mut child = lab
        .cmd(
            "writer",
            PASS,
            &[
                "init",
                "--server",
                &trace.url,
                "--token-file",
                arg(&lab.token),
            ],
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    gate.wait(&mut child);
    let created = lab.header();
    // Lose the successful 201 AND the route to the server for readback. There
    // is now a genuine durable vault which a later 'init' cannot create again.
    drop(lab.trace.take());
    gate.release();
    let out = checked(child.wait_with_output().unwrap(), false);
    assert!(!lab.path("writer/header").exists());
    assert!(!lab.path("writer/store.db").exists());
    assert!(out.stdout.to_ascii_lowercase().contains("unconfirmed"));
    assert!(
        out.stdout.contains(
            &created
                .vault_id()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        )
    );
    assert!(out.stdout.contains("no other"));
    let keys: Vec<_> = out
        .stdout
        .lines()
        .filter(|s| ssync_format::RecoveryKey::parse(s).is_ok())
        .collect();
    assert_eq!(keys.len(), 1);
    assert_eq!(out.stdout.matches(keys[0]).count(), 1);
    assert!(!out.stderr.contains(keys[0]));
    let saved_key_works = out
        .stdout
        .lines()
        .filter_map(|s| ssync_format::RecoveryKey::parse(s).ok())
        .any(|key| created.open_with_recovery_key(&key).is_ok());
    assert!(
        saved_key_works,
        "no recovery key for the durably created vault: stdout_len={} stderr={}",
        out.stdout.len(),
        out.stderr
    );
    let retry = lab.setup("writer", "init", PASS, false);
    assert!(retry.stdout.is_empty());
    lab.setup("writer", "join", PASS, true);
}

#[test]
fn rotate_recovery_key_replaces_recovery_wrap_and_keeps_unconfirmed_key() {
    let mut lab = Lab::traced();
    let rk1 = ssync_format::RecoveryKey::parse(&lab.init()).unwrap();

    let rot = lab.run("writer", PASS, &["rotate-recovery-key"], true);
    let rk2 = rot
        .stdout
        .lines()
        .find_map(|s| ssync_format::RecoveryKey::parse(s).ok())
        .unwrap();
    let h = lab.header();
    assert!(h.open_with_recovery_key(&rk1).is_err());
    h.open_with_recovery_key(&rk2).unwrap();
    h.open_with_password(PASS).unwrap();

    // Unconfirmed rotation (PUT succeeds on server, reply + readback lost) still prints the sole new key.
    let trace = lab.trace.as_ref().unwrap();
    let gate = trace.gate("PUT", "/v1/vault", 1);
    let mut child = lab
        .cmd("writer", PASS, &["rotate-recovery-key"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    gate.wait(&mut child);
    let rotated_header = lab.header();
    drop(lab.trace.take());
    gate.release();
    let out = checked(child.wait_with_output().unwrap(), false);
    assert!(out.stdout.to_ascii_lowercase().contains("unconfirmed"));
    let rk3 = out
        .stdout
        .lines()
        .find_map(|s| ssync_format::RecoveryKey::parse(s).ok())
        .unwrap();
    assert!(rotated_header.open_with_recovery_key(&rk2).is_err());
    rotated_header.open_with_recovery_key(&rk3).unwrap();
}

#[test]
fn pull_reports_damaged_new_record_under_root_pin() {
    let lab = Lab::new();
    lab.init();
    lab.run("writer", PASS, &["pin", "/"], true);
    lab.server
        .store()
        .append_log(&[5; 16], b"damaged", None)
        .unwrap();
    let src = lab.path("new");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("later"), b"ok").unwrap();
    lab.run("writer", PASS, &["import", arg(&src), "--no-thumbs"], true);
    let out = lab.run("writer", PASS, &["pull"], false);
    assert!(out.stdout.contains("rejected_records=1"));
    assert!(out.stdout.contains("failed_files=0 done=true"));
    assert!(
        lab.run("writer", PASS, &["status"], true)
            .stdout
            .lines()
            .any(|s| s
                .strip_prefix("pinned_bytes=")
                .is_some_and(|b| b.parse::<u64>().unwrap() > 0))
    );
}

#[test]
fn unconfigured_join_cannot_ignore_an_existing_unsupported_writer_database() {
    let lab = Lab::new();
    lab.init();
    let src = lab.path("empty");
    fs::create_dir(&src).unwrap();
    lab.run("writer", PASS, &["import", arg(&src)], true);
    // Only the encrypted writer journal survived a local restore. This isn't a
    // clean first installation: assuming it is would ignore existing receipts.
    let dir = lab.path("partial");
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let db = lab.keyed("writer/writer.db");
    db.pragma_update(None, "user_version", 99).unwrap();
    drop(db);
    fs::copy(lab.path("writer/writer.db"), dir.join("writer.db")).unwrap();
    let s = lab.server.store();
    let before = (
        s.call_count(CallKind::GetVault),
        s.call_count(CallKind::ReadLog),
    );
    let output = lab
        .cmd(
            "partial",
            PASS,
            &[
                "join",
                "--server",
                lab.server.url(),
                "--token-file",
                arg(&lab.token),
            ],
        )
        .output()
        .unwrap();
    let after = (
        s.call_count(CallKind::GetVault),
        s.call_count(CallKind::ReadLog),
    );
    assert!(
        !output.status.success() && before == after,
        "join ignored old schema: status={} vault/log calls {:?} -> {:?}; stdout={}",
        output.status,
        before,
        after,
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn init_and_join_refuse_both_database_names_without_touching_them() {
    let lab = Lab::new();
    let dir = lab.path("partial");
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let store = lab.server.store();
    for file in ["store.db", "writer.db"] {
        let path = dir.join(file);
        fs::write(&path, b"keep these bytes").unwrap();
        for cmd in ["init", "join"] {
            let out = lab.setup("partial", cmd, PASS, false);
            assert!(out.stderr.contains(file));
            assert_eq!(fs::read(&path).unwrap(), b"keep these bytes");
            for op in [
                CallKind::Stats,
                CallKind::GetVault,
                CallKind::CreateVault,
                CallKind::ReadLog,
            ] {
                assert_eq!(store.call_count(op), 0);
            }
        }
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn writer_schema_is_checked_before_contacting_the_server() {
    let lab = Lab::new();
    lab.init();
    let src = lab.path("photos");
    fs::create_dir(&src).unwrap();
    let args = ["import", arg(&src), "--no-thumbs"];
    lab.run("writer", PASS, &args, true);
    let db = lab.keyed("writer/writer.db");
    let store = lab.server.store();
    let calls = || {
        [
            CallKind::GetVault,
            CallKind::ReadLog,
            CallKind::AppendLog,
            CallKind::PutBlob,
        ]
        .map(|c| store.call_count(c))
    };
    let original: i32 = db
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert!(original > 0);
    let before = calls();
    db.pragma_update(None, "user_version", original + 1)
        .unwrap();
    assert!(
        lab.run("writer", PASS, &args, false)
            .stderr
            .contains("corrupt writer.db")
    );
    assert_eq!(calls(), before);
    db.pragma_update(None, "user_version", original).unwrap();
    db.execute_batch("ALTER TABLE receipts RENAME COLUMN root TO bogus")
        .unwrap();
    assert!(
        lab.run("writer", PASS, &args, false)
            .stderr
            .contains("corrupt writer.db")
    );
    assert_eq!(calls(), before);
}

#[test]
fn sync_rejects_altered_header_before_reading_log() {
    let lab = Lab::new();
    lab.init();
    let store = lab.server.store();
    let header = store.get_vault().unwrap().unwrap();
    let mut bytes = header.bytes.clone();
    let field = b"\"check\":\"";
    let i = bytes.windows(field.len()).position(|w| w == field).unwrap() + field.len();
    bytes[i] = if bytes[i] == b'0' { b'1' } else { b'0' };
    store.replace_vault(&bytes, &header.etag).unwrap();
    let reads = store.call_count(CallKind::ReadLog);
    lab.run("writer", PASS, &["sync"], false);
    assert_eq!(store.call_count(CallKind::ReadLog), reads);
    assert_eq!(fs::read(lab.path("writer/header")).unwrap(), header.bytes);
    lab.run("writer", PASS, &["ls"], true);
}

#[test]
fn pull_exits_nonzero_for_unfetchable_pin() {
    let lab = Lab::new();
    lab.init();
    // Pin root before the files arrive; pull must sync before enumerating the queue.
    lab.run("writer", PASS, &["pin", "/"], true);
    let src = lab.path("src");
    fs::create_dir(&src).unwrap();
    for n in ["a", "b"] {
        fs::write(src.join(n), n).unwrap();
    }
    lab.run("writer", PASS, &["import", arg(&src), "--no-thumbs"], true);
    let store = lab.server.store();
    let id = store.blob_ids()[0];
    let bytes = store.get_blob(&id).unwrap();
    store.remove_blob(&id);
    let out = lab.run("writer", PASS, &["pull"], false);
    assert!(out.stdout.contains("remaining_files=1 failed_files=1"));
    store.put_blob(&id, &bytes).unwrap();
    let ok = lab.run("writer", PASS, &["pull"], true);
    assert!(ok.stdout.contains("failed_files=0 done=true"));
}

#[test]
fn import_must_not_report_success_if_the_receipted_record_no_longer_authenticates() {
    let lab = Lab::new();
    lab.init();
    let src = lab.path("photos");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("only-photo"), b"original bytes").unwrap();
    let args = ["import", arg(&src), "--no-thumbs"];
    lab.run("writer", PASS, &args, true);
    // Model a disk read returning damaged record bytes after a receipt was saved.
    let store = lab.server.store();
    let e = store
        .read_log(0, 1, 1 << 20)
        .unwrap()
        .entries
        .pop()
        .unwrap();
    let mut damaged = e.payload;
    *damaged.last_mut().unwrap() ^= 1;
    store.store_log_payload_unchecked(e.seq, damaged).unwrap();
    let puts = store.call_count(CallKind::PutBlob);
    fs::write(src.join("unrelated"), b"keep importing").unwrap();
    let rerun = lab.run("writer", PASS, &args, false);
    assert!(rerun.stderr.contains("seq 1"));
    assert!(rerun.stderr.contains("failed\tonly-photo\tseq 1"));
    assert!(rerun.stdout.contains("files_acked=1"));
    assert_eq!(store.call_count(CallKind::PutBlob), puts + 1);
    let repaired = lab.run(
        "writer",
        PASS,
        &["import", arg(&src), "--repair", "--no-thumbs"],
        true,
    );
    assert!(repaired.stdout.contains("unchanged=1 failed=0"));
    assert!(repaired.stdout.contains("files_acked=1"));
    assert_eq!(store.call_count(CallKind::PutBlob), puts + 2);
    assert!(
        lab.run("writer", PASS, &args, true)
            .stdout
            .contains("unchanged=2 failed=0")
    );
}

#[test]
fn folder_repair_after_sigkill_imports_once_into_the_new_folder() {
    let lab = Lab::traced();
    lab.init();
    let src = lab.path("photos");
    fs::create_dir_all(src.join("album")).unwrap();
    for name in ["a", "b", "c"] {
        fs::write(src.join("album").join(name), name).unwrap();
    }
    let args = ["import", arg(&src), "--no-thumbs"];
    lab.run("writer", PASS, &args, true);
    let store = lab.server.store();
    store
        .store_log_payload_unchecked(1, b"only folder record damaged".to_vec())
        .unwrap();
    let puts = store.call_count(CallKind::PutBlob);
    let failed = lab.run("writer", PASS, &args, false);
    for path in ["album", "album/a", "album/b", "album/c"] {
        assert!(
            failed.stderr.contains(&format!("failed\t{path}\tseq 1:")),
            "{}",
            failed.stderr
        );
    }
    assert_eq!(store.call_count(CallKind::PutBlob), puts);
    assert_eq!(store.log_head().unwrap(), 2);
    lab.run("writer", PASS, &["sync"], false);
    assert_eq!(
        lab.run("writer", PASS, &["ls", "/"], true).stdout,
        "a\nb\nc\n"
    );
    let repair = ["import", arg(&src), "--repair", "--no-thumbs"];
    // Kill after the server has accepted the repair append but before its acknowledgement.
    let gate = lab.trace.as_ref().unwrap().gate("POST", "/v1/log", 2);
    let mut child = lab
        .cmd("writer", PASS, &repair)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    gate.wait(&mut child);
    child.kill().unwrap();
    gate.release();
    child.wait().unwrap();
    lab.run("writer", PASS, &repair, true);
    let head = store.log_head().unwrap();
    let puts = store.call_count(CallKind::PutBlob);
    assert!(
        lab.run("writer", PASS, &repair, true)
            .stdout
            .contains("unchanged=3")
    );
    assert_eq!(store.log_head().unwrap(), head);
    assert_eq!(store.call_count(CallKind::PutBlob), puts);
    lab.run("writer", PASS, &["sync"], true);
    assert_eq!(
        lab.run("writer", PASS, &["ls", "/album"], true).stdout,
        "a\nb\nc\n"
    );
    let out = lab.path("out");
    lab.run("writer", PASS, &["get", "/album", arg(&out)], true);
    for name in ["a", "b", "c"] {
        assert_eq!(fs::read(out.join(name)).unwrap(), name.as_bytes());
    }
}

#[test]
fn deep_verify_reports_authenticated_empty_thumbnail() {
    use chacha20poly1305::{
        KeyInit, XChaCha20Poly1305,
        aead::{Aead, Payload},
    };
    use ssync_format::{
        FileKey, LogRecord, NodeKind, Op, PutNode, ROOT_ID, blob_id, random_id,
        record::{FileInfo, Thumb},
    };
    let lab = Lab::new();
    lab.init();
    let store = lab.server.store();
    let fk = FileKey::generate().unwrap();
    let mut blob = vec![1];
    let nonce = [0x39; 24];
    blob.extend(nonce);
    blob.extend(
        XChaCha20Poly1305::new(fk.as_bytes().into())
            .encrypt(
                (&nonce).into(),
                Payload {
                    msg: b"",
                    aad: b"sSync v1 thumb",
                },
            )
            .unwrap(),
    );
    let id = blob_id(&blob);
    store.put_blob(&id, &blob).unwrap();
    let op = Op::put(PutNode {
        id: random_id().unwrap().to_vec(),
        parent_id: ROOT_ID.to_vec(),
        name: "bad-thumb".into(),
        kind: NodeKind::File as i32,
        file: Some(FileInfo {
            format_version: 0,
            key_slots: Vec::new(),
            chunk_key_slots: Vec::new(),
            size: 0,
            content_hash: blake3::hash(b"").as_bytes().to_vec(),
            file_key: fk.as_bytes().to_vec(),
            chunk_size: CHUNK as u32,
            thumb: Some(Thumb {
                blob_id: id.to_vec(),
                width: 1,
                height: 1,
            }),
            chunk_ids: vec![],
            media: None,
         chunk_lengths: Vec::new() }),
        ..Default::default()
    });
    let h = lab.header();
    let rid = random_id().unwrap();
    let bytes = ssync_format::seal_record(
        &h.open_with_password(PASS).unwrap().log_key(),
        h.vault_id(),
        &rid,
        &LogRecord {
            device_id: random_id().unwrap().to_vec(),
            device_counter: 1,
            ops: vec![op],
            ..Default::default()
        },
    )
    .unwrap();
    store.append_log(&rid, &bytes, None).unwrap();
    lab.run("writer", PASS, &["verify"], true);
    let out = lab.run("writer", PASS, &["verify", "--deep"], false);
    assert!(out.stderr.contains("bad\t/bad-thumb\t"));
    assert!(out.stdout.contains("bad_files=1"));
}

#[test]
fn summary_counts_this_source_even_when_no_append_was_needed() {
    let lab = Lab::new();
    lab.init();
    let src = lab.path("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("photo"), b"bytes").unwrap();
    let args = ["import", arg(&src), "--no-thumbs"];
    lab.run("writer", PASS, &args, true);
    let report = lab.run("writer", PASS, &args, true);
    assert!(report.stdout.contains("files_acked=0 bytes=0 thumbnails=0 source_files_confirmed=1 all_source_paths_confirmed=true restore_verified=false"),"{}",report.stdout);
    lab.server
        .store()
        .store_log_payload_unchecked(1, b"bad".to_vec())
        .unwrap();
    let report = lab.run("writer", PASS, &args, false);
    assert!(
        report
            .stdout
            .contains("source_files_confirmed=0 all_source_paths_confirmed=false")
    );
    assert!(report.stderr.contains("photo") && report.stderr.contains("seq 1"));
}

#[test]
fn shallow_verify_checks_a_single_files_chunks_separately() {
    let lab = Lab::new();
    lab.init();
    let src = lab.path("input");
    fs::create_dir(&src).unwrap();
    pattern(&src.join("two-chunks"), CHUNK + 1, 17);
    lab.run("writer", PASS, &["import", arg(&src), "--no-thumbs"], true);
    let store = lab.server.store();
    let requests = || {
        [CallKind::HasBlob, CallKind::MissingBlobs, CallKind::GetBlob]
            .into_iter()
            .map(|op| store.call_count(op))
            .sum::<usize>()
    };
    let before = requests();
    let out = lab.run("writer", PASS, &["verify"], true);
    assert!(out.stdout.contains("blob_refs=2 bad_files=0"));
    assert!(
        requests() - before >= 2,
        "checked two chunks of the only file in {} request(s)",
        requests() - before
    );
}

#[test]
fn import_writes_adaptive_v2_and_honors_no_compression() {
    let lab = Lab::new();
    lab.setup("writer", "init", PASS, true);
    let regular = lab.path("regular");
    let raw = lab.path("raw");
    fs::create_dir(&regular).unwrap();
    fs::create_dir(&raw).unwrap();
    let plaintext = vec![b'a'; 64 << 10];
    fs::write(regular.join("compressed.txt"), &plaintext).unwrap();
    fs::write(regular.join("already-encoded.jpg"), &plaintext).unwrap();
    fs::write(raw.join("raw.txt"), &plaintext).unwrap();
    lab.run(
        "writer",
        PASS,
        &["import", arg(&regular), "--no-thumbs"],
        true,
    );
    lab.run(
        "writer",
        PASS,
        &["import", arg(&raw), "--no-thumbs", "--no-compression"],
        true,
    );
    let header = lab.header();
    let key = header.open_with_password(PASS).unwrap().log_key();
    let store = lab.server.store();
    let mut expected = HashMap::from([
        ("compressed.txt", 1),
        ("already-encoded.jpg", 0),
        ("raw.txt", 0),
    ]);
    for entry in store.read_log(0, 256, 32 << 20).unwrap().entries {
        let record =
            ssync_format::open_record(&key, header.vault_id(), &entry.record_id, &entry.payload)
                .unwrap();
        for op in record.ops {
            if let Some(Kind::Put(put)) = op.kind
                && let Some(file) = put.file
            {
                assert_eq!(file.format_version, 2);
                assert_eq!(file.chunk_size as usize, CHUNK);
                let blob = store.get_blob(&file.chunk_id(0).unwrap()).unwrap();
                assert_eq!(blob[1], expected.remove(put.name.as_str()).unwrap());
                assert_eq!(
                    ssync_format::blob::open_file_chunk(&file, header.vault_id(), 0, &blob)
                        .unwrap(),
                    plaintext
                );
            }
        }
    }
    assert!(expected.is_empty());
}

#[test]
fn verify_audits_remote_even_with_warm_cache() {
    let lab = Lab::new();
    lab.init();
    let src = lab.path("photos");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("missing"), b"some bytes").unwrap();
    fs::write(src.join("tampered"), b"other bytes").unwrap();
    // Valid 1x1 GIF to obtain a real encrypted JPEG thumbnail from the writer.
    fs::write(src.join("preview.gif"),b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff!\xf9\x04\x01\0\0\0\0,\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;").unwrap();
    let imported = lab.run(
        "writer",
        PASS,
        &["import", arg(&src), "--to", "/album"],
        true,
    );
    let bytes: u64 = fs::read_dir(&src)
        .unwrap()
        .map(|p| p.unwrap().metadata().unwrap().len())
        .sum();
    assert!(
        imported
            .stdout
            .contains(&format!("files_acked=3 bytes={bytes} thumbnails=1"))
    );
    let store = lab.server.store();
    let clean = lab.run("writer", PASS, &["verify"], true);
    assert!(clean.stdout.contains("blob_refs=4 bad_files=0"));
    assert_eq!(store.call_count(CallKind::GetBlob), 0);
    lab.run("writer", PASS, &["pin", "/"], true);
    lab.run("writer", PASS, &["pull"], true);
    let warm = store.call_count(CallKind::GetBlob);
    lab.run("writer", PASS, &["verify", "--deep"], true);
    assert_eq!(store.call_count(CallKind::GetBlob) - warm, 4);
    let h = lab.header();
    let key = h.open_with_password(PASS).unwrap().log_key();
    let mut nodes = HashMap::new();
    for entry in store.read_log(0, 256, 32 << 20).unwrap().entries {
        let r = ssync_format::open_record(&key, h.vault_id(), &entry.record_id, &entry.payload)
            .unwrap();
        for op in r.ops {
            if let Some(Kind::Put(p)) = op.kind {
                nodes.insert(p.name.clone(), p);
            }
        }
    }
    store.remove_blob(&nodes["missing"].file.as_ref().unwrap().chunk_id(0).unwrap());
    let id = nodes["tampered"]
        .file
        .as_ref()
        .unwrap()
        .chunk_id(0)
        .unwrap();
    let mut b = store.get_blob(&id).unwrap();
    b[0] ^= 1;
    store.store_blob_unchecked(id, b);
    let thumb = &nodes["preview.gif"]
        .file
        .as_ref()
        .unwrap()
        .thumb
        .as_ref()
        .unwrap()
        .blob_id;
    store.remove_blob(thumb.as_slice().try_into().unwrap());
    // An authentic entry with correct blob IDs, keys, AAD and length but the wrong
    // whole-file hash. Pin caches conceal neither this nor the peer corruption.
    let mut bad_hash = nodes.remove("preview.gif").unwrap();
    bad_hash.id = ssync_format::random_id().unwrap().to_vec();
    bad_hash.name = "bad-hash".into();
    let f = bad_hash.file.as_mut().unwrap();
    f.thumb = None;
    f.content_hash.fill(0xff);
    let rid = ssync_format::random_id().unwrap();
    let r = ssync_format::LogRecord {
        device_id: ssync_format::random_id().unwrap().to_vec(),
        device_counter: 1,
        ops: vec![ssync_format::Op::put(bad_hash)],
        ..Default::default()
    };
    store
        .append_log(
            &rid,
            // The ordinary writer now publishes v2 entries; re-sealing one needs the v2 seal.
            &ssync_format::seal_record_v2(&key, h.vault_id(), &rid, &r, false).unwrap(),
            None,
        )
        .unwrap();
    let shallow = lab.run("writer", PASS, &["verify"], false);
    assert!(shallow.stdout.contains("blob_refs=5 bad_files=2"));
    for name in ["missing", "preview.gif"] {
        assert!(shallow.stderr.contains(&format!("bad\t/album/{name}\t")));
    }
    let deep = lab.run("writer", PASS, &["verify", "--deep"], false);
    assert!(deep.stdout.contains("blob_refs=5 bad_files=4"));
    for name in ["missing", "preview.gif", "tampered", "bad-hash"] {
        assert!(deep.stderr.contains(&format!("bad\t/album/{name}\t")));
    }
    let tree = lab.path("partial-tree");
    let partial = lab.run("writer", PASS, &["get", "/album", arg(&tree)], false);
    // The loopback server is damaged; some content is cached by the preceding pull.
    // Even an authentic file whose final content hash is wrong cannot abort the walk.
    assert!(partial.stderr.contains("failed\tbad-hash\t"));
    assert!(!tree.join("bad-hash").exists());
    assert_eq!(fs::read(tree.join("tampered")).unwrap(), b"other bytes");
    let dest = lab.path("not-published");
    let fail = lab.run(
        "writer",
        PASS,
        &["get", "/album/bad-hash", arg(&dest)],
        false,
    );
    assert!(fail.stderr.contains("digest mismatch"));
    assert!(!dest.exists());
    // Removal only changes visibility, it does not throw away the indexed references.
    let hidden = nodes.get("album").unwrap();
    let rid = ssync_format::random_id().unwrap();
    let r = ssync_format::LogRecord {
        device_id: r.device_id.clone(),
        device_counter: 2,
        ops: vec![ssync_format::Op::remove(
            hidden.id.as_slice().try_into().unwrap(),
            1,
        )],
        ..Default::default()
    };
    store
        .append_log(
            &rid,
            &ssync_format::seal_record(&key, h.vault_id(), &rid, &r).unwrap(),
            None,
        )
        .unwrap();
    let out = lab.run("writer", PASS, &["verify"], false);
    assert!(out.stdout.contains("files=4"));
    assert!(out.stderr.contains("bad\t/album/missing\t"));
    assert!(
        lab.run("writer", PASS, &["ls", "/"], true)
            .stdout
            .is_empty()
    );
}

// A v2 entry as a v2 writer (seal_record_v2) publishes it: chunks under the slot the
// manifest names, one compressed. Deep verify must open each under that slot and refuse
// an entry whose slot map names another key, exactly as it refuses a tampered v1 chunk.
#[test]
fn deep_verify_opens_v2_chunks_under_their_key_slots() {
    use ssync_format::{
        FileKey, LogRecord, NodeKind, Op, PutNode, ROOT_ID, blob::seal_chunk_v2, blob_id,
        random_id, record::FileInfo,
    };
    let lab = Lab::new();
    lab.init();
    let store = lab.server.store();
    let h = lab.header();
    let key = h.open_with_password(PASS).unwrap().log_key();
    let file_key = FileKey::from_bytes(&[0x11; 32]);
    let slot_key = FileKey::from_bytes(&[0x22; 32]);
    const FULL: usize = 16 << 20;
    store.set_framed_blob_reads(true);
    let plain: Vec<u8> = (0..FULL + 10).map(|n| (n % 251) as u8).collect();
    // (name, key per chunk): the second entry swaps the keys its slot map names.
    let entries = [
        ("v2-ok", [&file_key, &slot_key]),
        ("v2-wrong-slot", [&slot_key, &file_key]),
    ];
    let mut ops = Vec::new();
    for (name, keys) in entries {
        let mut chunk_ids = Vec::new();
        for (i, part) in plain.chunks(FULL).enumerate() {
            let blob = seal_chunk_v2(keys[i], h.vault_id(), FULL as u32, part, i == 1).unwrap();
            if i == 0 {
                assert_eq!(blob.len(), FULL + 46);
            }
            let id = blob_id(&blob);
            store.store_blob_unchecked(id, blob);
            chunk_ids.extend_from_slice(&id);
        }
        ops.push(Op::put(PutNode {
            id: random_id().unwrap().to_vec(),
            parent_id: ROOT_ID.to_vec(),
            name: name.into(),
            kind: NodeKind::File as i32,
            file: Some(FileInfo {
                format_version: 2,
                key_slots: vec![slot_key.as_bytes().to_vec()],
                chunk_key_slots: vec![0, 1],
                size: plain.len() as u64,
                content_hash: blake3::hash(&plain).as_bytes().to_vec(),
                file_key: file_key.as_bytes().to_vec(),
                chunk_size: FULL as u32,
                chunk_ids,
                thumb: None,
                media: None,
             chunk_lengths: Vec::new() }),
            ..Default::default()
        }));
    }
    let rid = random_id().unwrap();
    let record = LogRecord {
        device_id: random_id().unwrap().to_vec(),
        device_counter: 1,
        ops,
        ..Default::default()
    };
    // The v1 writer seal refuses v2 entries: only seal_record_v2 publishes this record.
    assert_eq!(
        ssync_format::seal_record(&key, h.vault_id(), &rid, &record)
            .unwrap_err()
            .to_string(),
        "invalid record: v2 writer required"
    );
    store
        .append_log(
            &rid,
            &ssync_format::seal_record_v2(&key, h.vault_id(), &rid, &record, true).unwrap(),
            None,
        )
        .unwrap();
    // Presence of every referenced blob satisfies the shallow audit for both entries.
    let shallow = lab.run("writer", PASS, &["verify"], true);
    assert!(
        shallow.stdout.contains("files=2 ") && shallow.stdout.contains("blob_refs=4 bad_files=0"),
        "{}",
        shallow.stdout
    );
    let deep = lab.run("writer", PASS, &["verify", "--deep"], false);
    assert!(
        deep.stdout.contains("blob_refs=4 bad_files=1"),
        "{}",
        deep.stdout
    );
    assert!(
        deep.stderr.contains("bad\t/v2-wrong-slot\t"),
        "{}",
        deep.stderr
    );
    assert!(!deep.stderr.contains("v2-ok"), "{}", deep.stderr);
}

// This measurement is intentionally opt-in: the loopback peer alone keeps the
// entire ciphertext collection in its RAM and the test materializes ~1 GB on disk.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "300 MiB release RSS measurement; run explicitly with --ignored"]
fn bounded_rss_300_mib() {
    let lab = Lab::new();
    lab.init();
    let src = lab.path("source");
    fs::create_dir(&src).unwrap();
    let large = src.join("large.bin");
    let len = 300 * 1024 * 1024;
    pattern(&large, len, 43);
    let measure = |state: &str, args: &[&str]| {
        let output = Command::new("/usr/bin/time")
            .args(["-l", env!("CARGO_BIN_EXE_ssync")])
            .args(args)
            .env("SSYNC_STATE", lab.path(state))
            .env("SSYNC_PASSWORD", PASS)
            .output()
            .unwrap();
        let out = checked(output, true);
        let rss: usize = out
            .stderr
            .lines()
            .find_map(|s| s.trim().strip_suffix(" maximum resident set size"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        eprintln!("{}: peak_rss_bytes={rss} for {len} source bytes", args[0]);
        assert!(rss < len, "an entire large file must not be buffered");
    };
    measure("writer", &["import", arg(&src), "--no-thumbs"]);
    lab.setup("reader", "join", PASS, true);
    let dest = lab.path("out");
    measure("reader", &["get", "/large.bin", arg(&dest)]);
    assert_eq!(hash(&dest), hash(&large));
}

/// Measure only the CLI child, not fixture generation or the in-process MemoryRemote.
/// The flat tree exercises the largest possible sibling sort. One byte gives every file
/// a real chunk, key, hash and receipt without making the server's blob store the test.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "creates 250,000 files and measures release CLI RSS with /usr/bin/time -l"]
fn bounded_collection_rss() {
    measure_collection([50_000, 200_000], 0);
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "release RSS measurement in a ten-deep tree with 241-byte components"]
fn bounded_deep_collection_rss() {
    let count = std::env::var("SSYNC_RSS_FILES")
        .ok()
        .map(|s| s.parse().unwrap())
        .unwrap_or(20_000);
    measure_collection([count / 4, count], 10);
}

/// One file per independently blocked directory below a common long prefix.
/// Only the CLI child's RSS is measured, including reporting all failed paths.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "damage-case RSS measurement, thousands of real directories and receipts"]
fn damaged_leaf_collection_rss() {
    use rustix::fs::{Mode, OFlags, mkdirat, openat};
    let sub = |fd: &File, name: &str| -> File {
        mkdirat(fd, name, Mode::RWXU).unwrap();
        openat(fd, name, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty())
            .unwrap()
            .into()
    };
    for count in [4000usize, 16000] {
        let lab = Lab::new();
        lab.init();
        let src = lab.path("deep");
        fs::create_dir(&src).unwrap();
        let mut dir = File::open(&src).unwrap();
        for i in 0..10 {
            dir = sub(&dir, &format!("{}{i}", "x".repeat(240)));
        }
        for i in 0..count {
            let leaf = sub(&dir, &format!("d-{i:06}"));
            drop(
                openat(
                    &leaf,
                    "p",
                    OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY,
                    Mode::RUSR | Mode::WUSR,
                )
                .unwrap(),
            );
        }
        let args = ["import", arg(&src), "--no-thumbs"];
        lab.run("writer", PASS, &args, true);
        let store = lab.server.store();
        for seq in 2..=(count + 10).div_ceil(1000) {
            store
                .store_log_payload_unchecked(seq as u64, b"damaged".to_vec())
                .unwrap();
        }
        let usage = lab.path("usage");
        let t = std::time::Instant::now();
        let out = checked(
            Command::new("/usr/bin/time")
                .args(["-l", "-o", arg(&usage), env!("CARGO_BIN_EXE_ssync")])
                .args(args)
                .env("SSYNC_STATE", lab.path("writer"))
                .env("SSYNC_PASSWORD", PASS)
                .stderr(Stdio::null())
                .output()
                .unwrap(),
            false,
        );
        assert!(
            out.stdout
                .contains(&format!("failed={} ", 2 * (count + 10 - 1000))),
            "{}",
            out.stdout
        );
        let rss: u64 = fs::read_to_string(usage)
            .unwrap()
            .lines()
            .find_map(|s| s.trim().strip_suffix(" maximum resident set size"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        eprintln!(
            "damaged count={count} peak={rss} wall={:.3} {}",
            t.elapsed().as_secs_f64(),
            String::from_utf8_lossy(&Command::new("uptime").output().unwrap().stdout).trim()
        );
        assert!(rss < 1 << 30);
    }
}

/// Whole CLI damage-path RSS with distinct, nearly maximal raw and NFC basenames.
/// No need for a 2 TB initial upload: one missing folder record blocks the whole tree.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "large on-disk collection: SSYNC_DAMAGE_FAMILIES overrides the 500k default"]
fn long_basename_damage_rss() {
    let n: usize = std::env::var("SSYNC_DAMAGE_FAMILIES")
        .ok()
        .map(|s| s.parse().unwrap())
        .unwrap_or(500_000);
    // The contract counts entries, not families. Keep the larger reviewer stress case too.
    let requested = std::env::var("SSYNC_DAMAGE_ENTRIES")
        .ok()
        .map(|s| s.parse::<usize>().unwrap());
    let total = |n: usize| 3 * n + n.div_ceil(1000) + 1;
    let n = requested.map_or(n, |limit| {
        (1..=limit / 3).rev().find(|&i| total(i) <= limit).unwrap()
    });
    let entries = requested.unwrap_or(total(n));
    assert!((1..=500_000).contains(&n));
    let lab = Lab::new();
    lab.init();
    let src = lab.path("photos");
    let album = src.join("album");
    fs::create_dir_all(&album).unwrap();
    let args = ["import", arg(&src), "--no-thumbs"];
    lab.run("writer", PASS, &args, true);
    lab.server
        .store()
        .store_log_payload_unchecked(1, b"damaged".to_vec())
        .unwrap();
    for i in total(n)..entries {
        File::create(album.join(format!("extra-{i}"))).unwrap();
    }
    let prefix = format!("{}e\u{301}", "x".repeat(246));
    for i in 0..n {
        let raw = format!("{prefix}{i:06}");
        assert_eq!(raw.len(), 255);
        let dir = album
            .join(format!("batch-{}", i / 1000))
            .join(&raw)
            .join(&raw);
        fs::create_dir_all(&dir).unwrap();
        File::create(dir.join(&raw)).unwrap();
    }
    let usage = lab.path("rss");
    let start = std::time::Instant::now();
    let output = Command::new("/usr/bin/time")
        .args(["-l", "-o", arg(&usage), env!("CARGO_BIN_EXE_ssync")])
        .args(args)
        .env("SSYNC_STATE", lab.path("writer"))
        .env("SSYNC_PASSWORD", PASS)
        .stderr(Stdio::null())
        .output()
        .unwrap();
    let out = checked(output, false);
    assert!(
        out.stdout.contains(&format!("failed={entries} ")),
        "{}",
        out.stdout
    );
    let rss: u64 = fs::read_to_string(usage)
        .unwrap()
        .lines()
        .find_map(|s| s.trim().strip_suffix(" maximum resident set size"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    eprintln!(
        "families={n} entries={entries} peak={rss} wall={:.3} {}",
        start.elapsed().as_secs_f64(),
        String::from_utf8_lossy(&Command::new("uptime").output().unwrap().stdout).trim()
    );
    assert!(rss < 1 << 30, "damage reporting exceeded 1 GiB");
}

/// Reviewer shape (w13): one flat folder whose creating record is unreadable, holding only
/// symlinks with nearly maximal names. Every entry is first listed as skipped, then
/// reclassified as failed under the blocked folder; the two lists coexist at the peak.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "large on-disk collection: SSYNC_FLAT_ENTRIES overrides the 500k default"]
fn flat_blocked_symlinks_rss() {
    let entries: usize = std::env::var("SSYNC_FLAT_ENTRIES")
        .ok()
        .map(|s| s.parse().unwrap())
        .unwrap_or(500_000);
    let lab = Lab::new();
    lab.init();
    let src = lab.path("photos");
    let album = src.join("album");
    fs::create_dir_all(&album).unwrap();
    let args = ["import", arg(&src), "--no-thumbs"];
    lab.run("writer", PASS, &args, true);
    lab.server
        .store()
        .store_log_payload_unchecked(1, b"damaged".to_vec())
        .unwrap();
    let prefix = format!("{}e\u{301}", "x".repeat(246));
    for i in 1..entries {
        std::os::unix::fs::symlink("t", album.join(format!("{prefix}{i:06}"))).unwrap();
    }
    let usage = lab.path("rss");
    let start = std::time::Instant::now();
    let output = Command::new("/usr/bin/time")
        .args(["-l", "-o", arg(&usage), env!("CARGO_BIN_EXE_ssync")])
        .args(args)
        .env("SSYNC_STATE", lab.path("writer"))
        .env("SSYNC_PASSWORD", PASS)
        .stderr(Stdio::null())
        .output()
        .unwrap();
    let out = checked(output, false);
    let rss: u64 = fs::read_to_string(usage)
        .unwrap()
        .lines()
        .find_map(|s| s.trim().strip_suffix(" maximum resident set size"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    eprintln!(
        "flat entries={entries} peak={rss} wall={:.3} {} :: {}",
        start.elapsed().as_secs_f64(),
        String::from_utf8_lossy(&Command::new("uptime").output().unwrap().stdout).trim(),
        out.stdout.trim()
    );
    assert!(
        out.stdout.contains(&format!("failed={entries} ")) && out.stdout.contains("skipped=0 "),
        "{}",
        out.stdout
    );
    assert!(rss < 1 << 30, "damage reporting exceeded 1 GiB");
}

/// Measure real source enumeration *overlapping* full authenticated log replay,
/// without 500k network PUTs or measuring the in-process server as client memory.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "500k real files plus 500k indexed nodes; opt-in release RSS measurement"]
fn deep_500k_scan_and_replay_rss() {
    use rustix::fs::{Mode, OFlags, mkdirat, openat};
    use ssync_format::{
        FileKey, LogRecord, NodeKind, Op, PutNode, ROOT_ID, normalize_name, random_id,
        record::FileInfo, seal_record,
    };
    let lab = Lab::new();
    lab.init();
    let src = lab.path("many");
    fs::create_dir(&src).unwrap();
    let mut dir = File::open(&src).unwrap();
    let sub = |fd: &File, name: &str| -> File {
        mkdirat(fd, name, Mode::RWXU).unwrap();
        openat(fd, name, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty())
            .unwrap()
            .into()
    };
    for level in 0..10 {
        dir = sub(&dir, &format!("{}{level}", "ก".repeat(80)));
    }
    let h = lab.header();
    let key = h.open_with_password(PASS).unwrap().log_key();
    let store = lab.server.store();
    let stem = "e\u{301}".repeat(80);
    let hash = blake3::hash(b"");
    for batch in 0..500 {
        let leaf = sub(&dir, &format!("batch-{batch}"));
        let mut ops = Vec::new();
        for i in 0..1000 {
            let name = format!("{stem}-{:06}", batch * 1000 + i);
            drop(
                openat(
                    &leaf,
                    name.as_str(),
                    OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY,
                    Mode::RUSR | Mode::WUSR,
                )
                .unwrap(),
            );
            ops.push(Op::put(PutNode {
                id: random_id().unwrap().to_vec(),
                parent_id: ROOT_ID.to_vec(),
                // Resolve --to only after all source entries and all remote frames
                // were processed. A known file in the way stops the upload phase.
                name: if batch == 0 && i == 0 {
                    "blocked".into()
                } else {
                    normalize_name(&name).unwrap()
                },
                kind: NodeKind::File as i32,
                file: Some(FileInfo {
                    format_version: 0,
                    key_slots: Vec::new(),
                    chunk_key_slots: Vec::new(),
                    size: 0,
                    content_hash: hash.as_bytes().to_vec(),
                    file_key: FileKey::generate().unwrap().as_bytes().to_vec(),
                    chunk_size: CHUNK as u32,
                    chunk_ids: vec![],
                    thumb: None,
                    media: None,
                 chunk_lengths: Vec::new() }),
                ..Default::default()
            }));
        }
        let id = random_id().unwrap();
        let payload = seal_record(
            &key,
            h.vault_id(),
            &id,
            &LogRecord {
                device_id: vec![1; 16],
                device_counter: batch + 1,
                ops,
                ..Default::default()
            },
        )
        .unwrap();
        store.append_log(&id, &payload, Some(batch)).unwrap();
    }
    let output = Command::new("/usr/bin/time")
        .args([
            "-l",
            env!("CARGO_BIN_EXE_ssync"),
            "import",
            arg(&src),
            "--to",
            "/blocked",
            "--no-thumbs",
        ])
        .env("SSYNC_STATE", lab.path("writer"))
        .env("SSYNC_PASSWORD", PASS)
        .output()
        .unwrap();
    let out = checked(output, false);
    assert!(
        out.stderr.contains("files=0/500000") && out.stderr.contains("--to component is a file"),
        "{}",
        out.stderr
    );
    let rss: u64 = out
        .stderr
        .lines()
        .find_map(|l| l.trim().strip_suffix(" maximum resident set size"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let load = Command::new("uptime").output().unwrap();
    eprintln!(
        "500k scanned / 500k replayed: peak_rss_bytes={rss}; {}",
        String::from_utf8_lossy(&load.stdout).trim()
    );
    assert!(rss < 1 << 30);
}

#[cfg(target_os = "macos")]
fn measure_collection(mut counts: [usize; 2], depth: usize) {
    use rustix::fs::{Mode, OFlags, mkdirat, openat};
    let mut samples = Vec::new();
    let start = std::time::Instant::now();
    for sample in 0..2 {
        // Size the second deep fixture from measured setup, both passes AND cleanup
        // on this machine. Leave margin below the ten-minute measurement budget.
        if depth != 0 && sample == 1 && std::env::var_os("SSYNC_RSS_FILES").is_none() {
            let seconds = start.elapsed().as_secs_f64();
            counts[1] = (((550.0 - seconds) * counts[0] as f64 / seconds) as usize)
                .clamp(counts[0] + 1, 500_000);
        }
        let count = counts[sample];
        let lab = Lab::new();
        lab.init();
        let src = lab.path("many");
        fs::create_dir(&src).unwrap();
        // Long aggregate paths may exceed PATH_MAX even with legal components.
        let mut dir = File::open(&src).unwrap();
        for level in 0..depth {
            let name = format!("{}{level}", "ก".repeat(80));
            mkdirat(&dir, name.as_str(), Mode::RWXU).unwrap();
            dir = openat(
                &dir,
                name.as_str(),
                OFlags::RDONLY | OFlags::DIRECTORY,
                Mode::empty(),
            )
            .unwrap()
            .into();
        }
        for i in 0..count {
            let mut f = File::from(
                openat(
                    &dir,
                    format!("entry-{i:06}.bin"),
                    OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY,
                    Mode::RUSR | Mode::WUSR,
                )
                .unwrap(),
            );
            f.write_all(b"x").unwrap();
        }
        let mut rss = [0i64; 2];
        for (rerun, peak) in rss.iter_mut().enumerate() {
            let now = std::time::Instant::now();
            let out = checked(
                Command::new("/usr/bin/time")
                    .args([
                        "-l",
                        env!("CARGO_BIN_EXE_ssync"),
                        "import",
                        arg(&src),
                        "--no-thumbs",
                    ])
                    .env("SSYNC_STATE", lab.path("writer"))
                    .env("SSYNC_PASSWORD", PASS)
                    .output()
                    .unwrap(),
                true,
            );
            *peak = out
                .stderr
                .lines()
                .find_map(|s| s.trim().strip_suffix(" maximum resident set size"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert!(out.stdout.contains(&format!(
                "files_acked={} ",
                if rerun == 0 { count } else { 0 }
            )));
            assert!(out.stdout.contains(&format!(
                "unchanged={} ",
                if rerun == 0 { 0 } else { count }
            )));
            let load = Command::new("uptime").output().unwrap();
            eprintln!(
                "depth={depth} entries={count} rerun={rerun} peak_bytes={peak} wall={:.3}s {}",
                now.elapsed().as_secs_f64(),
                String::from_utf8_lossy(&load.stdout).trim()
            );
            assert!(*peak < 1 << 30);
        }
        samples.push(rss);
    }
    for (phase, (large, small)) in samples[1].iter().zip(samples[0]).enumerate() {
        let slope = (large - small) as f64 / (counts[1] - counts[0]) as f64;
        let estimate = *large as f64 + slope.max(0.) * (500_000 - counts[1]) as f64;
        eprintln!("rerun={phase} slope={slope:.1} bytes/entry, projected_500k_bytes={estimate:.0}");
        assert!(estimate < (1u64 << 30) as f64);
    }
}

#[test]
fn decoders_inherit_no_credentials_and_never_receive_source_names() {
    let lab = Lab::new();
    lab.init();
    let src = lab.path("src");
    let bin = lab.path("bin");
    fs::create_dir(&bin).unwrap();
    fs::create_dir(&src).unwrap();
    let name = format!("{NEW}.mkv");
    fs::write(src.join(&name), b"broken movie").unwrap();
    for tool in ["ffmpeg", "ffprobe"] {
        let script = bin.join(tool);
        fs::write(
            &script,
            b"#!/bin/sh\n/usr/bin/env >\"$0.env\"\nprintf '%s\\n' \"$@\" >\"$0.args\"\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(script, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let output = checked(
        lab.cmd("writer", PASS, &["import", arg(&src)])
            .env("PATH", &bin)
            .env("SSYNC_NEW_PASSWORD", NEW)
            .env("UNRELATED_SECRET", TEST_TOKEN)
            .output()
            .unwrap(),
        true,
    );
    assert!(output.stdout.contains("thumbnail_failures=1"));
    for tool in ["ffmpeg", "ffprobe"] {
        let args = fs::read_to_string(bin.join(format!("{tool}.args"))).unwrap();
        let env = fs::read_to_string(bin.join(format!("{tool}.env"))).unwrap();
        assert!(args.lines().any(|s| s == "fd:"));
        for s in [
            PASS,
            NEW,
            TEST_TOKEN,
            arg(&src),
            "SSYNC_PASSWORD",
            "SSYNC_NEW_PASSWORD",
        ] {
            assert!(
                !args.contains(s) && !env.contains(s),
                "secret or source passed to decoder"
            );
        }
    }
}

#[test]
fn oversize_external_frame_is_counted_without_starting_its_decoder() {
    let lab = Lab::new();
    lab.init();
    let src = lab.path("src");
    let bin = lab.path("bin");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&bin).unwrap();
    fs::write(src.join("clip.mkv"), b"clip").unwrap();
    for (name, script) in [
        (
            "ffprobe",
            "#!/bin/sh\nprintf '%s\\n' '{\"streams\":[{\"width\":65536,\"height\":65536}]}'\n",
        ),
        (
            "ffmpeg",
            "#!/bin/sh\ntouch_marker=\"$0.started\"; : >\"$touch_marker\"; exit 1\n",
        ),
    ] {
        fs::write(bin.join(name), script).unwrap();
        fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o700)).unwrap();
    }
    let out = checked(
        lab.cmd("writer", PASS, &["import", arg(&src)])
            .env("PATH", &bin)
            .output()
            .unwrap(),
        true,
    );
    assert!(out.stdout.contains("files_acked=1"));
    assert!(out.stdout.contains("thumbnail_failures=1"));
    assert!(
        !bin.join("ffmpeg.started").exists(),
        "started an unbudgetable decoder"
    );
}

#[test]
fn missing_preview_of_renamed_y4m_is_counted_without_external_tools() {
    let lab = Lab::new();
    lab.init();
    let src = lab.path("src");
    fs::create_dir(&src).unwrap();
    // A valid one-frame 2x2 YUV4MPEG2 stream: four Y, one U, one V.
    fs::write(
        src.join("clip.bin"),
        b"YUV4MPEG2 W2 H2 F25:1 Ip A1:1 C420jpeg\nFRAME\n\x10\x10\x10\x10\x80\x80",
    )
    .unwrap();
    let bin = lab.path("empty-bin");
    fs::create_dir(&bin).unwrap();
    let output = lab
        .cmd("writer", PASS, &["import", arg(&src)])
        .env("PATH", bin)
        .output()
        .unwrap();
    let out = checked(output, true);
    assert!(out.stdout.contains("files_acked=1"));
    assert!(
        out.stdout.contains("thumbnail_failures=1"),
        "{}",
        out.stdout
    );
}

#[test]
fn probe_only_candidates_and_thumbnail_a_disguised_video_without_ffprobe() {
    let Some(ffmpeg) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("ffmpeg"))
        .find(|path| path.is_file())
    else {
        return;
    };
    let lab = Lab::new();
    lab.init();
    let src = lab.path("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("notes.bin"), b"not a movie").unwrap();
    fs::write(src.join("broken.MKV"), b"also not a movie").unwrap();
    let mp4 = lab.path("clip.mp4");
    assert!(
        Command::new(&ffmpeg)
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=blue:s=640x320:d=2:r=10",
                "-threads",
                "1",
                "-c:v",
                "mpeg4",
                "-metadata",
                "creation_time=2023-01-02T03:04:05Z"
            ])
            .arg(&mp4)
            .status()
            .unwrap()
            .success()
    );
    fs::rename(mp4, src.join("holiday.jpg")).unwrap();
    let bin = lab.path("bin");
    fs::create_dir(&bin).unwrap();
    symlink(ffmpeg, bin.join("ffmpeg")).unwrap();
    let probe = bin.join("ffprobe");
    let probes = bin.join("ffprobe.log");
    fs::write(
        &probe,
        b"#!/bin/sh\nprintf 'probe\\n' >> \"$0.log\"\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(probe, fs::Permissions::from_mode(0o700)).unwrap();
    let out = checked(
        lab.cmd("writer", PASS, &["import", arg(&src)])
            .env("PATH", bin)
            .output()
            .unwrap(),
        true,
    );
    // Only the explicitly named Matroska candidate needs ffprobe. The non-media file costs
    // no subprocess; the movie's magic overrides its misleading builtin-image extension.
    assert_eq!(fs::read_to_string(probes).unwrap(), "probe\n");
    assert!(out.stdout.contains("thumbnail_failures=1"));
    assert!(out.stdout.contains("thumbnails=1"));
    let header = lab.header();
    let key = header.open_with_password(PASS).unwrap().log_key();
    let log = lab.server.store().read_log(0, 1, 1 << 20).unwrap();
    let entry = &log.entries[0];
    let record =
        ssync_format::open_record(&key, header.vault_id(), &entry.record_id, &entry.payload)
            .unwrap();
    let file = record
        .ops
        .iter()
        .find_map(|op| match &op.kind {
            Some(Kind::Put(p)) if p.name == "holiday.jpg" => p.file.as_ref(),
            _ => None,
        })
        .unwrap();
    let media = file.media.as_ref().unwrap();
    assert_eq!(media.mime, "video/mp4");
    assert_eq!(
        (
            media.width,
            media.height,
            media.duration_ms,
            media.taken_at_ms
        ),
        (640, 320, 2000, 1_672_628_645_000)
    );
    assert!(file.thumb.is_some());
}

#[test]
fn kill_with_multiple_uncommitted_files_then_restore_exactly_once() {
    let lab = Lab::traced();
    lab.init();
    let src = lab.path("source");
    fs::create_dir(&src).unwrap();
    const COUNT: usize = 48;
    const SIZE: usize = 256 * 1024;
    for i in 0..COUNT {
        pattern(&src.join(format!("photo-{i:02}.bin")), SIZE, i as u8);
    }
    let args = ["import", arg(&src), "--no-thumbs"];
    let gate = lab.gate("PUT", 2);
    let mut child = lab
        .cmd("writer", PASS, &args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Exactly one chunk per file. Two distinct durable blobs with no log entry means at least
    // two different file workers' candidates must survive this SIGKILL and be reconciled.
    let store = lab.server.store();
    gate.wait(&mut child);
    assert_eq!(store.log_head().unwrap(), 0);
    child.kill().unwrap();
    gate.release();
    let interrupted = checked(child.wait_with_output().unwrap(), false);
    assert!(interrupted.stderr.contains(&format!(
        "progress files=0/{COUNT} bytes=0/{} ",
        COUNT * SIZE
    )));
    let db = lab.keyed("writer/writer.db");
    let n = |sql| db.query_row(sql, [], |r| r.get::<_, usize>(0)).unwrap();
    assert!(n("SELECT count(DISTINCT src) FROM chunks") >= 2);
    assert_eq!(n("SELECT count(*) FROM imported"), 0);
    drop(db);
    let resumed = lab.run("writer", PASS, &args, true);
    assert!(resumed.stdout.contains("files_acked=48"));
    let end = store.stats().unwrap();
    assert_eq!((end.log_head, end.blob_count), (1, COUNT as u64));
    let again = lab.run("writer", PASS, &args, true);
    assert!(again.stdout.contains("unchanged=48"));
    assert_eq!(end, store.stats().unwrap());
    lab.setup("reader", "join", PASS, true);
    assert_eq!(
        lab.run("reader", PASS, &["ls"], true)
            .stdout
            .lines()
            .count(),
        COUNT
    );
    let dest = lab.path("restored");
    lab.run("reader", PASS, &["get", "/", arg(&dest)], true);
    for i in 0..COUNT {
        let name = format!("photo-{i:02}.bin");
        assert_eq!(hash(&src.join(&name)), hash(&dest.join(name)));
    }
}

#[test]
fn fresh_and_resumed_multichunk_thumbnail_requests_are_unlinkable() {
    let lab = Lab::traced();
    lab.init();
    let src = lab.path("src");
    fs::create_dir(&src).unwrap();
    // Valid tiny GIF with trailing bytes: real thumbnail plus three content chunks.
    let mut gif = File::create(src.join("frame.gif")).unwrap();
    gif.write_all(b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff!\xf9\x04\x01\0\0\0\0,\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;").unwrap();
    gif.set_len((CHUNK * 2 + 1) as u64).unwrap();
    drop(gif);
    let trace = lab.trace.as_ref().unwrap();
    trace.drain();
    let gate = lab.gate("PUT", 4); // hold the acknowledged thumbnail before the append
    let args = ["import", arg(&src)];
    let child = lab
        .cmd("writer", PASS, &args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    interrupt_after_blob(gate, child, false);
    let inspect = |requests: Vec<(String, String)>, op: &str, appended| {
        let mut ids = Vec::new();
        let mut posts = 0;
        for (m, target) in requests {
            let path = target.split('?').next().unwrap();
            match (m.as_str(), path) {
                ("GET", "/v1/vault" | "/v1/log") => (),
                ("POST", "/v1/log") => posts += 1, // opaque sealed record
                _ => {
                    assert_eq!(m, op, "unexpected {m} {target}");
                    let id = target.strip_prefix("/v1/blobs/").unwrap();
                    assert!(
                        id.len() == 64 && id.bytes().all(|c| c.is_ascii_hexdigit()),
                        "not one blob id: {target}"
                    );
                    ids.push(id.to_owned());
                }
            }
        }
        ids.sort();
        assert_eq!(posts, usize::from(appended));
        assert_eq!(ids.len(), 4);
        ids.dedup();
        assert_eq!(ids.len(), 4);
        ids
    };
    let ids = inspect(trace.drain(), "PUT", false);
    let out = lab.run("writer", PASS, &args, true);
    assert!(out.stdout.contains("thumbnails=1"));
    assert_eq!(inspect(trace.drain(), "HEAD", true), ids);
}

fn interrupt_after_blob(gate: Gate, mut child: Child, ctrl_c: bool) {
    gate.wait(&mut child);
    let mut stderr = Vec::new();
    if ctrl_c {
        let id = rustix::process::Pid::from_raw(child.id() as i32).unwrap();
        rustix::process::kill_process(id, rustix::process::Signal::INT).unwrap();
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        loop {
            let start = stderr.len();
            assert_ne!(reader.read_until(b'\n', &mut stderr).unwrap(), 0);
            if stderr[start..].starts_with(b"interrupt requested;") {
                break;
            }
        }
        gate.release();
        reader.read_to_end(&mut stderr).unwrap();
    } else {
        child.kill().unwrap();
        gate.release();
    }
    let mut output = child.wait_with_output().unwrap();
    output.stderr.extend(stderr);
    let out = checked(output, false);
    if ctrl_c {
        assert!(out.stderr.contains("rerun to resume"));
    }
}

#[test]
fn resume_after_kill_and_sigint_without_duplicates() {
    let lab = Lab::traced();
    lab.init();
    let src = lab.path("src");
    fs::create_dir_all(src.join("tree")).unwrap();
    let large = src.join("tree/photo.bin");
    pattern(&large, 16 * CHUNK + 1, 21);
    let args = ["import", arg(&src), "--jobs", "1", "--no-thumbs"];
    for ctrl_c in [false, true] {
        let gate = lab.gate("PUT", 1);
        let child = lab
            .cmd("writer", PASS, &args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        interrupt_after_blob(gate, child, ctrl_c);
        assert!(lab.server.store().stats().unwrap().blob_count < 17);
        assert_eq!(lab.server.store().log_head().unwrap(), 1); // folder committed, not the partial file
    }
    lab.run("writer", PASS, &args, true);
    let end = lab.server.store().stats().unwrap();
    assert_eq!((end.blob_count, end.log_head), (17, 2));
    assert_eq!(lab.server.store().call_count(CallKind::PutBlob), 17);
    lab.run("writer", PASS, &args, true);
    assert_eq!(end, lab.server.store().stats().unwrap());
    lab.setup("reader", "join", PASS, true);
    assert_eq!(
        lab.run("reader", PASS, &["ls", "/tree"], true).stdout,
        "photo.bin\n"
    );
    // First interrupt a cold export mid-download. Then introduce a competing
    // destination *after* a new download began: a path.exists()/rename pair would
    // lose the other file. Both attempts use the real streaming core over HTTP.
    let race = lab.path("competing-file");
    for kill in [true, false] {
        let gate = lab.gate("GET", 1);
        let mut child = lab
            .cmd("reader", PASS, &["get", "/tree/photo.bin", arg(&race)])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        gate.wait(&mut child);
        assert!(
            !race.exists(),
            "interrupted export had already published a partial file"
        );
        if kill {
            child.kill().unwrap();
        } else {
            File::create_new(&race)
                .unwrap()
                .write_all(b"do not replace")
                .unwrap();
        }
        gate.release();
        checked(child.wait_with_output().unwrap(), false);
        if kill {
            assert!(!race.exists());
            let partial = lab.path("competing-file.ssync-part");
            assert!(partial.is_file());
            let refused = lab.run(
                "reader",
                PASS,
                &["get", "/tree/photo.bin", arg(&race)],
                false,
            );
            assert!(refused.stderr.contains("competing-file.ssync-part"));
            fs::remove_file(partial).unwrap();
        } else {
            assert_eq!(fs::read(&race).unwrap(), b"do not replace");
        }
    }
    let dest = lab.path("restored");
    lab.run("reader", PASS, &["get", "/", arg(&dest)], true);
    assert_eq!(hash(&dest.join("tree/photo.bin")), hash(&large));
}

/// CLIENT_API.md section 4 for the state directory: every byte, after every command, including
/// an import and a pull killed with SIGKILL. The `get` staging sits next to its destination.
fn scan_state(dir: &Path, needles: &[&str]) {
    let mut stack = vec![dir.to_path_buf()];
    let mut files = 0;
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let path = e.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if d == dir {
                assert!(
                    matches!(
                        name.as_str(),
                        "header"
                            | "blobs"
                            | "store.db"
                            | "writer.db"
                            | "store.db-shm"
                            | "store.db-wal"
                            | "store.db-journal"
                            | "writer.db-shm"
                            | "writer.db-wal"
                            | "writer.db-journal"
                    ) || name.starts_with(".ssync-"),
                    "unexpected state file: {name}"
                );
                if name == "header" {
                    let saved = fs::read(&path).unwrap();
                    assert_eq!(
                        VaultHeader::from_json(&saved).unwrap().to_json().unwrap(),
                        saved
                    );
                }
            }
            assert!(!name.ends_with(".sqlite"), "unencrypted-era file {name}");
            for n in needles {
                assert!(!name.contains(n), "needle in a file name");
            }
            if path.symlink_metadata().unwrap().is_dir() {
                stack.push(path);
                continue;
            }
            files += 1;
            let data = fs::read(&path).unwrap();
            let rel = path.strip_prefix(dir).unwrap().display().to_string();
            for magic in [
                &b"SQLite format 3\0"[..],
                b"\xff\xd8\xff",
                b"\x89PNG\r\n\x1a\n",
            ] {
                assert!(!data.starts_with(magic), "{rel} has a plaintext magic");
            }
            assert!(
                !(data.len() >= 12 && &data[4..8] == b"ftyp"),
                "{rel} is MP4"
            );
            for (i, n) in needles.iter().enumerate() {
                let le: Vec<u8> = n.encode_utf16().flat_map(u16::to_le_bytes).collect();
                let be: Vec<u8> = n.encode_utf16().flat_map(u16::to_be_bytes).collect();
                for form in [n.as_bytes(), &le, &be] {
                    assert!(
                        !data.windows(form.len()).any(|w| w == form),
                        "{rel} contains needle #{i}"
                    );
                }
            }
        }
    }
    assert!(files > 0);
}

#[test]
fn state_directory_reveals_nothing_after_every_command() {
    const NAME: &str = "SSYNC-NAME-MARKER-91c4";
    const THAI: &str = "ลับสุดยอด";
    const BODY: &str = "SSYNC-CONTENT-MARKER-5d2e";
    const DEVICE: &str = "SSYNC-DEVICE-MARKER-3b1f";
    let lab = Lab::traced();
    let url = lab.trace.as_ref().unwrap().url.clone();
    let host = url.trim_start_matches("http://").to_owned();
    let needles = [NAME, THAI, BODY, DEVICE, TEST_TOKEN, PASS, NEW, &url, &host];
    let state = lab.path("state");
    let scan = |stage: &str| {
        eprintln!("scan: {stage}");
        scan_state(&state, &needles);
    };
    let out = lab.run(
        "state",
        PASS,
        &[
            "init",
            "--server",
            &url,
            "--token-file",
            arg(&lab.token),
            "--device-name",
            DEVICE,
        ],
        true,
    );
    assert!(out.stdout.contains("recovery key"));
    scan("init");
    let src = lab.path("src");
    let dir = src.join(format!("{NAME}-{THAI}"));
    fs::create_dir_all(&dir).unwrap();
    for i in 0..6 {
        fs::write(
            dir.join(format!("{THAI}-{NAME}-{i}.txt")),
            format!("{BODY} {i}\n").repeat(4000),
        )
        .unwrap();
    }
    // A real image so a JPEG thumbnail is uploaded and later cached.
    fs::write(dir.join(format!("{NAME}.gif")),b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff!\xf9\x04\x01\0\0\0\0,\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;").unwrap();
    let big = src.join(format!("{NAME}-big"));
    fs::create_dir(&big).unwrap();
    for i in 0..24 {
        pattern(&big.join(format!("{NAME}-{i}.bin")), 256 * 1024, i);
    }
    // Killed mid-import: chunks staged, file keys and source paths in writer.db.
    let gate = lab.gate("PUT", 3);
    let mut child = lab
        .cmd(
            "state",
            PASS,
            &["import", arg(&big), "--to", "/big", "--no-thumbs"],
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    gate.wait(&mut child);
    child.kill().unwrap();
    gate.release();
    child.wait().unwrap();
    scan("import killed");
    lab.run(
        "state",
        PASS,
        &["import", arg(&big), "--to", "/big", "--no-thumbs"],
        true,
    );
    lab.run("state", PASS, &["import", arg(&src), "--to", "/top"], true);
    scan("import");
    lab.run("state", PASS, &["sync"], true);
    scan("sync");
    let top = format!("/top/{NAME}-{THAI}");
    assert!(
        lab.run("state", PASS, &["ls", &top], true)
            .stdout
            .contains(NAME)
    );
    scan("ls");
    assert!(
        lab.run("state", PASS, &["find", THAI], true)
            .stdout
            .contains(NAME)
    );
    scan("find");
    lab.run("state", PASS, &["pin", "/"], true);
    scan("pin");
    // The Core pin consumer now dispatches bounded multi-file fetch batches.
    // Keep the kill at a real received-response boundary, not an obsolete GET count.
    let gate = lab
        .trace
        .as_ref()
        .unwrap()
        .gate("POST", "/v1/blobs/fetch-batch", 3);
    let mut pull = lab
        .cmd("state", PASS, &["pull"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    gate.wait(&mut pull);
    pull.kill().unwrap();
    gate.release();
    pull.wait().unwrap();
    scan("pull killed");
    lab.run("state", PASS, &["pull"], true);
    scan("pull");
    let dest = lab.path("restored");
    lab.run("state", PASS, &["get", &top, arg(&dest)], true);
    assert!(
        fs::read_to_string(dest.join(format!("{THAI}-{NAME}-0.txt")))
            .unwrap()
            .starts_with(BODY)
    );
    scan("get");
    lab.run("state", PASS, &["status"], true);
    lab.run("state", PASS, &["verify", "--deep"], true);
    scan("status, verify");
    let mut change = lab.cmd("state", PASS, &["passwd"]);
    checked(
        change.env("SSYNC_NEW_PASSWORD", NEW).output().unwrap(),
        true,
    );
    lab.run("state", NEW, &["sync"], true);
    scan("passwd");
    // Wrong password: refused, nothing printed, nothing in the state directory changes.
    let snapshot = |d: &Path| {
        let mut v: Vec<_> = fs::read_dir(d)
            .unwrap()
            .map(|e| {
                let p = e.unwrap().path();
                let m = p.symlink_metadata().unwrap();
                let bytes = if m.is_file() {
                    fs::read(&p).unwrap()
                } else {
                    vec![]
                };
                (p, bytes, m.modified().unwrap())
            })
            .collect();
        v.sort();
        v
    };
    let before = snapshot(&state);
    for (pw, args) in [
        (WRONG, &["ls", "/"][..]),
        (PASS, &["ls", "/"]),
        (WRONG, &["status"]),
    ] {
        let out = lab.run("state", pw, args, false);
        assert!(out.stderr.contains("wrong password"), "{}", out.stderr);
        for n in &needles {
            assert!(!out.stdout.contains(n) && !out.stderr.contains(n));
        }
    }
    assert_eq!(before, snapshot(&state));
    for db in ["store.db", "writer.db"] {
        let raw = rusqlite::Connection::open(state.join(db)).unwrap();
        assert!(
            raw.query_row("SELECT count(*) FROM sqlite_schema", [], |r| r
                .get::<_, i64>(0))
                .is_err(),
            "{db} readable without the key"
        );
    }
}

#[test]
fn read_commands_gracefully_cancel_rate_limit_backoff_on_sigint() {
    use std::os::unix::process::ExitStatusExt;
    use std::time::{Duration, Instant};

    let lab = Lab::traced();
    lab.init();
    let src = lab.path("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("a.txt"), b"first file").unwrap();
    fs::write(src.join("b.txt"), b"second file").unwrap();
    lab.run("writer", PASS, &["import", arg(&src), "--no-thumbs"], true);
    let trace = lab.trace.as_ref().unwrap();

    for (args, method, prefix, expected_err) in [
        (&["status"][..], "GET", "/v1/log/head", "status interrupted"),
        (
            &["scrub", "--status"][..],
            "GET",
            "/v1/stats",
            "scrub status interrupted",
        ),
        (&["verify"][..], "HEAD", "/v1/blobs/", "verify interrupted"),
    ] {
        trace.drain();
        let reached = trace.reject_429(method, prefix, 1, "rate_limited", 5);
        let child = lab
            .cmd("writer", PASS, args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        reached
            .recv_timeout(Duration::from_secs(10))
            .expect("command hit rate-limited endpoint");
        std::thread::sleep(Duration::from_millis(150));
        let sent = Instant::now();
        let pid = rustix::process::Pid::from_raw(child.id() as i32).unwrap();
        rustix::process::kill_process(pid, rustix::process::Signal::INT).unwrap();
        let output = child.wait_with_output().unwrap();
        let elapsed = sent.elapsed();

        // Distinguish graceful cancellation (normal exit code 1, no signal) from
        // normal OS SIGINT process termination (signal() == Some(SIGINT), code() == None).
        assert_eq!(
            output.status.signal(),
            None,
            "{args:?} was killed by signal instead of graceful cancellation: {:?}",
            output.status
        );
        assert_eq!(
            output.status.code(),
            Some(1),
            "{args:?}: {:?}",
            output.status
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "{args:?} waited out Retry-After instead of waking on SIGINT: {elapsed:?}"
        );
        let out = checked(output, false);
        assert!(
            out.stderr.contains("interrupt requested; cancelling"),
            "{args:?} stderr: {}",
            out.stderr
        );
        assert!(
            out.stderr.contains(expected_err),
            "{args:?} stderr: {}",
            out.stderr
        );
        if args == ["verify"] {
            assert!(
                !out.stderr.contains("bad\t") && !out.stdout.contains("verify files="),
                "interrupted verify must not record fake bad files: stdout={} stderr={}",
                out.stdout,
                out.stderr
            );
        }
        let hits = trace
            .drain()
            .into_iter()
            .filter(|(m, p)| m == method && p.starts_with(prefix))
            .count();
        assert_eq!(hits, 1, "{args:?} must not retry after SIGINT");
    }
}

#[test]
fn import_gracefully_cancels_upload_busy_backoff_on_sigint_and_resumes() {
    use std::os::unix::process::ExitStatusExt;
    use std::time::{Duration, Instant};

    let lab = Lab::traced();
    lab.init();
    let src = lab.path("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("a.bin"), b"acknowledged first blob").unwrap();
    fs::write(src.join("b.bin"), b"busy second blob").unwrap();
    let trace = lab.trace.as_ref().unwrap();
    trace.drain();

    // Let blob #1 succeed, then return 429 upload_busy (Retry-After: 5) on blob #2.
    let reached = trace.reject_429("PUT", "/v1/blobs/", 2, "upload_busy", 5);
    let args = ["import", arg(&src), "--jobs", "1", "--no-thumbs"];
    let child = lab
        .cmd("writer", PASS, &args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    reached
        .recv_timeout(Duration::from_secs(10))
        .expect("import hit busy PUT");
    std::thread::sleep(Duration::from_millis(150));
    let sent = Instant::now();
    let pid = rustix::process::Pid::from_raw(child.id() as i32).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::INT).unwrap();
    let output = child.wait_with_output().unwrap();
    let elapsed = sent.elapsed();

    assert_eq!(
        output.status.signal(),
        None,
        "import was killed by signal instead of graceful cancellation: {:?}",
        output.status
    );
    assert_eq!(output.status.code(), Some(1), "{:?}", output.status);
    assert!(
        elapsed < Duration::from_secs(3),
        "import waited out upload_busy Retry-After: {elapsed:?}"
    );
    let out = checked(output, false);
    assert!(
        out.stderr
            .contains("interrupt requested; stopping at a durable boundary"),
        "stderr: {}",
        out.stderr
    );
    assert!(
        out.stderr.contains("import interrupted; rerun to resume"),
        "stderr: {}",
        out.stderr
    );
    let reqs = trace.drain();
    let puts = reqs
        .iter()
        .filter(|(m, p)| m == "PUT" && p.starts_with("/v1/blobs/"))
        .count();
    let posts = reqs
        .iter()
        .filter(|(m, p)| m == "POST" && p == "/v1/log")
        .count();
    assert_eq!(puts, 2, "must not retry busy PUT after SIGINT");
    assert_eq!(posts, 0, "must not append log after interrupted PUT");
    assert_eq!(lab.server.store().stats().unwrap().blob_count, 1);

    // Rerun resumes: acknowledged blob #1 is verified with HEAD (not re-PUT),
    // blob #2 is uploaded, and one log record is appended.
    let resumed = lab.run("writer", PASS, &args, true);
    assert!(
        resumed.stdout.contains("files_acked=2"),
        "{}",
        resumed.stdout
    );
    let end = lab.server.store().stats().unwrap();
    assert_eq!((end.blob_count, end.log_head), (2, 1));
    assert_eq!(lab.server.store().call_count(CallKind::PutBlob), 2);
    assert_eq!(lab.server.store().call_count(CallKind::AppendLog), 1);

    lab.setup("reader", "join", PASS, true);
    let restored = lab.path("restored");
    lab.run("reader", PASS, &["get", "/", arg(&restored)], true);
    assert_eq!(
        fs::read(restored.join("a.bin")).unwrap(),
        b"acknowledged first blob"
    );
    assert_eq!(
        fs::read(restored.join("b.bin")).unwrap(),
        b"busy second blob"
    );
}

fn batch_tree(src: &Path) -> Vec<(String, Vec<u8>)> {
    fs::create_dir(src).unwrap();
    (0..6u8)
        .map(|i| {
            let data = vec![i; 200 + usize::from(i)];
            let name = format!("s{i}.bin");
            fs::write(src.join(&name), &data).unwrap();
            (name, data)
        })
        .collect()
}
fn count(reqs: &[(String, String)], method: &str, prefix: &str) -> usize {
    reqs.iter()
        .filter(|(m, p)| m == method && p.starts_with(prefix))
        .count()
}

/// `--batch-small` is explicit and experimental: without it no batch is sent; with it
/// the small sole chunks go in one batch request instead of one PUT each, byte-exact.
#[test]
fn import_batch_small_is_opt_in_and_restores_byte_exact() {
    for opt_in in [false, true] {
        let lab = Lab::traced();
        lab.init();
        let src = lab.path("src");
        let files = batch_tree(&src);
        let trace = lab.trace.as_ref().unwrap();
        trace.drain();
        let mut args = vec!["import", arg(&src), "--no-thumbs"];
        if opt_in {
            args.push("--batch-small");
        }
        lab.run("writer", PASS, &args, true);
        let reqs = trace.drain();
        let (batches, puts) = (
            count(&reqs, "POST", "/v1/blobs/batch"),
            count(&reqs, "PUT", "/v1/blobs/"),
        );
        if opt_in {
            assert_eq!((batches, puts), (1, 0), "{reqs:?}");
        } else {
            assert_eq!((batches, puts), (0, files.len()), "{reqs:?}");
        }
        lab.run("writer", PASS, &["sync"], true);
        let dest = lab.path("restored");
        lab.run("writer", PASS, &["get", "/", arg(&dest)], true);
        for (name, data) in &files {
            assert_eq!(&fs::read(dest.join(name)).unwrap(), data, "{name}");
        }
    }
}

/// A rate refusal of the batch is the server's answer: the run fails with it and
/// nothing is masked by fallback PUTs or published by a log append.
#[test]
fn import_batch_small_rate_refusal_is_not_masked_by_fallback() {
    let lab = Lab::traced();
    lab.init();
    let src = lab.path("src");
    batch_tree(&src);
    let trace = lab.trace.as_ref().unwrap();
    trace.drain();
    let _reached = trace.reject_429("POST", "/v1/blobs/batch", 1, "rate_limited", 60);
    let out = lab.run(
        "writer",
        PASS,
        &["import", arg(&src), "--no-thumbs", "--batch-small"],
        false,
    );
    assert!(
        out.stderr.contains("rate_limited") || out.stderr.contains("rate limit"),
        "{}",
        out.stderr
    );
    let reqs = trace.drain();
    assert_eq!(count(&reqs, "POST", "/v1/blobs/batch"), 1, "{reqs:?}");
    assert_eq!(
        count(&reqs, "PUT", "/v1/blobs/"),
        0,
        "fallback PUT: {reqs:?}"
    );
    assert_eq!(count(&reqs, "POST", "/v1/log"), 0, "append: {reqs:?}");
    assert_eq!(lab.server.store().stats().unwrap().blob_count, 0);
}

/// Configures a state directory whose stored origin is `url`, entirely over
/// MemoryRemote: no socket is ever opened. The real binary can then be pointed
/// at it via SSYNC_STATE.
fn strict_h2c_configured_state(root: &Path, name: &str, url: &str) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.to_str().unwrap().to_owned();
    let mem = ssync_net::MemoryRemote::new();
    let vault =
        ssync_core::Vault::open_with_remote(path.clone(), path, Box::new(mem.clone())).unwrap();
    let (_writer, key) =
        ssync_writer::Writer::create(&ssync_writer::ImportRetries::new(mem), PASS).unwrap();
    vault
        .configure(url.into(), "x".repeat(32), "dev".into())
        .unwrap();
    vault
        .unlock_with_recovery_key(key.to_text().to_string())
        .unwrap();
    drop(vault);
    dir
}

fn strict_h2c_spawn(state: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ssync"))
        .env("SSYNC_STATE", state)
        .env("SSYNC_PASSWORD", PASS)
        .env_remove("SSYNC_NEW_PASSWORD")
        .args(["--strict-h2c"])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// A configured command on a state whose stored origin is https:// must fail in
/// run() with the strict-h2c refusal before any network I/O (the sandbox denies
/// sockets, so any attempted connection would surface a different error).
#[test]
fn strict_h2c_configured_https_status_refused_before_io() {
    let root = TempDir::new().unwrap();
    let state = strict_h2c_configured_state(root.path(), "state", "https://example.invalid");
    let out = strict_h2c_spawn(&state, &["status"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        stderr.contains("--strict-h2c requires a configured http:// origin"),
        "refusal without the strict-h2c message: {stderr}"
    );
}

/// With --strict-h2c on a configured http:// origin, run() must forward the flag
/// past validation and complete a purely local command without any network use.
#[test]
fn strict_h2c_configured_http_local_command_succeeds() {
    let root = TempDir::new().unwrap();
    let state = strict_h2c_configured_state(root.path(), "state", "http://127.0.0.1:9");
    let out = strict_h2c_spawn(&state, &["ls"]);
    assert!(
        out.status.success(),
        "exit {}; stdout: {}; stderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!String::from_utf8_lossy(&out.stderr).contains("strict-h2c"));
}
