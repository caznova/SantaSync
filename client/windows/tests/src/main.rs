//! ssync-win-audit: fail-closed Windows integration audit of the real WPF app + daemon + testserver.
//!
//!   ssync-win-audit --app <Ssync.exe> --daemon <ssync-win-daemon.exe> [--drive S:] [--real-lock]
//!
//! Needs an interactive, pristine profile (`%LOCALAPPDATA%\sSync` and `SsyncApp` absent, drive letter
//! free) and WinFsp. The app is a Debug build, or ships the daemon beside it. Exit 0 only when every
//! required check passed exactly once; anything missing, unreadable or leaking canary bytes fails.
//! --real-lock requires an unlocked console and leaves the workstation locked.
mod portable;
#[cfg(windows)]
mod win;

const REAL_LOCK: &str = "autolock.real_screen_lock";

/// One missing verdict fails the audit; this list is the whole promise.
const REQUIRED: &[&str] = &[
    "pre.coverage_readable",
    "daemon.s_io",
    "daemon.folder_io",
    "daemon.unmount",
    "daemon.lock",
    "canary.after_daemon_lock",
    "app.started",
    "dacl.state_dir",
    "wda.locked",
    "app.unlock_automount",
    "dacl.prefs_dir",
    "app.s_read",
    "wda.unlocked",
    "autolock.screen_lock",
    "autolock.sleep",
    "canary.final",
    "scanner.selftest",
    REAL_LOCK,
];

fn required(real_lock: bool) -> &'static [&'static str] {
    &REQUIRED[..REQUIRED.len() - usize::from(!real_lock)]
}

fn main() {
    #[cfg(not(windows))]
    {
        let real_lock = std::env::args().skip(1).any(|a| a == "--real-lock");
        let required = required(real_lock);
        let mut v = portable::Verdicts::new(required);
        for id in required {
            v.fail(
                id,
                "not windows: this audit cannot pass off the Windows interactive session",
            );
        }
        print!("{}", v.report());
        std::process::exit(1);
    }
    #[cfg(windows)]
    {
        let v = run(&std::env::args().collect::<Vec<_>>());
        print!("{}", v.report());
        std::process::exit(if v.passed() { 0 } else { 1 });
    }
}

#[cfg(windows)]
mod audit {
    use crate::portable::{Canaries, Client, Verdicts, scan_root, wait_for};
    use crate::win;
    use serde_json::json;
    use std::{
        fs,
        io::Write,
        path::{Path, PathBuf},
        process::{Child, Command},
        time::Duration,
    };

    fn s_io(
        c: &mut Client,
        path: &str,
        mode: &str,
        tag: &str,
        k: &Canaries,
    ) -> Result<String, String> {
        macro_rules! serr {
            ($op:literal) => {
                |err: std::io::Error| format!("S: {}: {err}", $op)
            };
        }
        let root_text = format!("{path}\\");
        let root = Path::new(&root_text);
        let (file, dir, inner, renamed) = (
            root.join(format!("{tag}{}", k.file)),
            root.join(format!("{tag}{}", k.dir)),
            root.join(format!("{tag}{}", k.dir))
                .join(format!("{tag}{}", k.file)),
            root.join(format!("{tag}{}", k.renamed)),
        );
        fs::write(&file, &k.content).map_err(serr!("create+write"))?;
        if fs::read(&file).map_err(serr!("read"))? != k.content {
            return Err("S: readback differs from what was written".into());
        }
        fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .map_err(serr!("append"))?
            .write_all(b"tail\n")
            .map_err(serr!("append"))?;
        if fs::read(&file).map_err(serr!("read after append"))?
            != [&k.content[..], b"tail\n"].concat()
        {
            return Err("S: append lost or changed data".into());
        }
        fs::create_dir(&dir).map_err(serr!("mkdir"))?;
        fs::write(&inner, &k.content).map_err(serr!("write in subdir"))?;
        if fs::read_dir(&dir).map_err(serr!("list subdir"))?.count() != 1 {
            return Err("S: subdir listing is not the one file written".into());
        }
        fs::rename(&file, &renamed).map_err(serr!("rename"))?;
        if file.exists()
            || fs::read(&renamed).map_err(serr!("read renamed"))?
                != [&k.content[..], b"tail\n"].concat()
        {
            return Err("S: rename did not move the data".into());
        }
        fs::remove_file(&inner).map_err(serr!("delete"))?;
        if inner.exists() {
            return Err("S: deleted file still listed".into());
        }
        c.call("flush_uploads", json!({}))?;
        c.call("unmount", json!({}))?;
        if root.exists() {
            return Err("drive still present after unmount".into());
        }
        c.call("mount", json!({"mount_mode":mode,"mount_path":path}))?;
        // Read after a remount: the bytes came back through the vault, not a staging file.
        if fs::read(&renamed).map_err(serr!("read after remount"))?
            != [&k.content[..], b"tail\n"].concat()
        {
            return Err("S: content changed across unmount/remount".into());
        }
        c.call("unmount", json!({}))?;
        Ok(
            "create/write/read/append/mkdir/rename/delete/flush_uploads + roundtrip across remount"
                .into(),
        )
    }

