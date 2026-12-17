//! Whole-test supervision for kernel-mount tests.
//!
//! A mount test re-runs itself (`--exact`) in a child test process that leads a new
//! process group and works only inside a fresh fixture root created here. The parent
//! enforces a hard deadline, kills only that process group, force-unmounts only mount
//! points inside its own root, and removes the root once the child passed and nothing
//! is left mounted or running. Failed roots are retained for investigation.
use super::spawn_raw;
use rustix::io::Errno;
use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, kill_process_group, test_kill_process_group, waitid,
};
use std::{
    fs,
    io::{Read, Seek, Write},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

const ROOT_ENV: &str = "SSYNC_MOUNT_TEST_ROOT";
const NAME_ENV: &str = "SSYNC_MOUNT_TEST_NAME";
const ROOT_PREFIX: &str = "ssync-mount-test-";
const TEST_LIMIT: Duration = Duration::from_secs(120);
const HELPER_LIMIT: Duration = Duration::from_secs(10);

/// Returns the fixture root when running as the supervised child. In the default
/// (parent) run it supervises the child, panics unless it passed with complete
/// cleanup, and returns `None`.
pub(crate) fn mount_fixture(module: &str, test: &str) -> Option<PathBuf> {
    let name = match module.split_once("::") {
        Some((_, rest)) => format!("{rest}::{test}"),
        None => test.to_owned(),
    };
    if let Some(root) = std::env::var_os(ROOT_ENV) {
        assert_eq!(
            std::env::var(NAME_ENV).as_deref(),
            Ok(name.as_str()),
            "{ROOT_ENV} is reserved for the mount-test supervisor"
        );
        let root = PathBuf::from(root);
        assert!(
            root.is_absolute()
                && root
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(ROOT_PREFIX))
                && fs::read_dir(&root).unwrap().next().is_none(),
            "{} is not a fresh supervisor root",
            root.display()
        );
        return Some(root);
    }
    let root = tempfile::Builder::new()
        .prefix(ROOT_PREFIX)
        .tempdir()
        .unwrap()
        .keep()
        .canonicalize()
        .unwrap();
    let log = root.with_extension("log");
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", &name, "--nocapture", "--test-threads=1"])
        .env(ROOT_ENV, &root)
        .env(NAME_ENV, &name);
    let report = supervise(command, &root, &log, TEST_LIMIT);
    let output = fs::read_to_string(&log).unwrap_or_default();
    if report.passed() {
        eprintln!("--- supervised {name}: {report:?} ---\n{output}");
        let _ = fs::remove_file(&log);
        None
    } else {
        panic!(
            "supervised mount test {name} failed: {report:?}\n--- child log {} ---\n{output}",
            log.display()
        );
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct Report {
    pub status: Option<ExitStatus>,
    pub timed_out: bool,
    pub group_survivors: bool,
    pub group_cleared: bool,
    pub mount_table_failed: bool,
    pub leftover_mounts: Vec<PathBuf>,
    pub unmount_failures: Vec<PathBuf>,
    pub root_removed: bool,
}
impl Report {
    pub fn passed(&self) -> bool {
        self.status.is_some_and(|s| s.success())
            && !self.timed_out
            && !self.group_survivors
            && self.group_cleared
            && !self.mount_table_failed
            && self.leftover_mounts.is_empty()
            && self.root_removed
    }
}

/// Runs `command` as the leader of a new process group with output in `log`, then
/// cleans up only what this run owns: that process group and mounts under `root`.
pub(crate) fn supervise(mut command: Command, root: &Path, log: &Path, limit: Duration) -> Report {
    let out = fs::File::create(log).unwrap();
    let mut child = spawn_raw(
        command
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(out.try_clone().unwrap())
            .stderr(out),
    )
    .unwrap();
    let pgid = Pid::from_child(&child);
    // The leader stays unreaped until the group is empty, so its pid (and therefore
    // the group id) cannot be recycled for an unrelated process while we signal it.
    let exited = wait_unreaped(pgid, limit);
    let timed_out = !exited;
    if timed_out {
        note(
            log,
            &format!("hard limit {limit:?} reached; killing process group {pgid:?}"),
        );
    }
    // Unmount while a still-running daemon can answer, then again after the kill.
    let mut mount_table_failed = false;
    let mut leftover_mounts = owned_mounts(root, &mut mount_table_failed);
    let mut unmount_failures = force_unmount(&leftover_mounts, log);
    let group_survivors = signal_group(pgid);
    let group_cleared = wait_group_empty(pgid, HELPER_LIMIT);
    let status = if exited || wait_unreaped(pgid, HELPER_LIMIT) {
        child.try_wait().ok().flatten()
    } else {
        None
    };
    let remaining = owned_mounts(root, &mut mount_table_failed);
    unmount_failures.extend(force_unmount(&remaining, log));
    for mount in remaining {
        if !leftover_mounts.contains(&mount) {
            leftover_mounts.push(mount);
        }
    }
    let still_mounted = !owned_mounts(root, &mut mount_table_failed).is_empty();
    let passed = status.is_some_and(|s| s.success())
        && !timed_out
        && !group_survivors
        && group_cleared
        && !mount_table_failed
        && leftover_mounts.is_empty();
    // remove_dir_all would descend into a live mount, so only an unmounted root is removed.
    let root_removed = passed && !still_mounted && fs::remove_dir_all(root).is_ok();
    if !root_removed {
        note(log, &format!("retaining fixture root {}", root.display()));
    }
    reap_detached(child);
    Report {
        status,
        timed_out,
        group_survivors,
        group_cleared,
        mount_table_failed,
        leftover_mounts,
        unmount_failures,
        root_removed,
    }
}

fn note(log: &Path, message: &str) {
    if let Ok(mut f) = fs::OpenOptions::new().append(true).open(log) {
        let _ = writeln!(f, "supervisor: {message}");
    }
}

fn wait_unreaped(pid: Pid, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG;
        match waitid(WaitId::Pid(pid), options) {
            Ok(Some(_)) => return true,
            Ok(None) | Err(Errno::INTR) => (),
            Err(error) => panic!("waitid {pid:?}: {error}"),
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// SIGKILLs the owned group. Returns whether any live member was still present.
fn signal_group(pgid: Pid) -> bool {
    match kill_process_group(pgid, Signal::KILL) {
        Ok(()) => true,
        // Darwin reports EPERM when only the unreaped (zombie) leader remains.
        Err(Errno::SRCH | Errno::PERM) => false,
        Err(error) => panic!("kill group {pgid:?}: {error}"),
    }
}

fn wait_group_empty(pgid: Pid, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        match test_kill_process_group(pgid) {
            Err(Errno::SRCH | Errno::PERM) => return true,
            _ if Instant::now() >= deadline => return false,
            _ => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// A leader stuck in the kernel after SIGKILL is left to a detached reaper thread
/// so the supervisor itself stays bounded.
fn reap_detached(mut child: Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

/// Runs a helper with output captured to an anonymous file, bounded by `limit`.
pub(crate) fn run_bounded(command: &mut Command, limit: Duration) -> Option<(ExitStatus, String)> {
    let mut out = tempfile::tempfile().unwrap();
    let mut child = spawn_raw(
        command
            .stdin(Stdio::null())
            .stdout(out.try_clone().unwrap())
            .stderr(Stdio::null()),
    )
    .unwrap();
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            reap_detached(child);
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut text = String::new();
    out.rewind().unwrap();
    out.read_to_string(&mut text).unwrap();
    Some((status, text))
}

pub(crate) fn mount_table() -> Option<String> {
    run_bounded(&mut Command::new("/sbin/mount"), HELPER_LIMIT)
        .filter(|(status, _)| status.success())
        .map(|(_, table)| table)
}

/// Mount points under `root` (component-wise), deepest first.
pub(crate) fn mounts_under(table: &str, root: &Path) -> Vec<PathBuf> {
    let mut mounts: Vec<PathBuf> = table
        .lines()
        .filter_map(|l| l.split_once(" on ")?.1.rsplit_once(" (").map(|(p, _)| p))
        .map(PathBuf::from)
        .filter(|p| p.starts_with(root) && p != root)
        .collect();
    mounts.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    mounts.dedup();
    mounts
}

fn owned_mounts(root: &Path, failed: &mut bool) -> Vec<PathBuf> {
    match mount_table() {
        Some(table) => mounts_under(&table, root),
        None => {
            *failed = true;
            vec![]
        }
    }
}

fn force_unmount(mounts: &[PathBuf], log: &Path) -> Vec<PathBuf> {
    let mut failed = vec![];
    for mount in mounts {
        note(log, &format!("force-unmounting owned {}", mount.display()));
        let ok = run_bounded(
            Command::new("/sbin/umount").arg("-f").arg(mount),
            HELPER_LIMIT,
        )
        .is_some_and(|(s, _)| s.success());
        if !ok {
            failed.push(mount.clone());
        }
    }
    failed
}

#[test]
fn mounts_under_matches_only_the_owned_root() {
    let root = Path::new("/private/var/folders/x/T/ssync-mount-test-abc");
    let table = "\
/dev/disk3s1s1 on / (apfs, sealed, local, read-only, journaled)
127.0.0.1:/f00 on /private/var/folders/x/T/ssync-mount-test-abc/drive (nfs, nodev, nosuid, mounted by aof)
127.0.0.1:/f01 on /private/var/folders/x/T/ssync-mount-test-abc/a b (c)/deep (nfs, nobrowse)
127.0.0.1:/f02 on /private/var/folders/x/T/ssync-mount-test-abcdef/drive (nfs)
127.0.0.1:/f03 on /private/var/folders/x/T/ssync-mount-test-abc (nfs)
127.0.0.1:/f04 on /Volumes/user-share (nfs)
map auto_home on /System/Volumes/Data/home (autofs, automounted, nobrowse)";
    assert_eq!(
        mounts_under(table, root),
        [root.join("a b (c)/deep"), root.join("drive"),]
    );
}

#[test]
fn bounded_helper_is_killed_at_limit() {
    let start = Instant::now();
    assert!(
        run_bounded(
            Command::new("/bin/sleep").arg("30"),
            Duration::from_millis(200)
        )
        .is_none()
    );
    assert!(start.elapsed() < Duration::from_secs(3));
    let (status, out) = run_bounded(
        Command::new("/bin/echo").arg("table"),
        Duration::from_secs(5),
    )
    .unwrap();
    assert!(status.success());
    assert_eq!(out, "table\n");
}

fn synthetic_root() -> (PathBuf, PathBuf) {
    let root = tempfile::Builder::new()
        .prefix("ssync-supervise-synthetic-")
        .tempdir()
        .unwrap()
        .keep()
        .canonicalize()
        .unwrap();
    let log = root.with_extension("log");
    (root, log)
}

/// The orphan is reparented to launchd once its group is killed; allow it to be reaped.
fn gone(pid: i32) -> bool {
    let pid = Pid::from_raw(pid).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while rustix::process::test_kill_process(pid).is_ok() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

#[test]
fn passing_run_removes_its_root_and_log_is_written() {
    let (root, log) = synthetic_root();
    fs::write(root.join("vault-state"), b"synthetic").unwrap();
    let mut command = Command::new("/bin/sh");
    command.args(["-c", "echo child-ran"]);
    let report = supervise(command, &root, &log, Duration::from_secs(10));
    assert!(report.passed(), "{report:?}");
    assert!(!root.exists());
    assert!(fs::read_to_string(&log).unwrap().contains("child-ran"));
    fs::remove_file(&log).unwrap();
}

#[test]
fn failing_run_retains_its_root() {
    let (root, log) = synthetic_root();
    let report = supervise(
        Command::new("/usr/bin/false"),
        &root,
        &log,
        Duration::from_secs(10),
    );
    assert!(!report.passed());
    assert!(!report.timed_out && !report.group_survivors && report.group_cleared);
    assert!(!report.root_removed && root.is_dir());
    assert!(
        fs::read_to_string(&log)
            .unwrap()
            .contains("retaining fixture root")
    );
    fs::remove_dir_all(&root).unwrap();
    fs::remove_file(&log).unwrap();
}

#[test]
fn hung_run_is_killed_with_its_group_but_not_siblings() {
    let (root, log) = synthetic_root();
    let pids = root.join("pids");
    // Outside the supervised group: must survive.
    let mut sibling = spawn_raw(Command::new("/bin/sleep").arg("30")).unwrap();
    let mut command = Command::new("/bin/sh");
    command.arg("-c").arg(format!(
        "/bin/sleep 60 & echo $! > '{p}.tmp'; mv '{p}.tmp' '{p}'; wait",
        p = pids.display()
    ));
    let start = Instant::now();
    let report = supervise(command, &root, &log, Duration::from_millis(500));
    assert!(
        start.elapsed() < Duration::from_secs(8),
        "{:?}",
        start.elapsed()
    );
    assert!(report.timed_out && report.group_survivors && report.group_cleared);
    assert!(!report.passed() && root.is_dir());
    let grandchild: i32 = fs::read_to_string(&pids).unwrap().trim().parse().unwrap();
    assert!(gone(grandchild), "grandchild {grandchild} survived");
    assert!(
        sibling.try_wait().unwrap().is_none(),
        "sibling was signalled"
    );
    sibling.kill().unwrap();
    sibling.wait().unwrap();
    assert!(fs::read_to_string(&log).unwrap().contains("hard limit"));
    fs::remove_dir_all(&root).unwrap();
    fs::remove_file(&log).unwrap();
}

#[test]
fn orphaned_group_member_fails_an_otherwise_passing_run() {
    let (root, log) = synthetic_root();
    let pids = root.join("pids");
    let mut command = Command::new("/bin/sh");
    command.arg("-c").arg(format!(
        "/bin/sleep 60 </dev/null >/dev/null 2>&1 & echo $! > '{}'",
        pids.display()
    ));
    let report = supervise(command, &root, &log, Duration::from_secs(10));
    assert!(report.status.is_some_and(|s| s.success()));
    assert!(report.group_survivors && report.group_cleared && !report.passed());
    let orphan: i32 = fs::read_to_string(&pids).unwrap().trim().parse().unwrap();
    assert!(gone(orphan), "orphan {orphan} survived");
    fs::remove_dir_all(&root).unwrap();
    fs::remove_file(&log).unwrap();
}
