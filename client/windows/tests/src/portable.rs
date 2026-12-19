//! Portable audit logic: RAM-only canaries, fail-closed scanning and verdicts, NDJSON daemon client.
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, hash_map::RandomState},
    hash::{BuildHasher, Hash, Hasher},
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};

pub const CHUNK: usize = 64 << 10;

/// OS-seeded per-process byte stream. Canaries only need to be unique per run, not keys.
fn random_bytes(n: usize) -> Vec<u8> {
    let mut h = RandomState::new().build_hasher();
    std::process::id().hash(&mut h);
    let mut out = Vec::with_capacity(n + 8);
    while out.len() < n {
        h.finish().hash(&mut h);
        out.extend_from_slice(&h.finish().to_le_bytes());
    }
    out.truncate(n);
    out
}

pub fn hex(n: usize) -> String {
    random_bytes(n).iter().map(|b| format!("{b:02x}")).collect()
}

pub struct Canaries {
    pub password: String,
    pub dir: String,
    pub file: String,
    pub renamed: String,
    pub content: Vec<u8>,
    /// (label, needle): labels are safe to print, needles never are.
    pub needles: Vec<(String, String)>,
}

impl Canaries {
    /// Everything here lives in RAM; the harness writes it nowhere but the mounted vault drive.
    pub fn new() -> Self {
        let token = hex(24);
        let dir = format!("canary-dir-{}", hex(8));
        let file = format!("canary-{}.txt", hex(8));
        let renamed = format!("canary-{}.txt", hex(8));
        let filler = b"lorem ipsum dolor sit amet consectetur adipiscing elit filler line\n";
        let mut content = Vec::new();
        content.extend_from_slice(token.as_bytes());
        content.push(b'\n');
        while content.len() < CHUNK - 24 {
            content.extend_from_slice(filler);
        }
        content.truncate(CHUNK - 24);
        content.extend_from_slice(token.as_bytes()); // straddles the scanner's chunk boundary
        while content.len() < 3 * CHUNK {
            content.extend_from_slice(filler);
        }
        content.extend_from_slice(token.as_bytes());
        let password = format!("Aq7{}!{}", hex(12), hex(12));
        let needles = vec![
            ("password".into(), password.clone()),
            ("dir-name".into(), dir.clone()),
            ("file-name".into(), file.clone()),
            ("renamed-name".into(), renamed.clone()),
            ("content".into(), token),
        ];
        Self {
            password,
            dir,
            file,
            renamed,
            content,
            needles,
        }
    }
}

#[derive(Default)]
pub struct RootScan {
    pub files: u64,
    pub bytes: u64,
    pub findings: Vec<String>,
    /// Anything not fully read: missing root, denied, reparse point. Always a failure.
    pub unreadable: Vec<String>,
}

impl RootScan {
    pub fn ok(&self) -> bool {
        self.findings.is_empty() && self.unreadable.is_empty()
    }
}

/// One needle in every encoding a leak can carry: UTF-8 bytes and UTF-16 LE/BE bytes.
struct Pattern<'a> {
    label: &'a str,
    fold: String,
    encs: Vec<Vec<u8>>,
}

fn encodings(text: &str) -> Vec<Vec<u8>> {
    vec![
        text.as_bytes().to_vec(),
        text.encode_utf16().flat_map(|u| u.to_le_bytes()).collect(),
        text.encode_utf16().flat_map(|u| u.to_be_bytes()).collect(),
    ]
}

/// Findings name where, never what: any needle text (any case) is replaced by its label.
fn redact(path: &Path, pats: &[Pattern]) -> String {
    let mut out = path.display().to_string();
    for p in pats {
        let mut i = 0;
        while let Some(j) = out[i..].to_ascii_lowercase().find(&p.fold) {
            let at = i + j;
            out.replace_range(at..at + p.fold.len(), &format!("<canary:{}>", p.label));
            i = at + 1;
        }
    }
    out
}

