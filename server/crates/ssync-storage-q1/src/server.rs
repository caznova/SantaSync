//! Disposable server subprocess on loopback with a synthetic data directory.
use anyhow::{Context, Result, bail, ensure};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::SocketAddr,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

pub const USER_TOKEN: &str = "q1-user-token-aaaaaaaaaaaaaaaaaaaaaaaaa";
pub const GC_TOKEN: &str = "q1-gc-operator-token-bbbbbbbbbbbbbbbbbbbb";

pub struct Server {
    pub bin: PathBuf,
    pub data: PathBuf,
    pub ops_file: PathBuf,
    child: Option<Child>,
    pub addr: Option<SocketAddr>,
    pub log: PathBuf,
    starts: u32,
}

impl Server {
    /// `work` must be a private, disposable directory. The data directory is
    /// `work/data`; operator file and logs are siblings outside it.
    pub fn new(bin: &Path, work: &Path) -> Result<Self> {
        let ops_file = work.join("gc-operators");
        std::fs::write(&ops_file, format!("{GC_TOKEN}\n"))?;
        Ok(Self {
            bin: bin.to_owned(),
            data: work.join("data"),
            ops_file,
            child: None,
            addr: None,
            log: work.join("server.log"),
            starts: 0,
        })
    }

    pub fn start(&mut self) -> Result<SocketAddr> {
        ensure!(self.child.is_none(), "server already running");
        self.starts += 1;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)?;
        writeln!(&log, "=== start {} ===", self.starts)?;
        let mut child = Command::new(&self.bin)
            .env_remove("SSYNC_TOKENS_FILE")
            .env_remove("SSYNC_NAMED_TOKENS_FILE")
            .env("SSYNC_TOKENS", format!("{USER_TOKEN},{GC_TOKEN}"))
            .arg("--data-dir")
            .arg(&self.data)
            .args(["--listen", "127.0.0.1:0", "--enable-scrub", "--enable-gc"])
            .arg("--gc-operators-file")
            .arg(&self.ops_file)
            .stdout(Stdio::piped())
            .stderr(log)
            .spawn()
            .with_context(|| format!("cannot spawn {}", self.bin.display()))?;
        let mut first = String::new();
        let mut out = BufReader::new(child.stdout.take().expect("piped"));
        let read = out.read_line(&mut first);
        let addr = match read {
            Ok(_) if first.starts_with("listening on ") => first
                .trim_end()
                .trim_start_matches("listening on ")
                .parse()?,
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                bail!(
                    "server did not become ready (start {}): see {}",
                    self.starts,
                    self.log.display()
                );
            }
        };
        // Keep draining stdout so the server never blocks on it.
        std::thread::spawn(move || {
            let mut sink = Vec::new();
            let _ = out.read_to_end(&mut sink);
        });
        self.child = Some(child);
        self.addr = Some(addr);
        Ok(addr)
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    /// Process kill of the child we started (no name-based signalling).
    pub fn kill(&mut self) -> Result<()> {
        if let Some(mut c) = self.child.take() {
            c.kill()?;
            c.wait()?;
        }
        self.addr = None;
        Ok(())
    }

    /// Graceful SIGTERM to our own child PID; requires a clean exit.
    pub fn stop(&mut self) -> Result<()> {
        if let Some(mut c) = self.child.take() {
            let status = Command::new("kill")
                .args(["-TERM", &c.id().to_string()])
                .status()?;
            ensure!(status.success(), "kill -TERM failed");
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                if let Some(s) = c.try_wait()? {
                    ensure!(s.success(), "server exited with {s}");
                    break;
                }
                if Instant::now() > deadline {
                    c.kill()?;
                    c.wait()?;
                    bail!("server did not stop within 60 s");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        self.addr = None;
        Ok(())
    }

    /// Peak resident set (Linux `VmHWM`), when the platform exposes it.
    pub fn peak_rss_kib(&self) -> Option<u64> {
        let pid = self.pid()?;
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        status
            .lines()
            .find(|l| l.starts_with("VmHWM:"))?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    }

    /// One local control-socket command (protocol-independent ops surface).
    pub fn control(&self, cmd: &str) -> Result<serde_json::Value> {
        let mut s = UnixStream::connect(self.data.join("control.sock"))?;
        s.set_read_timeout(Some(Duration::from_secs(30)))?;
        s.write_all(cmd.as_bytes())?;
        s.shutdown(std::net::Shutdown::Write)?;
        let mut reply = String::new();
        s.read_to_string(&mut reply)?;
        serde_json::from_str(reply.trim()).with_context(|| format!("control reply {reply:?}"))
    }

    /// Offline `verify` on the stopped data directory.
    pub fn offline_verify(&self) -> Result<(bool, String)> {
        ensure!(self.child.is_none(), "verify requires a stopped server");
        let out = Command::new(&self.bin)
            .arg("verify")
            .arg("--data-dir")
            .arg(&self.data)
            .env_remove("SSYNC_DATA_DIR")
            .output()?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        Ok((out.status.success(), text))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.kill();
    }
}
