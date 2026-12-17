use anyhow::{Context, Result, bail, ensure};
use ssync_net::{
    BatchPutResult, BlobId, HttpRemote, LogPage, PutOutcome, RecordId, Remote, RemoteError,
    RemoteResult, ServerStats, TransportInterrupt, UploadAdmission, VaultHeader,
};
use ssync_writer::{ImportOptions, ImportRetries, ImportSource, Progress, SingleAttemptRemote};
use std::{
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};

use crate::{
    state::{Settings, State},
    ui::Ui,
};

// Check cancellation between requests, never in the middle of acknowledging one.
// Writer retains pending intents and chunk candidates at these boundaries.
#[derive(Clone)]
struct Boundary {
    http: HttpRemote,
    stop: Arc<TransportInterrupt>,
}
impl SingleAttemptRemote for Boundary {}
fn continuing(stop: &TransportInterrupt) -> RemoteResult<()> {
    if stop.is_interrupted() {
        Err(RemoteError::BadRequest("import interrupted".into()))
    } else {
        Ok(())
    }
}
macro_rules! forward {
    ($(fn $name:ident($($arg:ident: $ty:ty),*) -> $out:ty;)*) => {$(
        fn $name(&self,$($arg:$ty),*) -> RemoteResult<$out> {
            continuing(&self.stop)?;
            self.http.$name($($arg),*)
        }
    )*};
}
macro_rules! retryable_calls {
    () => {
        forward! {
            fn stats() -> ServerStats;
            fn put_blob(id: &BlobId, bytes: &[u8]) -> PutOutcome;
            fn put_blobs_batch(blobs: &[(BlobId, &[u8])]) -> BatchPutResult;
            fn get_blob(id: &BlobId) -> Vec<u8>;
            fn has_blob(id: &BlobId) -> bool;
            fn missing_blobs(ids: &[BlobId]) -> Vec<BlobId>;
            fn get_vault() -> Option<VaultHeader>;
            fn create_vault(bytes: &[u8]) -> ();
            fn replace_vault(bytes: &[u8],etag: &str) -> ();
            fn read_log(after: u64,limit: u32,max_bytes: u64) -> LogPage;
            fn log_head() -> u64;
            fn wait_log(after: u64,timeout: u32) -> u64;
        }
    };
}
impl Remote for Boundary {
    fn upload_admission(&self) -> Option<Arc<UploadAdmission>> {
        self.http.upload_admission()
    }

    retryable_calls!();
    forward! {fn append_log(id: &RecordId, bytes: &[u8], expect: Option<u64>) -> u64;}
}

fn progress(p: &Progress) {
    eprintln!(
        "progress files={}/{} bytes={}/{} bytes_per_second={:.0}",
        p.files_done, p.files_total, p.bytes_done, p.bytes_total, p.bytes_per_second
    );
}

pub(crate) fn import_http(url: &str, token: &str, strict: bool) -> Result<HttpRemote> {
    let http = HttpRemote::new(url, token)?;
    validate_strict_h2c_origin(url, strict)?;
    Ok(http.with_h2c(strict))
}