    /// Every root fully read and no needle anywhere; labels only, never canary bytes.
    fn scan(roots: &[(&str, &Path)], k: &Canaries) -> Result<String, String> {
        let (mut seen, mut bad) = (Vec::new(), Vec::new());
        for (label, root) in roots {
            let s = scan_root(root, &k.needles);
            seen.push(format!("{label}: {} files/{} bytes", s.files, s.bytes));
            bad.extend(s.findings.into_iter().chain(s.unreadable));
        }
        let seen = format!("{} roots; {}", roots.len(), seen.join(", "));
        if bad.is_empty() {
            Ok(format!("{seen}: no canary, full coverage"))
        } else {
            let n = bad.len();
            bad.truncate(20);
            Err(format!("{seen}: {n} problem(s): {}", bad.join(" | ")))
        }
    }

    fn wda(pid: u32) -> Result<String, String> {
        // IME windows are WPF's own hidden-by-convention helpers, not content windows.
        let wins: Vec<_> = win::windows_of(pid)
            .into_iter()
            .filter(|w| {
                win::visible(*w) && !win::title(*w).is_empty() && win::title(*w) != "Default IME"
            })
            .collect();
        if wins.is_empty() {
            return Err("no visible window to inspect".into());
        }
        let bad: Vec<String> = wins
            .iter()
            .filter_map(|w| match win::affinity(*w) {
                Some(win::EXCLUDE_FROM_CAPTURE) => None,
                other => Some(format!("0x{w:x}='{}' affinity {other:?}", win::title(*w))),
            })
            .collect();
        if bad.is_empty() {
            Ok(format!(
                "{} visible window(s) WDA_EXCLUDEFROMCAPTURE",
                wins.len()
            ))
        } else {
            Err(format!("unprotected: {}", bad.join("; ")))
        }
    }

    fn unlock(main: isize, password: &str, drive: &Path) -> Result<String, String> {
        if !win::foreground(main) {
            return Err("SetForegroundWindow refused; run the audit from the interactive session's foreground".into());
        }
        std::thread::sleep(Duration::from_millis(500));
        win::alt(0x50); // Alt+P: the "_Password" label's access key focuses the password box
        std::thread::sleep(Duration::from_millis(200));
        win::type_text(password);
        win::enter();
        if !wait_for(Duration::from_secs(90), || drive.exists()) {
            return Err("drive did not appear after typing the password".into());
        }
        Ok("password typed through the UI, drive auto-mounted".into())
    }

