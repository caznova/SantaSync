//! Foundation slice tests for the managed store format: the explicit
//! `init-managed` CLI against temporary synthetic fixtures, and the v1
//! server's refusal to reopen a managed directory.

#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_ssync-server");
const TOKEN: &str = "_in-process-TestBearer_0123456789_-abcdefghijklmnopqrstuvwxyz";

fn run_init(path: &Path) -> std::process::Output {
    Command::new(BIN)
        .args(["init-managed", "--data-dir"])
        .arg(path)
        .output()
        .expect("cannot run ssync-server")
}

fn stderr_of(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// A synthetic version 1 vault fixture.
fn v1_fixture(base: &Path, name: &str) -> PathBuf {
    let path = base.join(name);
    fs::create_dir(&path).unwrap();
    fs::write(path.join("journal"), b"v1 journal bytes").unwrap();
    fs::write(path.join("LOCK"), b"ssync-data 1\n").unwrap();
    fs::create_dir(path.join("blobs")).unwrap();
    path
}

#[test]
fn cli_inits_a_previously_absent_directory() {
    let base = tempfile::tempdir().unwrap();
    let path = base.path().join("parents/child/store");
    let output = run_init(&path);
    assert!(output.status.success(), "stderr: {}", stderr_of(&output));
    assert!(String::from_utf8_lossy(&output.stdout).contains("managed format 1"));
    assert_eq!(fs::read(path.join("format")).unwrap(), b"ssync-managed 1\n");
    assert_eq!(ssync_server::managed::validate(&path).unwrap(), 1);

    // Reopening the same store with init-managed refuses: the path is no
    // longer absent, and nothing is ever converted in place.
    let again = run_init(&path);
    assert!(!again.status.success());
    assert!(stderr_of(&again).contains("refusing"));
    assert_eq!(fs::read(path.join("format")).unwrap(), b"ssync-managed 1\n");
}

#[test]
fn cli_refuses_existing_empty_and_v1_directories() {
    let base = tempfile::tempdir().unwrap();

    // An existing empty directory is refused and left without a marker.
    let empty = base.path().join("empty");
    fs::create_dir(&empty).unwrap();
    let output = run_init(&empty);
    assert!(!output.status.success());
    assert!(stderr_of(&output).contains("never converts"));
    assert!(!empty.join("format").try_exists().unwrap());

    // A legacy v1 vault is refused with its contents unchanged.
    let v1 = v1_fixture(base.path(), "v1");
    let output = run_init(&v1);
    assert!(!output.status.success());
    assert!(stderr_of(&output).contains("never converts"));
    assert_eq!(fs::read(v1.join("journal")).unwrap(), b"v1 journal bytes");
    assert!(!v1.join("format").try_exists().unwrap());
}

#[tokio::test]
async fn v1_server_refuses_to_reopen_a_managed_directory() {
    let base = tempfile::tempdir().unwrap();
    let path = base.path().join("store");
    ssync_server::managed::init(&path).unwrap();

    // Startup, verify and recover all share the v1 shape check: none of them
    // may open a directory carrying the reserved format marker.
    let policy: ssync_server::Policy = ssync_server::Tokens::new([TOKEN]).unwrap().into();
    let error = match ssync_server::Server::bind_with_ops(
        &path,
        "127.0.0.1:0".parse().unwrap(),
        policy,
        Default::default(),
        Default::default(),
        |_| Ok(()),
    )
    .await
    {
        Ok(_) => panic!("v1 server must refuse to open a managed directory"),
        Err(error) => error,
    };
    let rendered = format!("{error:#}");
    assert!(rendered.contains("managed format"), "{rendered}");

    let error = ssync_server::verify_with_options(&path, false);
    assert!(!error, "verify must refuse a managed directory");
}