pub(crate) fn validate_strict_h2c_origin(url: &str, strict: bool) -> Result<()> {
    ensure!(
        !strict
            || url
                .split_once("://")
                .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("http")),
        "--strict-h2c requires a configured http:// origin"
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn strict_h2c_origin_policy() {
    let token = "x".repeat(32);
    assert!(import_http("https://example.invalid", &token, true).is_err());
    assert!(import_http("https://example.invalid", &token, false).is_ok());
    assert!(import_http("http://example.invalid", &token, true).is_ok());
    assert!(import_http("http://example.invalid", "invalid", true).is_err());
    let prefix = format!("http://localhost/{}/{}", "a".repeat(32), "b".repeat(32));
    assert!(validate_strict_h2c_origin(&prefix, true).is_ok());
    assert!(import_http(&prefix, &token, true).is_ok());
    assert!(import_http("http://localhost/../invalid", &token, true).is_err());
    assert!(import_http(&prefix, &"b".repeat(32), true).is_err());
}

#[cfg(test)]
#[test]
fn import_selects_strict_h2c_and_batch_small_independently() {
    use crate::cli::{Cli, Command};
    use clap::Parser;

    fn selected(extra: &[&str]) -> (bool, bool) {
        let cli = Cli::try_parse_from(
            ["ssync", "import", "/src"]
                .into_iter()
                .chain(extra.iter().copied()),
        )
        .unwrap();
        let strict_h2c = cli.strict_h2c;
        let Command::Import { batch_small, .. } = cli.command else {
            panic!("not an import");
        };
        (strict_h2c, batch_small)
    }
    // Stock import: HTTP/1.1 and no batching. Each flag is off unless given.
    assert_eq!(selected(&[]), (false, false));
    assert_eq!(selected(&["--strict-h2c"]), (true, false));
    assert_eq!(selected(&["--batch-small"]), (false, true));
    // Together, in either order: neither flag hides the other.
    assert_eq!(selected(&["--strict-h2c", "--batch-small"]), (true, true));
    assert_eq!(selected(&["--batch-small", "--strict-h2c"]), (true, true));
    assert!(!ImportOptions::default().batch_small);
}

#[cfg(test)]
fn refused<T>(message: &str) -> RemoteResult<T> {
    Err(RemoteError::BadRequest(message.into()))
}

#[cfg(test)]
#[test]
fn import_boundary_forwards_batch_in_both_modes_and_stops_when_interrupted() {
    use ssync_writer::WriterTransport;
    let token = "x".repeat(32);
    let id = *blake3::hash(b"blob").as_bytes();
    for strict_h2c in [false, true] {
        let stop = Arc::new(TransportInterrupt::new());
        // The transport `run` builds for this mode.
        let remote = ImportRetries::new(Boundary {
            http: import_http("http://127.0.0.1:9", &token, strict_h2c).unwrap(),
            stop: stop.clone(),
        })
        .with_interrupt(stop.clone());
        // HttpRemote refuses these arguments before it opens a socket. The batch
        // answer comes from HttpRemote itself: the Remote default is NotFound.
        assert_eq!(
            remote.requests().put_blobs_batch(&[]),
            refused("empty batch")
        );
        assert_eq!(
            remote.requests().put_blob(&id, b"other"),
            Err(RemoteError::HashMismatch)
        );
        assert_eq!(
            remote.commits().append_log(&[7; 16], &[], None),
            Err(RemoteError::TooLarge)
        );
        // Interrupted, a valid request is refused before dispatch with the message
        // the writer's batch flush reports instead of falling back to PUTs.
        stop.interrupt();
        assert_eq!(
            remote.requests().put_blobs_batch(&[(id, b"blob")]),
            refused("import interrupted")
        );
        assert_eq!(
            remote.requests().put_blob(&id, b"blob"),
            refused("import interrupted")
        );
        assert_eq!(
            remote.commits().append_log(&[7; 16], &[0], None),
            refused("import interrupted")
        );
    }
}

#[cfg(test)]
#[test]
fn import_mode_keeps_the_credential_scope() {
    fn floor(url: &str, token: &str, strict: bool) -> Option<Arc<UploadAdmission>> {
        import_http(url, token, strict).unwrap().upload_admission()
    }
    let token = "x".repeat(32);
    // One floor per origin and credential, whichever HTTP version is selected.
    assert!(Arc::ptr_eq(
        &floor("http://127.0.0.1:9", &token, false).unwrap(),
        &floor("http://127.0.0.1:9/v1", &token, true).unwrap()
    ));
    for (url, other) in [
        ("http://127.0.0.1:10", token.clone()),
        ("http://127.0.0.1:9", "y".repeat(32)),
    ] {
        assert!(!Arc::ptr_eq(
            &floor("http://127.0.0.1:9", &token, true).unwrap(),
            &floor(url, &other, true).unwrap()
        ));
    }
}

pub fn run(
    s: &State,
    cfg: &Settings,
    src: ImportSource,
    opts: ImportOptions,
    strict_h2c: bool,
    ui: &Ui,
) -> Result<()> {
    let stop = Arc::new(TransportInterrupt::new());
    let signal = stop.clone();
    ctrlc::set_handler(move || {
        if signal.is_interrupted() {
            std::process::exit(130);
        }
        signal.interrupt();
        eprintln!("interrupt requested; stopping at a durable boundary");
    })
    .context("could not install interrupt handler")?;
    let last = Mutex::new(Progress::default());
    let report = thread::scope(|scope| -> Result<_> {
        let (heartbeat, rx) = mpsc::channel::<()>();
        let state = &last;
        scope.spawn(move || {
            while rx.recv_timeout(Duration::from_secs(8)) == Err(mpsc::RecvTimeoutError::Timeout) {
                let p = state.lock().unwrap();
                if p.totals_known {
                    progress(&p);
                } else {
                    eprintln!("progress phase=preparing");
                }
            }
        });
        // Writer replays the remote log itself; don't build the reader index just to import.
        let remote = ImportRetries::new(Boundary {
            http: import_http(&cfg.url, &cfg.token, strict_h2c)?,
            stop: stop.clone(),
        })
        .with_interrupt(stop.clone());
        let report =
            src.import_with_session(&remote, &s.master()?, cfg.vault_id, &s.dir, &opts, |p| {
                let mut last = last.lock().unwrap();
                if p.totals_known && !last.totals_known {
                    progress(p);
                }
                last.clone_from(p);
            });
        drop(heartbeat);
        Ok(report?)
    });
    let last = last.into_inner().unwrap();
    let report = match report {
        Ok(r) => r,
        Err(e) => {
            eprintln!(
                "import incomplete files_processed={} bytes_read={} files_acked={} bytes={} thumbnails={}",
                last.files_done,
                last.bytes_read,
                last.files_acked,
                last.bytes_acked,
                last.thumbnails_acked
            );
            if stop.is_interrupted() {
                bail!("import interrupted; rerun to resume");
            }
            return Err(e);
        }
    };
    for w in &report.warnings {
        eprintln!("warning\t{}", ui.field(w));
    }
    for (label, issues) in [("skipped", &report.skipped), ("failed", &report.failed)] {
        for issue in issues.iter() {
            eprintln!(
                "{label}\t{}\t{}",
                ui.field(&issue.path.to_string_lossy()),
                ui.field(&issue.reason)
            );
        }
    }
    println!(
        "import files={} bytes_read={} skipped={} unchanged={} failed={} thumbnail_failures={} directories={} files_acked={} bytes={} thumbnails={} source_files_confirmed={} all_source_paths_confirmed={} restore_verified=false",
        report.imported_files,
        last.bytes_read,
        report.skipped.len(),
        report.unchanged_files,
        report.failed.len(),
        report.thumbnail_failures,
        report.created_directories,
        last.files_acked,
        last.bytes_acked,
        last.thumbnails_acked,
        report.imported_files + report.unchanged_files,
        report.failed.is_empty() && report.skipped.is_empty() && !stop.is_interrupted()
    );
    ensure!(
        !stop.is_interrupted(),
        "import interrupted; rerun to resume"
    );
    ensure!(report.is_success(), "one or more source paths failed");
    Ok(())
}