    fn autolock(pid: u32, signal: (u32, u32), drive: &Path, label: &str) -> Result<String, String> {
        let hwnd = win::windows_of(pid)
            .into_iter()
            .find(|w| win::title(*w) == "SsyncSessionMonitor")
            .ok_or("SsyncSessionMonitor window not found")?;
        if !win::post(hwnd, signal.0, signal.1 as usize) {
            return Err("PostMessage refused".into());
        }
        if !wait_for(Duration::from_secs(30), || !drive.exists()) {
            return Err("drive still mounted 30 s after the signal".into());
        }
        std::thread::sleep(Duration::from_millis(1500));
        if drive.exists() {
            return Err("drive came back after locking".into());
        }
        Ok(format!(
            "{label} delivered to the session monitor window, drive unmounted"
        ))
    }

    fn selftest(temp: &Path) -> Result<String, String> {
        let (m8, m16, mname) = (
            crate::portable::hex(12),
            crate::portable::hex(12),
            crate::portable::hex(12),
        );
        let pid = std::process::id();
        let f8 = temp.join(format!("ssync-audit-selftest-u8-{pid}.tmp"));
        let f16 = temp.join(format!("ssync-audit-selftest-u16-{pid}.tmp"));
        let fname = temp.join(format!("ssync-audit-selftest-name-{mname}-{pid}.tmp"));
        let plant = |file: &Path, tail: Vec<u8>| -> std::io::Result<()> {
            fs::write(file, vec![b'.'; crate::portable::CHUNK - 3])?;
            fs::OpenOptions::new()
                .append(true)
                .open(file)?
                .write_all(&tail)
        };
        plant(&f8, m8.as_bytes().to_vec()).map_err(|e| e.to_string())?;
        plant(
            &f16,
            m16.encode_utf16().flat_map(|u| u.to_le_bytes()).collect(),
        )
        .map_err(|e| e.to_string())?;
        fs::write(&fname, b"filler").map_err(|e| e.to_string())?;
        let needles = [
            ("selftest-u8".to_string(), m8.clone()),
            ("selftest-u16".to_string(), m16.clone()),
            ("selftest-name".to_string(), mname.clone()),
        ];
        let hit = scan_root(temp, &needles);
        for f in [&f8, &f16, &fname] {
            fs::remove_file(f).map_err(|e| e.to_string())?;
        }
        let again = scan_root(temp, &needles);
        let labels = ["selftest-u8", "selftest-u16", "selftest-name"];
        let clean = hit
            .findings
            .iter()
            .all(|f| !f.contains(&m8) && !f.contains(&m16) && !f.contains(&mname));
        if hit.unreadable.is_empty()
            && hit.findings.len() == 3
            && labels
                .iter()
                .all(|l| hit.findings.iter().any(|f| f.contains(*l)))
            && clean
            && again.ok()
        {
            Ok("scanner found and then lost the planted UTF-8, UTF-16 and filename markers".into())
        } else {
            Err(format!(
                "scanner selftest: first pass {} finding(s)/{} unreadable (clean={clean}), second pass ok={}",
                hit.findings.len(),
                hit.unreadable.len(),
                again.ok()
            ))
        }
    }

