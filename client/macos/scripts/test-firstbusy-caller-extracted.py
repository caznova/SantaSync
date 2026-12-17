#!/usr/bin/env python3
"""Reproducible API-double tests for the production durable caller's run() body.

This extracts that function from the supplied client root and compiles it with
rustc --test against a deliberately minimal Core/daemon double. It tests caller
argument, error-preservation, and cooldown-observation behavior only; it is not a
Core, daemon integration, transport, or journal test.

Usage: python3 macos/scripts/test-firstbusy-caller-extracted.py [CLIENT_ROOT] [RUSTC]
Defaults: CLIENT_ROOT='.' and RUSTC='rustc'.
"""
import pathlib
import subprocess
import sys
import tempfile

root = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else ".")
rustc = sys.argv[2] if len(sys.argv) > 2 else "rustc"
text = (root / "macos/daemon/src/rpc/durable.rs").read_text()
start = text.index("pub(crate) fn run(")
end = text.index("\n/// Session-local Core settings", start)
body = text[start:end]
# Only the production caller body is extracted. The doubles below make both
# old and proposed APIs available, so regressions fail as behavioral assertions.
fixture = r'''
#![allow(dead_code)]
use std::{cell::RefCell, time::Duration};
#[derive(Debug, Clone, PartialEq)]
enum SsyncError { UploadBusy { retry_after: Option<Duration> }, Cancelled, Other }
mod anyhow {
    #[derive(Debug, PartialEq)]
    pub struct Error(pub super::SsyncError);
    impl From<super::SsyncError> for Error {
        fn from(e: super::SsyncError) -> Self { Self(e) }
    }
}
type Result<T> = std::result::Result<T, anyhow::Error>;
type Value = u64;
struct CancelToken;
struct Sources;
struct Progress<'a>(&'a DurableLane);
struct DurableLane;
impl DurableLane {
    fn local<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> { f() }
}
#[derive(Debug, Clone, Copy, PartialEq)]
enum UploadBusyPolicy { RetryInline, Defer }
struct TransferRunOptions { upload_busy: UploadBusyPolicy }
#[derive(Default)]
struct UploadCooldown { observed: RefCell<Vec<Option<SsyncError>>> }
impl UploadCooldown {
    fn observe<T>(&self, r: &Result<T>) {
        self.observed.borrow_mut().push(r.as_ref().err().map(|e| e.0.clone()));
    }
}
struct Vault {
    outcome: std::result::Result<u32, SsyncError>,
    calls: RefCell<Vec<(u32, UploadBusyPolicy, usize)>>,
}
impl Vault {
    fn transfer_run_queue(&self, max: u32, sources: &Sources,
        progress: &Progress<'_>, cancel: &CancelToken) -> std::result::Result<u32, SsyncError> {
        self.transfer_run_queue_with_options(max, sources, progress, cancel,
            TransferRunOptions { upload_busy: UploadBusyPolicy::RetryInline })
    }
    fn transfer_run_queue_with_options(&self, max: u32, _: &Sources,
        _: &Progress<'_>, cancel: &CancelToken, options: TransferRunOptions)
        -> std::result::Result<u32, SsyncError> {
        self.calls.borrow_mut().push((max, options.upload_busy, cancel as *const _ as usize));
        self.outcome.clone()
    }
}
struct State { vault: Vault }
struct Daemon { state: State, upload_cooldown: UploadCooldown }
impl Daemon {
    fn unlocked(&self) -> Result<()> { Ok(()) }
    fn check_upload_admission(&self) -> Result<()> { Ok(()) }
}
fn source_db(_: &Daemon) -> Result<()> { Ok(()) }
fn recover_enqueue(_: &Daemon, _: &()) -> Result<()> { Ok(()) }
fn source_map(_: &Daemon, _: &()) -> Result<Sources> { Ok(Sources) }
fn jobs(_: &Daemon) -> Result<Vec<Value>> { Ok(vec![42]) }
fn daemon(outcome: std::result::Result<u32, SsyncError>) -> Daemon {
    Daemon { state: State { vault: Vault { outcome, calls: RefCell::new(vec![]) } },
        upload_cooldown: UploadCooldown::default() }
}
'''
tests = r'''
#[test]
fn queue_opts_in_to_defer_once_with_same_token_and_bound() {
    let d = daemon(Ok(2));
    let cancel = CancelToken;
    assert_eq!(run(&d, &DurableLane, 7, &cancel).unwrap(), (vec![42], 2));
    assert_eq!(*d.state.vault.calls.borrow(),
        vec![(7, UploadBusyPolicy::Defer, &cancel as *const _ as usize)]);
}
#[test]
fn busy_delay_is_preserved_and_observed_before_return() {
    for delay in [None, Some(Duration::ZERO), Some(Duration::from_micros(1234567))] {
        let busy = SsyncError::UploadBusy { retry_after: delay };
        let d = daemon(Err(busy.clone()));
        assert_eq!(run(&d, &DurableLane, 4, &CancelToken).unwrap_err(), anyhow::Error(busy.clone()));
        assert_eq!(*d.upload_cooldown.observed.borrow(), vec![Some(busy)]);
        assert_eq!(d.state.vault.calls.borrow().len(), 1);
    }
}
#[test]
fn cancellation_and_other_errors_are_not_reclassified() {
    for error in [SsyncError::Cancelled, SsyncError::Other] {
        let d = daemon(Err(error.clone()));
        assert_eq!(run(&d, &DurableLane, 4, &CancelToken).unwrap_err(), anyhow::Error(error.clone()));
        assert_eq!(*d.upload_cooldown.observed.borrow(), vec![Some(error)]);
        assert_eq!(d.state.vault.calls.borrow().len(), 1);
    }
}
'''
with tempfile.TemporaryDirectory(prefix="mac-firstbusy-caller-") as tmp:
    src = pathlib.Path(tmp) / "caller.rs"
    binary = pathlib.Path(tmp) / "caller-tests"
    src.write_text(fixture + "\n" + body + "\n" + tests)
    subprocess.run([rustc, "--edition=2024", "--test", str(src), "-o", str(binary)], check=True)
    raise SystemExit(subprocess.run([str(binary), "--nocapture"]).returncode)