fn is_reparse(meta: &std::fs::Metadata, path: &Path) -> bool {
    #[cfg(windows)]
    {
        let _ = meta;
        crate::win::reparse(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        meta.file_type().is_symlink()
    }
}

/// Reads every file below `root` and reports any needle hit. A file that cannot be read is an error, never a skip.
/// Names and reparse targets are matched case-insensitively (NTFS names fold case); contents byte-exact.
fn walk(dir: &Path, scan: &mut RootScan, pats: &[Pattern], keep: usize) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        for p in pats {
            if name.contains(&p.fold) {
                let hit = format!("{}: {} (filename)", redact(&path, pats), p.label);
                if !scan.findings.contains(&hit) {
                    scan.findings.push(hit);
                }
            }
        }
        let meta = std::fs::symlink_metadata(&path)?;
        if is_reparse(&meta, &path) {
            scan.unreadable
                .push(format!("{}: reparse point", redact(&path, pats)));
            if let Ok(target) = std::fs::read_link(&path) {
                let target = target.to_string_lossy().to_ascii_lowercase();
                for p in pats {
                    if target.contains(&p.fold) {
                        scan.findings.push(format!(
                            "{}: {} (reparse target)",
                            redact(&path, pats),
                            p.label
                        ));
                    }
                }
            }
        } else if meta.is_dir() {
            walk(&path, scan, pats, keep)?;
        } else {
            let mut file = std::fs::File::open(&path)?;
            scan.files += 1;
            let mut tail = Vec::new();
            let mut buf = vec![0u8; CHUNK];
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                scan.bytes += n as u64;
                let mut hay = std::mem::take(&mut tail);
                hay.extend_from_slice(&buf[..n]);
                for p in pats {
                    for enc in &p.encs {
                        if hay.windows(enc.len()).any(|w| w == enc) {
                            let hit = format!("{}: {}", redact(&path, pats), p.label);
                            if !scan.findings.contains(&hit) {
                                scan.findings.push(hit);
                            }
                        }
                    }
                }
                tail = hay.split_off(hay.len().saturating_sub(keep));
            }
            // ponytail: NTFS alternate data streams are not enumerated (FindFirstStreamW); add stream
            // enumeration if a canary ever needs to hide in an ADS, the default stream is fully covered.
        }
    }
    Ok(())
}

pub fn scan_root(root: &Path, needles: &[(String, String)]) -> RootScan {
    let mut scan = RootScan::default();
    let pats: Vec<Pattern> = needles
        .iter()
        .map(|(label, text)| Pattern {
            label,
            fold: text.to_ascii_lowercase(),
            encs: encodings(text),
        })
        .collect();
    let keep = pats
        .iter()
        .flat_map(|p| p.encs.iter().map(|e| e.len()))
        .max()
        .unwrap_or(1)
        .saturating_sub(1);
    if let Err(e) = walk(root, &mut scan, &pats, keep) {
        scan.unreadable
            .push(format!("{}: {e}", redact(root, &pats)));
    }
    scan
}

/// Every required check must land exactly one verdict; anything else fails the audit.
pub struct Verdicts {
    required: &'static [&'static str],
    results: BTreeMap<&'static str, Result<String, String>>,
}

impl Verdicts {
    pub fn new(required: &'static [&'static str]) -> Self {
        Self {
            required,
            results: BTreeMap::new(),
        }
    }
    pub fn record(&mut self, id: &'static str, r: Result<String, String>) {
        let dup = self.results.contains_key(id);
        let unknown = !self.required.contains(&id);
        let r = match (unknown, dup) {
            (true, _) => Err("unknown check id".into()),
            (false, true) => Err("duplicate verdict".into()),
            (false, false) => r,
        };
        self.results.insert(id, r);
    }
    pub fn pass(&mut self, id: &'static str, detail: impl Into<String>) {
        self.record(id, Ok(detail.into()));
    }
    pub fn fail(&mut self, id: &'static str, detail: impl std::fmt::Display) {
        self.record(id, Err(detail.to_string()));
    }
    /// An aborted run keeps every verdict already recorded and fails only checks that never ran.
    pub fn abort(&mut self, why: impl std::fmt::Display) {
        for id in self.missing() {
            self.fail(id, format!("aborted: {why}"));
        }
    }
    pub fn ok(&self, id: &'static str) -> bool {
        self.results.get(id).is_some_and(|r| r.is_ok())
    }
    /// Missing checks are failures: the audit passes only with every required check passed once.
    pub fn missing(&self) -> Vec<&'static str> {
        self.required
            .iter()
            .copied()
            .filter(|id| !self.results.contains_key(id))
            .collect()
    }
    pub fn passed(&self) -> bool {
        self.missing().is_empty() && self.results.values().all(Result::is_ok)
    }
    pub fn report(&self) -> String {
        let mut out = String::new();
        for id in self.required {
            match self.results.get(id) {
                Some(Ok(d)) => out.push_str(&format!("PASS {id}: {d}\n")),
                Some(Err(d)) => out.push_str(&format!("FAIL {id}: {d}\n")),
                None => out.push_str(&format!("FAIL {id}: check never ran\n")),
            }
        }
        out.push_str(if self.passed() {
            "AUDIT PASS\n"
        } else {
            "AUDIT FAIL\n"
        });
        out
    }
}