    pub fn run(args: &[String]) -> Verdicts {
        let real_lock = args.iter().skip(1).any(|a| a == "--real-lock");
        let mut v = Verdicts::new(crate::required(real_lock));
        macro_rules! bail {
            ($($t:tt)*) => {{
                v.abort(format!($($t)*));
                return v;
            }};
        }
        let arg = |k: &str| {
            args.iter()
                .position(|a| a == k)
                .and_then(|i| args.get(i + 1).cloned())
        };
        let app = PathBuf::from(arg("--app").unwrap_or_default());
        let daemon = PathBuf::from(arg("--daemon").unwrap_or_default());
        let drive = arg("--drive").unwrap_or_else(|| "S:".into());
        let [letter, b':'] = drive.as_bytes() else {
            bail!("expected a drive letter such as S:");
        };
        if !app.is_file() || !daemon.is_file() || !letter.is_ascii_alphabetic() {
            bail!(
                "usage: ssync-win-audit --app <Ssync.exe> --daemon <ssync-win-daemon.exe> [--drive S:] [--real-lock]"
            );
        }
        let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) else {
            bail!("%LOCALAPPDATA% unset")
        };
        let Some(temp) = std::env::var_os("TEMP").map(PathBuf::from) else {
            bail!("%TEMP% unset")
        };
        let state = local.join("sSync");
        let prefs = local.join("SsyncApp");
        let explorer = local.join("Microsoft").join("Windows").join("Explorer");
        let drive_text = format!("{drive}\\");
        let drive_path = Path::new(&drive_text);
        let k = Canaries::new();
        let cold: &[(&str, &Path)] = &[("TEMP", &temp), ("Explorer caches", &explorer)];
        let all: &[(&str, &Path)] = &[
            ("LocalAppData/sSync", &state),
            ("LocalAppData/SsyncApp", &prefs),
            ("TEMP", &temp),
            ("Explorer caches", &explorer),
        ];
        let state_only: &[(&str, &Path)] = &[
            ("LocalAppData/sSync", &state),
            ("TEMP", &temp),
            ("Explorer caches", &explorer),
        ];
        let baseline = scan(cold, &k);
        if let Err(e) = &baseline {
            v.fail("pre.coverage_readable", e);
            bail!("TEMP / Explorer caches unreadable before the audit ran: {e}");
        }
        v.pass("pre.coverage_readable", baseline.unwrap());
        if let Err(e) = win::console_unlocked() {
            bail!("console not unlocked: {e}");
        }
        if state.exists() || prefs.exists() || drive_path.exists() {
            bail!(
                "profile not pristine: {}{}{} must be absent",
                state.display(),
                if prefs.exists() { ", SsyncApp" } else { "" },
                if drive_path.exists() {
                    format!(", {drive} in use")
                } else {
                    String::new()
                }
            );
        }

        let server = match ssync_testserver::TestServer::start() {
            Ok(s) => s,
            Err(e) => bail!("testserver: {e}"),
        };
        let mut c = match Client::spawn(&daemon, &[]) {
            Ok(c) => c,
            Err(e) => bail!("daemon: {e}"),
        };
        let cfg = json!({"url":server.url(),"token":ssync_testserver::TEST_TOKEN,"device_name":"audit device","password":k.password});
        if let Err(e) = c
            .call("probe_server", cfg.clone())
            .and_then(|_| c.call("init_vault", cfg.clone()))
            .and_then(|_| c.call("mount", json!({"mount_mode":"drive","mount_path":drive})))
        {
            v.fail("daemon.s_io", format!("setup: {e}"));
            bail!("vault setup: {e}");
        }
        v.record("daemon.s_io", s_io(&mut c, &drive, "drive", "", &k));
        // Folder mount: the daemon rejects any mount point inside its state dir (checked_dir) and
        // needs the directory absent; %LOCALAPPDATA% is outside every scan root.
        let folder = local.join("audit-folder").to_string_lossy().into_owned();
        v.record(
            "daemon.folder_io",
            c.call("mount", json!({"mount_mode":"folder","mount_path":folder}))
                .and_then(|_| s_io(&mut c, &folder, "folder", "folder-", &k)),
        );
        let status = c.call("status", json!({}));
        v.record(
            "daemon.unmount",
            match &status {
                Ok(s) if s["mounted"] == false && !drive_path.exists() => {
                    Ok("unmounted; status.mounted=false, drive absent".into())
                }
                Ok(s) => Err(format!("status says mounted={}", s["mounted"])),
                Err(e) => Err(e.clone()),
            },
        );
        let lock: Result<String, String> = match c
            .call("lock", json!({}))
            .and_then(|_| c.call("status", json!({})))
        {
            Ok(s) if s["vault_state"] == "locked" && !drive_path.exists() => {
                Ok("vault_state=locked, drive absent".into())
            }
            Ok(s) => Err(format!("vault_state={}", s["vault_state"])),
            Err(e) => Err(e),
        };
        // One verdict for the whole check: a shutdown failure must not clobber the recorded result.
        let lock = match (lock, c.shutdown()) {
            (Ok(ok), Ok(())) => Ok(ok),
            (Ok(_), Err(e)) => Err(format!("after lock: {e}")),
            (Err(e), _) => Err(e),
        };
        v.record("daemon.lock", lock);
        v.record("canary.after_daemon_lock", scan(state_only, &k));

        let mut child: Child = match Command::new(&app)
            .env("SSYNC_WIN_DAEMON", &daemon)
            .current_dir(app.parent().unwrap_or(Path::new(".")))
            .spawn()
        {
            Ok(c) => c,
            Err(e) => bail!("app: {e}"),
        };
        let pid = child.id();
        let started = wait_for(Duration::from_secs(60), || {
            win::windows_of(pid).iter().any(|w| win::visible(*w))
        });
        let main = win::windows_of(pid).into_iter().find(|w| win::visible(*w));
        v.record("app.started", match (started, main) {
            (true, Some(m)) => Ok(format!("pid {pid}, main window 0x{m:x}")),
            _ => Err("no visible window within 60 s (a Release build without ssync-win-daemon.exe beside Ssync.exe shows a dialog and exits)".into()),
        });
        let Some(main) = main else {
            win::terminate(&mut child);
            bail!("app window never appeared")
        };
        v.record("dacl.state_dir", win::owner_only(&state));
        v.record("wda.locked", wda(pid));
        v.record(
            "app.unlock_automount",
            unlock(main, &k.password, drive_path),
        );
        // The app saves its preferences (PrivateDirectory.Ensure on SsyncApp) only once the mount RPC
        // has returned to it, i.e. after the drive is already visible: wait for that, never skip.
        wait_for(Duration::from_secs(15), || prefs.exists());
        v.record("dacl.prefs_dir", win::owner_only(&prefs));
        v.record(
            "app.s_read",
            match fs::read(drive_path.join(&k.renamed)) {
                Ok(b) if b == [&k.content[..], b"tail\n"].concat() => {
                    Ok("canary file read byte-exact through the app-mounted drive".into())
                }
                Ok(_) => Err("content differs".into()),
                Err(e) => Err(format!("read through app mount: {e}")),
            },
        );
        v.record("wda.unlocked", wda(pid));
        v.record(
            "autolock.screen_lock",
            autolock(pid, win::SESSION_LOCK, drive_path, "WTS_SESSION_LOCK"),
        );
        if v.ok("autolock.screen_lock") {
            v.record(
                "autolock.sleep",
                unlock(main, &k.password, drive_path).and_then(|_| {
                    Command::new("explorer.exe")
                        .arg(format!("{drive}\\"))
                        .spawn()
                        .map_err(|e| format!("explorer: {e}"))?;
                    std::thread::sleep(Duration::from_secs(3));
                    autolock(
                        pid,
                        win::SLEEP,
                        drive_path,
                        "PBT_APMSUSPEND with Explorer on the drive",
                    )
                }),
            );
        } else {
            v.fail(
                "autolock.sleep",
                "skipped: the vault was never re-locked by the screen-lock signal",
            );
        }
        if real_lock {
            let result = if crate::REQUIRED
                .iter()
                .take_while(|&&id| id != "canary.final")
                .all(|id| v.ok(id))
            {
                unlock(main, &k.password, drive_path).and_then(|_| {
                    std::thread::sleep(Duration::from_secs(1));
                    win::real_lock(
                        &mut child,
                        &drive,
                        1 << (letter.to_ascii_uppercase() - b'A'),
                    )
                })
            } else {
                Err("skipped: an earlier interactive check failed".into())
            };
            v.record(crate::REAL_LOCK, result);
        }
        win::terminate(&mut child);
        std::thread::sleep(Duration::from_secs(5)); // the app's daemon locks and exits on stdin EOF
        v.record("canary.final", scan(all, &k));
        v.record("scanner.selftest", selftest(&temp));
        v
    }
}

#[cfg(windows)]
use audit::run;