pub fn wait_for(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + timeout;
    while !f() {
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

/// NDJSON stdio client for the real daemon binary.
pub struct Client {
    child: Child,
    input: Option<ChildStdin>,
    output: Receiver<Value>,
    next: u64,
}

impl Client {
    pub fn spawn(exe: &Path, args: &[&str]) -> std::io::Result<Self> {
        let mut child = Command::new(exe)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let input = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (tx, output) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let line = line.unwrap();
                if tx.send(serde_json::from_str(&line).unwrap()).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            input,
            output,
            next: 0,
        })
    }
    pub fn send(&mut self, method: &str, params: Value) -> u64 {
        self.next += 1;
        writeln!(
            self.input.as_mut().unwrap(),
            "{}",
            json!({"id":self.next,"method":method,"params":params})
        )
        .unwrap();
        self.next
    }
    pub fn receive(&mut self, id: u64, timeout: Duration) -> Option<Value> {
        let end = Instant::now() + timeout;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.output.recv_timeout(left) {
                Ok(v) if v.get("event").is_some() => (),
                Ok(v) if v["id"] == id => return Some(v),
                Ok(_) => (), // reply to a request we abandoned: nothing is asserted about it
                Err(_) => return None,
            }
        }
    }
    /// `Err` on timeout, transport error or a non-ok reply.
    pub fn call(&mut self, method: &str, p: Value) -> Result<Value, String> {
        let id = self.send(method, p);
        let r = self
            .receive(id, Duration::from_secs(60))
            .ok_or_else(|| format!("{method}: no reply"))?;
        if r["ok"] != true {
            return Err(format!("{method}: {}", r["error"]));
        }
        Ok(r["result"].clone())
    }
    pub fn shutdown(mut self) -> Result<(), String> {
        self.input.take();
        let end = Instant::now() + Duration::from_secs(15);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    return if status.success() {
                        Ok(())
                    } else {
                        Err(format!("daemon exit {status}"))
                    };
                }
                Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(50)),
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return Err("daemon did not exit after stdin EOF".into());
                }
            }
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("ssync-audit-unit-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn canaries_are_random_and_their_content_straddles_a_chunk() {
        let a = Canaries::new();
        let b = Canaries::new();
        assert_ne!(a.content, b.content);
        assert_ne!(a.password, b.password);
        let token = &a.needles[4].1;
        assert_eq!(
            a.content
                .windows(token.len())
                .filter(|w| *w == token.as_bytes())
                .count(),
            3
        );
        let starts: Vec<usize> = a
            .content
            .windows(token.len())
            .enumerate()
            .filter(|(_, w)| *w == token.as_bytes())
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            starts,
            [0, CHUNK - 24, a.content.len() - token.len()],
            "second copy must straddle the chunk boundary"
        );
        for (label, needle) in &a.needles {
            assert!(!needle.is_empty(), "{label}");
        }
    }

    #[test]
    fn scanner_finds_needles_and_reports_unreadable_coverage() {
        let d = scratch("scan");
        let needle = ("n".to_string(), hex(16));
        let text = needle.1.clone();
        std::fs::write(d.join("a.bin"), vec![b'x'; CHUNK + 17]).unwrap();
        std::fs::create_dir_all(d.join("b/deep")).unwrap();
        std::fs::write(d.join("b/deep/c.bin"), format!("head {} tail", needle.1)).unwrap();
        let cross = [vec![b'y'; CHUNK - 5], needle.1.clone().into_bytes()].concat();
        std::fs::write(d.join("cross.bin"), &cross).unwrap();
        let scan = scan_root(&d, &[needle.clone()]);
        assert_eq!(scan.files, 3);
        assert_eq!(scan.findings.len(), 2, "{:?}", scan.findings);
        assert!(scan.unreadable.is_empty());
        assert!(!scan.ok());
        let clean = scan_root(&d, &[("n".into(), hex(16))]);
        assert!(clean.ok() && clean.files == 3);
        let missing = scan_root(&d.join("nope"), &[needle.clone()]);
        assert!(!missing.ok() && missing.files == 0 && !missing.unreadable.is_empty());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/", d.join("link")).unwrap();
            std::os::unix::fs::symlink(format!("/nowhere/{text}"), d.join("tlink")).unwrap();
            let l = scan_root(&d, &[needle.clone()]);
            assert!(!l.ok() && l.unreadable.iter().any(|u| u.contains("reparse")));
            assert!(l.findings.iter().any(|f| f.contains("(reparse target)")));
            assert!(
                l.findings.iter().all(|f| !f.contains(&text)),
                "no canary bytes in findings: {:?}",
                l.findings
            );
        }
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn scanner_matches_utf8_and_utf16_canaries_across_the_chunk_boundary() {
        let d = scratch("enc");
        let needle = ("enc".to_string(), hex(16));
        let text = needle.1.clone();
        let le: Vec<u8> = text.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let be: Vec<u8> = text.encode_utf16().flat_map(|u| u.to_be_bytes()).collect();
        for (name, tail) in [
            ("le.bin", le),
            ("be.bin", be),
            ("raw.bin", text.clone().into_bytes()),
        ] {
            std::fs::write(d.join(name), [vec![b'x'; CHUNK - 7], tail].concat()).unwrap();
        }
        std::fs::write(d.join(format!("name-{text}.bin")), b"filler").unwrap();
        let scan = scan_root(&d, &[needle]);
        assert_eq!(scan.files, 4);
        assert_eq!(scan.findings.len(), 4, "{:?}", scan.findings);
        for name in ["le.bin", "be.bin", "raw.bin"] {
            assert!(
                scan.findings
                    .iter()
                    .any(|f| f.ends_with(&format!("{name}: enc"))),
                "{name}: {:?}",
                scan.findings
            );
        }
        assert!(scan.findings.iter().any(|f| f.contains("(filename)")));
        assert!(scan.unreadable.is_empty());
        assert!(
            scan.findings.iter().all(|f| !f.contains(&text)),
            "no canary bytes in findings: {:?}",
            scan.findings
        );
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn verdicts_fail_closed_on_missing_duplicate_unknown_and_failed_checks() {
        const REQ: &[&str] = &["a", "b"];
        let mut v = Verdicts::new(REQ);
        v.pass("a", "ok");
        assert!(!v.passed() && v.missing() == vec!["b"]);
        v.fail("b", "boom");
        assert!(!v.passed());
        let mut v = Verdicts::new(REQ);
        v.pass("b", "ok");
        v.pass("a", "ok");
        v.pass("a", "again");
        assert!(!v.passed() && v.missing().is_empty());
        let mut v = Verdicts::new(REQ);
        v.record("zzz", Ok("x".into()));
        assert!(!v.passed());
        let mut v = Verdicts::new(REQ);
        v.pass("a", "1");
        v.pass("b", "2");
        assert!(v.passed() && v.report().contains("AUDIT PASS"));
    }

    #[test]
    fn abort_keeps_recorded_verdicts_and_fails_only_unexecuted_checks() {
        const REQ: &[&str] = &["a", "b", "c"];
        let mut v = Verdicts::new(REQ);
        v.pass("a", "kept");
        v.abort("boom");
        assert!(v.ok("a") && !v.passed() && v.missing().is_empty());
        let report = v.report();
        assert!(report.contains("PASS a: kept"), "{report}");
        assert!(report.contains("FAIL b: aborted: boom"), "{report}");
        assert!(report.contains("FAIL c: aborted: boom"), "{report}");
        assert!(!report.contains("duplicate"), "{report}");
    }

    #[cfg(unix)]
    #[test]
    fn client_round_trips_ndjson_lines() {
        let mut c = Client::spawn(Path::new("/bin/cat"), &[]).unwrap();
        let id = c.send("echo", json!({"k":"v"}));
        assert_eq!(
            c.receive(id, Duration::from_secs(5)).unwrap()["params"]["k"],
            "v"
        );
        assert!(c.receive(id + 1, Duration::from_millis(200)).is_none());
        assert_eq!(c.call("m", json!({})).unwrap_err(), "m: null");
        drop(c.input.take());
        assert!(c.shutdown().is_ok());
    }
}
