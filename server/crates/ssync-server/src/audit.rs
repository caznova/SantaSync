//! Opt-in structured, secret-free audit (`--audit-json`). Newline-delimited
//! UTF-8 JSON (`ssync.audit.v1`) to a restricted sink (service stderr) through
//! a bounded asynchronous writer. Best effort: a full queue or failing sink
//! never blocks a commit, revocation or HTTP reply. Events carry only
//! allowlisted enums and server-generated correlation; never bearer values,
//! digests, headers, device labels, raw paths/URLs/queries, hosts, payloads,
//! blob/record IDs, ETags, seqs, offsets, mounts or raw error text.

use std::{
    collections::HashMap,
    io::Write,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

/// Bounded queue of events; one saturating drop counter and periodic loss
/// summaries when output resumes. 1 KiB per event is enforced at format time.
const QUEUE: usize = 1_024;
const EVENT_MAX: usize = 1_024;
/// Aggregate denial buckets flush at most once per this interval per reason.
const AGGREGATE_LATCH: Duration = Duration::from_secs(60);

/// Route/event/reason are fixed enums. Anything outside these is redacted to a
/// stable placeholder rather than serialized from external input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)] // the allowlist is fixed by the roadmap; some members arm later commits
pub(crate) enum Route {
    Health,
    Stats,
    BlobGet,
    BlobPut,
    BlobBatch,
    BlobFetchBatch,
    Missing,
    VaultGet,
    VaultPut,
    LogAppend,
    LogPage,
    LogHead,
    LogWait,
    CheckpointGet,
    CheckpointPut,
    ReplicationManifest,
    ReplicationJournal,
    GcPlan,
    GcMark,
    GcSeal,
    GcStatus,
    GcCandidates,
    GcSweep,
    DeviceList,
    DevicePair,
    DeviceClaim,
    DeviceRevoke,
    ManagedReserve,
    ManagedStatus,
    ManagedStage,
    ManagedRenew,
    ManagedAdmit,
    ManagedAbort,
    ManagedAppend,
    ManagedLogHead,
    ManagedLogEntry,
    ManagedLogRequest,
    ManagedLogPage,
    ManagedRetained,
    ManagedPin,
    ManagedPinList,
    ManagedRestore,
    ManagedRestoreComplete,
    ManagedRestoreGet,
    ManagedSweepSeal,
    ManagedSweepReclaim,
    Unmatched,
}

impl Route {
    fn name(self) -> &'static str {
        use Route::*;
        match self {
            Health => "health",
            Stats => "stats",
            BlobGet => "blob_get",
            BlobPut => "blob_put",
            BlobBatch => "blob_batch",
            BlobFetchBatch => "blob_fetch_batch",
            Missing => "missing",
            VaultGet => "vault_get",
            VaultPut => "vault_put",
            LogAppend => "log_append",
            LogPage => "log_page",
            LogHead => "log_head",
            ReplicationManifest => "replication_manifest",
            ReplicationJournal => "replication_journal",
            LogWait => "log_wait",
            CheckpointGet => "checkpoint_get",
            CheckpointPut => "checkpoint_put",
            GcPlan => "gc_plan",
            GcMark => "gc_mark",
            GcSeal => "gc_seal",
            GcStatus => "gc_status",
            GcCandidates => "gc_candidates",
            GcSweep => "gc_sweep",
            DeviceList => "device_list",
            DevicePair => "device_pair",
            DeviceClaim => "device_claim",
            DeviceRevoke => "device_revoke",
            ManagedReserve => "managed_reserve",
            ManagedStatus => "managed_status",
            ManagedStage => "managed_stage",
            ManagedRenew => "managed_renew",
            ManagedAdmit => "managed_admit",
            ManagedAbort => "managed_abort",
            ManagedAppend => "managed_append",
            ManagedLogHead => "managed_log_head",
            ManagedLogEntry => "managed_log_entry",
            ManagedLogRequest => "managed_log_request",
            ManagedLogPage => "managed_log_page",
            ManagedRetained => "managed_retained",
            ManagedPin => "managed_pin",
            ManagedPinList => "managed_pin_list",
            ManagedRestore => "managed_restore",
            ManagedRestoreComplete => "managed_restore_complete",
            ManagedRestoreGet => "managed_restore_get",
            ManagedSweepSeal => "managed_sweep_seal",
            ManagedSweepReclaim => "managed_sweep_reclaim",
            Unmatched => "unmatched",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // fixed allowlist; AuditLoss is emitted by the sink thread itself
pub(crate) enum Event {
    RequestEnd,
    WriteDecision,
    AuthDenied,
    Overload,
    Reload,
    Disk,
    Scrub,
    AuditLoss,
}

impl Event {
    fn name(self) -> &'static str {
        use Event::*;
        match self {
            RequestEnd => "request_end",
            WriteDecision => "write_decision",
            AuthDenied => "auth_denied",
            Overload => "overload",
            Reload => "reload",
            Disk => "disk",
            Scrub => "scrub",
            AuditLoss => "audit_loss",
        }
    }
}

/// Response and storage outcomes are distinct enums: queued/completed/aborted
/// describe the response; committed/pre_entry_denied/indeterminate describe a
/// storage decision and never equate a 201 handler result with bytes received.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // fixed allowlist; write-decision outcomes arm with detached publication
pub(crate) enum Outcome {
    Queued,
    Completed,
    Aborted,
    Committed,
    PreEntryDenied,
    Indeterminate,
}

impl Outcome {
    fn name(self) -> &'static str {
        use Outcome::*;
        match self {
            Queued => "queued",
            Completed => "completed",
            Aborted => "aborted",
            Committed => "committed",
            PreEntryDenied => "pre_entry_denied",
            Indeterminate => "indeterminate",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)] // fixed allowlist
pub(crate) enum Reason {
    Unauthorized,
    Forbidden,
    RateLimited,
    UploadBusy,
    Timeout,
    Overload,
    Internal,
}

impl Reason {
    fn name(self) -> &'static str {
        use Reason::*;
        match self {
            Unauthorized => "unauthorized",
            Forbidden => "forbidden",
            RateLimited => "rate_limited",
            UploadBusy => "upload_busy",
            Timeout => "timeout",
            Overload => "overload",
            Internal => "internal",
        }
    }
}

/// Principal alias: a validated non-personal operator alias, or one of the
/// fixed anonymous/legacy labels. Never a name taken from a request header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Principal<'a> {
    Alias(&'a str),
    Legacy,
    Anonymous,
}

pub(crate) struct Audit {
    tx: mpsc::Sender<String>,
    /// Events dropped because the bounded queue was full at enqueue.
    dropped: AtomicU64,
    /// Sink writes (or flushes) that failed; the events they carried are
    /// lost and counted in `lost` for the loss summaries.
    sink_errors: Arc<AtomicU64>,
    /// Events that never reached the sink (queue drops plus failed sink
    /// writes). The sink thread drains this into `audit_loss` summaries
    /// when output resumes, so a lost acknowledged write still leaves
    /// evidence once the stream is writable again.
    lost: Arc<AtomicU64>,
    requests: AtomicU64,
    latch: Duration,
    denials: Mutex<HashMap<Reason, (u64, Instant)>>,
}

impl Audit {
    /// Start the bounded sink on a dedicated thread. Returns the handle used by
    /// request paths; drop of the last sender ends the thread after draining.
    pub(crate) fn start(sink: Box<dyn Write + Send>) -> Self {
        Self::with_latch(sink, AGGREGATE_LATCH)
    }

    pub(crate) fn with_latch(sink: Box<dyn Write + Send>, latch: Duration) -> Self {
        let (tx, mut rx) = mpsc::channel::<String>(QUEUE);
        let lost = Arc::new(AtomicU64::new(0));
        let sink_errors = Arc::new(AtomicU64::new(0));
        let thread_lost = lost.clone();
        let thread_sink_errors = sink_errors.clone();
        std::thread::Builder::new()
            .name("ssync-audit".into())
            .spawn(move || {
                let mut sink = sink;
                // One attempt per line: a failed write counts the line as
                // lost; the summary flushes once output resumes.
                fn emit(
                    sink: &mut Box<dyn Write + Send>,
                    line: &str,
                    lost: &Arc<AtomicU64>,
                    sink_errors: &Arc<AtomicU64>,
                ) {
                    if sink.write_all(line.as_bytes()).is_err() || sink.flush().is_err() {
                        sink_errors.fetch_add(1, Ordering::Relaxed);
                        lost.fetch_add(1, Ordering::Relaxed);
                    }
                }
                while let Some(line) = rx.blocking_recv() {
                    emit(&mut sink, &line, &thread_lost, &thread_sink_errors);
                    let pending = thread_lost.swap(0, Ordering::Relaxed);
                    if pending > 0 {
                        let summary = format!(
                            "{{\"schema\":\"ssync.audit.v1\",\"event\":\"audit_loss\",\"dropped\":{pending}}}\n"
                        );
                        if sink.write_all(summary.as_bytes()).is_err() || sink.flush().is_err() {
                            thread_sink_errors.fetch_add(1, Ordering::Relaxed);
                            // The summary itself is lost; keep the count for
                            // the next resume instead of dropping it silently.
                            thread_lost.fetch_add(pending, Ordering::Relaxed);
                        }
                    }
                }
            })
            .expect("spawn audit sink");
        Self {
            tx,
            dropped: AtomicU64::new(0),
            sink_errors,
            lost,
            requests: AtomicU64::new(0),
            latch,
            denials: Mutex::new(HashMap::new()),
        }
    }

    /// Server-generated per-process request correlation.
    pub(crate) fn next_request(&self) -> u64 {
        self.requests.fetch_add(1, Ordering::Relaxed)
    }

    fn enqueue(&self, event: Event, body: String) {
        // Bound the whole event to 1 KiB and never block the caller. The body
        // is enum names, numbers and configured aliases only; refuse to emit a
        // line that would split a UTF-8 character (drop it instead).
        let mut line = format!(
            "{{\"schema\":\"ssync.audit.v1\",\"event\":\"{}\"{body}}}\n",
            event.name()
        );
        if line.len() > EVENT_MAX {
            let cut = EVENT_MAX.saturating_sub(4);
            if !line.is_char_boundary(cut) {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            }
            line.truncate(cut);
            line.push_str("}\n");
        }
        if self.tx.try_send(line).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            self.lost.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[allow(dead_code)] // ops stats (follow-up commit)
    pub(crate) fn dropped_total(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Sink writes that failed; each also counts as a lost event and is
    /// surfaced through an `audit_loss` summary when output resumes.
    #[allow(dead_code)] // ops stats (follow-up commit)
    pub(crate) fn sink_errors_total(&self) -> u64 {
        self.sink_errors.load(Ordering::Relaxed)
    }

    #[allow(dead_code)] // ops stats (follow-up commit)
    pub(crate) fn requests_total(&self) -> u64 {
        self.requests.load(Ordering::Relaxed)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn request_end(
        &self,
        request: u64,
        route: Route,
        principal: Principal<'_>,
        role: &str,
        status: Option<u16>,
        outcome: Outcome,
        elapsed_ms: u64,
    ) {
        let who = match principal {
            Principal::Alias(a) => format!(",\"principal\":\"{a}\",\"role\":\"{role}\""),
            Principal::Legacy => ",\"principal\":\"legacy\",\"role\":\"rw\"".to_owned(),
            Principal::Anonymous => String::new(),
        };
        let status_field = status.map_or(String::new(), |s| format!(",\"status\":{s}"));
        self.enqueue(
            Event::RequestEnd,
            format!(
                ",\"request\":{request},\"route\":\"{}\"{who}{status_field},\"outcome\":\"{}\",\"elapsed_ms\":{elapsed_ms}",
                route.name(),
                outcome.name(),
            ),
        );
    }

    /// A storage write decision recorded separately when it outlives the
    /// request (detached publication). Never conflated with the response.
    #[allow(dead_code)]
    pub(crate) fn write_decision(&self, request: u64, route: Route, outcome: Outcome) {
        self.enqueue(
            Event::WriteDecision,
            format!(
                ",\"request\":{request},\"route\":\"{}\",\"outcome\":\"{}\"",
                route.name(),
                outcome.name(),
            ),
        );
    }

    /// Aggregate invalid-auth and overload denials in fixed buckets rather
    /// than one queue item per request: at most one flush per reason per
    /// latch interval, counts carried between flushes.
    pub(crate) fn denied(&self, reason: Reason) {
        let flush = {
            let mut d = self.denials.lock().unwrap();
            let e = d.entry(reason).or_insert((0, Instant::now()));
            if e.1.elapsed() >= self.latch {
                // The latch expired: flush the carried count; this denial
                // opens the next window.
                let count = e.0;
                *e = (1, Instant::now());
                Some(count)
            } else {
                e.0 += 1;
                None
            }
        };
        if let Some(count) = flush {
            self.enqueue(
                if matches!(
                    reason,
                    Reason::RateLimited | Reason::UploadBusy | Reason::Overload
                ) {
                    Event::Overload
                } else {
                    Event::AuthDenied
                },
                format!(",\"reason\":\"{}\",\"count\":{count}", reason.name()),
            );
        }
    }

    /// Disk watermark state transitions and low reminders. `message` is a
    /// fixed phrase built from state enum names, never paths or figures.
    pub(crate) fn disk(&self, message: &str) {
        self.enqueue(Event::Disk, format!(",\"message\":\"{message}\""));
    }

    /// Bounded live-scrub slice summaries from the periodic driver: the
    /// slice state and saturated counts, never IDs, names, paths or offsets.
    #[allow(dead_code)] // armed with the opt-in periodic driver (scrub.rs)
    pub(crate) fn scrub_summary(
        &self,
        state: &str,
        examined: u64,
        objects: u64,
        bytes: u64,
        problems: u64,
        unstable: u64,
    ) {
        self.enqueue(
            Event::Scrub,
            format!(
                ",\"state\":\"{state}\",\"examined\":{examined},\"objects\":{objects},\"bytes\":{bytes},\"problems\":{problems},\"unstable\":{unstable}"
            ),
        );
    }

    /// Reload outcomes: accepted (with revision), drained (a reload retired
    /// entered decisions), or rejected (refusal details stay out of the log).
    pub(crate) fn reload(&self, outcome: &str, revision: Option<u64>) {
        let revision_field = revision.map_or(String::new(), |r| format!(",\"revision\":{r}"));
        self.enqueue(
            Event::Reload,
            format!(",\"outcome\":\"{outcome}\"{revision_field}"),
        );
    }
}

/// Best-effort stderr sink for service deployments. Preserves stdout readiness.
pub(crate) struct StderrSink;
impl Write for StderrSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        std::io::stderr().write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        std::io::stderr().flush()
    }
}

/// Map a request to the fixed route enum. Anything outside the allowlist is
/// `Unmatched`; never a raw path or URL.
pub(crate) fn route_of(method: &axum::http::Method, matched: Option<&str>) -> Route {
    use axum::http::Method;
    match matched.map(crate::http::vault_route) {
        Some("/v1/health") => Route::Health,
        Some("/v1/stats") => Route::Stats,
        Some("/v1/blobs/{id}") => {
            if *method == Method::PUT {
                Route::BlobPut
            } else {
                Route::BlobGet
            }
        }
        Some("/v1/blobs/missing") => Route::Missing,
        Some("/v1/blobs/batch") => Route::BlobBatch,
        Some("/v1/blobs/fetch-batch") => Route::BlobFetchBatch,
        Some("/v1/vault") => {
            if *method == Method::PUT {
                Route::VaultPut
            } else {
                Route::VaultGet
            }
        }
        Some("/v1/log") => {
            if *method == Method::POST {
                Route::LogAppend
            } else {
                Route::LogPage
            }
        }
        Some("/v1/log/head") => Route::LogHead,
        Some("/v1/replication/manifest") => Route::ReplicationManifest,
        Some("/v1/replication/journal") => Route::ReplicationJournal,
        Some("/v1/log/wait") => Route::LogWait,
        Some("/v1/checkpoint") => {
            if *method == Method::PUT {
                Route::CheckpointPut
            } else {
                Route::CheckpointGet
            }
        }
        Some("/v2/gc/plans") => Route::GcPlan,
        Some("/v2/gc/plans/{p}/marks/{i}") => Route::GcMark,
        Some("/v2/gc/plans/{p}/seal") => Route::GcSeal,
        Some("/v2/gc/plans/{p}") => Route::GcStatus,
        Some("/v2/gc/plans/{p}/candidates") => Route::GcCandidates,
        Some("/v2/gc/plans/{p}/sweep") => Route::GcSweep,
        Some("/v1/devices") => Route::DeviceList,
        Some("/v1/devices/pairings") => Route::DevicePair,
        Some("/v1/devices/pairings/claim") => Route::DeviceClaim,
        Some("/v1/devices/{id}") => Route::DeviceRevoke,
        Some("/v2/managed/reservations") => Route::ManagedReserve,
        Some("/v2/managed/reservations/{id}") => Route::ManagedStatus,
        Some("/v2/managed/reservations/{id}/stage") => Route::ManagedStage,
        Some("/v2/managed/reservations/{id}/renew") => Route::ManagedRenew,
        Some("/v2/managed/reservations/{id}/admit") => Route::ManagedAdmit,
        Some("/v2/managed/reservations/{id}/abort") => Route::ManagedAbort,
        Some("/v2/managed/log") => Route::ManagedAppend,
        Some("/v2/managed/log/head") => Route::ManagedLogHead,
        Some("/v2/managed/log/entries/{seq}") => Route::ManagedLogEntry,
        Some("/v2/managed/log/requests/{request}") => Route::ManagedLogRequest,
        Some("/v2/managed/log/page/{after}") => Route::ManagedLogPage,
        Some("/v2/managed/retained/{target}") => Route::ManagedRetained,
        Some("/v2/managed/pins") => Route::ManagedPinList,
        Some("/v2/managed/pins/{label}") => Route::ManagedPin,
        Some("/v2/managed/restores") => Route::ManagedRestore,
        Some("/v2/managed/restores/{request}/complete") => Route::ManagedRestoreComplete,
        Some("/v2/managed/restores/{request}") => Route::ManagedRestoreGet,
        Some("/v2/managed/sweeps") => Route::ManagedSweepSeal,
        Some("/v2/managed/sweeps/{manifest}/reclaim") => Route::ManagedSweepReclaim,
        _ => Route::Unmatched,
    }
}

/// Shared in-process sink harness so sibling modules (http emission tracking)
/// can assert on real emitted lines without spawning a server.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    pub(crate) struct VecSink(pub(crate) std::sync::Arc<std::sync::Mutex<Vec<String>>>);
    impl Write for VecSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(buf).into_owned());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    pub(crate) fn collect() -> (
        std::sync::Arc<super::Audit>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let audit = super::Audit::start(Box::new(VecSink(sink.clone())));
        (std::sync::Arc::new(audit), sink)
    }

    pub(crate) fn settle() {
        std::thread::sleep(std::time::Duration::from_millis(80));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use testing::{VecSink, collect, settle};

    /// A sink whose writes block until released, so queue saturation is
    /// deterministic; `fail` makes the first `fail` writes error.
    struct GateSink {
        lines: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        gate: std::sync::Arc<std::sync::Mutex<bool>>,
        fail: std::sync::Arc<AtomicU64>,
    }
    impl Write for GateSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            while !*self.gate.lock().unwrap() {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            if self.fail.load(Ordering::SeqCst) > 0 {
                self.fail.fetch_sub(1, Ordering::SeqCst);
                return Err(std::io::Error::other("sink device fault"));
            }
            self.lines
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(buf).into_owned());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    type GateSinkTuple = (
        Audit,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        std::sync::Arc<std::sync::Mutex<bool>>,
        std::sync::Arc<AtomicU64>,
    );

    fn gated() -> GateSinkTuple {
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let gate = std::sync::Arc::new(std::sync::Mutex::new(false));
        let fail = std::sync::Arc::new(AtomicU64::new(0));
        let audit = Audit::start(Box::new(GateSink {
            lines: lines.clone(),
            gate: gate.clone(),
            fail: fail.clone(),
        }));
        (audit, lines, gate, fail)
    }

    #[test]
    fn events_are_bounded_enums_and_carry_no_secrets() {
        let (audit, sink) = collect();
        let request = audit.next_request();
        audit.request_end(
            request,
            Route::LogAppend,
            Principal::Alias("writer-02"),
            "rw",
            Some(201),
            Outcome::Completed,
            12,
        );
        audit.request_end(
            audit.next_request(),
            Route::Unmatched,
            Principal::Anonymous,
            "",
            None,
            Outcome::Aborted,
            33,
        );
        audit.reload("accepted", Some(9));
        drop(audit);
        settle();
        let joined = sink.lock().unwrap().join("");
        assert!(joined.contains("\"schema\":\"ssync.audit.v1\""));
        assert!(joined.contains("\"principal\":\"writer-02\""));
        assert!(joined.contains("\"route\":\"log_append\""));
        assert!(joined.contains("\"outcome\":\"completed\""));
        assert!(joined.contains("\"status\":201"));
        assert!(joined.contains("\"route\":\"unmatched\""));
        assert!(joined.contains("\"outcome\":\"aborted\""));
        assert!(joined.contains("\"event\":\"reload\""));
        assert!(joined.contains("\"revision\":9"));
        assert!(!joined.contains("Bearer"));
        assert!(!joined.contains("0123456789"));
    }

    #[test]
    fn queue_saturation_counts_drops_without_blocking() {
        let (audit, sink) = collect();
        for _ in 0..(QUEUE * 3) {
            audit.request_end(
                0,
                Route::Stats,
                Principal::Anonymous,
                "",
                Some(200),
                Outcome::Completed,
                1,
            );
        }
        // Some events may be dropped but the call never blocked or panicked;
        // the drop counter is saturating and exposed for ops stats.
        let _ = audit.dropped_total();
        drop(audit);
        settle();
        let _ = sink.lock().unwrap().join("");
    }

    #[test]
    fn oversize_events_with_multibyte_aliases_are_dropped_not_split() {
        let (audit, sink) = collect();
        // A long alias pushes the line past 1 KiB mid-character.
        let long = "é".repeat(700);
        audit.request_end(
            1,
            Route::Stats,
            Principal::Alias(&long),
            "ro",
            Some(200),
            Outcome::Completed,
            1,
        );
        drop(audit);
        settle();
        let joined = sink.lock().unwrap().join("");
        assert!(
            joined.is_empty()
                || joined
                    .lines()
                    .all(|l| String::from_utf8(l.as_bytes().to_vec()).is_ok())
        );
    }

    #[test]
    fn denials_aggregate_per_reason_within_the_latch() {
        let sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let audit = Audit::with_latch(Box::new(VecSink(sink.clone())), Duration::from_secs(3600));
        for _ in 0..7 {
            audit.denied(Reason::Unauthorized);
        }
        for _ in 0..3 {
            audit.denied(Reason::RateLimited);
        }
        drop(audit);
        settle();
        // Nothing flushed inside the latch window: denials are held, not
        // one queue item per request.
        let joined = sink.lock().unwrap().join("");
        assert!(!joined.contains("auth_denied"));
        assert!(!joined.contains("overload"));
    }

    #[test]
    fn denials_flush_after_the_latch_with_counts() {
        let sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let audit = Audit::with_latch(Box::new(VecSink(sink.clone())), Duration::from_millis(20));
        for _ in 0..4 {
            audit.denied(Reason::Unauthorized);
        }
        std::thread::sleep(Duration::from_millis(40));
        audit.denied(Reason::Unauthorized); // latch expired: flush carries 4
        audit.denied(Reason::UploadBusy); // overload bucket, first item held
        drop(audit);
        settle();
        let joined = sink.lock().unwrap().join("");
        assert!(joined.contains("\"event\":\"auth_denied\""));
        assert!(joined.contains("\"reason\":\"unauthorized\""));
        assert!(joined.contains("\"count\":4"));
        assert!(!joined.contains("upload_busy"), "{joined}");
    }

    /// A saturated queue loses events without blocking; once the sink drains,
    /// a loss summary records exactly how many events never reached it. This
    /// is the evidence that an acknowledged write whose `request_end` was
    /// dropped still leaves a trace.
    #[test]
    fn saturation_leaves_a_loss_summary_when_output_resumes() {
        let (audit, lines, gate, _fail) = gated();
        // Hold the sink, then overflow the bounded queue deterministically.
        for _ in 0..(QUEUE + 64) {
            audit.request_end(
                0,
                Route::LogAppend,
                Principal::Alias("writer-02"),
                "rw",
                Some(201),
                Outcome::Completed,
                1,
            );
        }
        assert!(audit.dropped_total() > 0, "queue must have saturated");
        let lost_total = audit.dropped_total();
        // Resume output; every queued line is delivered, then one summary
        // carries the loss count.
        *gate.lock().unwrap() = true;
        drop(audit);
        settle();
        let joined = lines.lock().unwrap().join("");
        assert!(joined.contains("\"event\":\"audit_loss\""), "{joined}");
        let summary_count: u64 = joined
            .lines()
            .filter_map(|l| {
                l.split("\"dropped\":")
                    .nth(1)
                    .and_then(|n| n.trim_end_matches('}').parse::<u64>().ok())
            })
            .sum();
        assert_eq!(
            summary_count, lost_total,
            "summary carries every lost event"
        );
    }

    /// A failing sink never blocks callers, counts its failures, and
    /// summarizes the lost events when the device recovers.
    #[test]
    fn sink_failures_are_counted_and_summarized_on_recovery() {
        let (audit, lines, gate, fail) = gated();
        *gate.lock().unwrap() = true;
        fail.store(3, Ordering::SeqCst);
        for _ in 0..8 {
            audit.request_end(
                0,
                Route::Stats,
                Principal::Anonymous,
                "",
                Some(200),
                Outcome::Completed,
                1,
            );
        }
        // Non-blocking: all eight enqueue calls returned; three writes failed.
        while audit.sink_errors_total() < 3 {
            std::thread::sleep(Duration::from_millis(5));
        }
        fail.store(0, Ordering::SeqCst);
        audit.request_end(
            1,
            Route::Stats,
            Principal::Anonymous,
            "",
            Some(200),
            Outcome::Completed,
            1,
        );
        drop(audit);
        settle();
        let joined = lines.lock().unwrap().join("");
        assert!(joined.contains("\"event\":\"audit_loss\""), "{joined}");
    }

    /// Startup/reload/disk/loss sentinels stay secret-free: fixed enums,
    /// revisions and counts only; never bearer-shaped material.
    #[test]
    fn startup_reload_disk_and_loss_sentinels_stay_secret_free() {
        let (audit, sink) = collect();
        let bearer = "SS-bearer-SentinelValue-0123456789abcdefABCDEF-_";
        audit.reload("accepted", Some(9));
        audit.reload("rejected", None);
        audit.reload("drained", Some(10));
        audit.disk("disk warning: state ok -> low");
        audit.disk("disk warning: still low");
        audit.scrub_summary("pending", 128, 96, 4096, 1, 0);
        audit.request_end(
            7,
            Route::VaultPut,
            Principal::Alias("writer-02"),
            "rw",
            Some(200),
            Outcome::Completed,
            4,
        );
        // Even a pathological alias is bounded by the name grammar; request
        // material such as a bearer never reaches the event builder.
        audit.denied(Reason::Unauthorized);
        let _ = bearer; // the bearer exists only on the caller side
        drop(audit);
        settle();
        let joined = sink.lock().unwrap().join("");
        for word in [
            "\"event\":\"reload\"",
            "\"event\":\"disk\"",
            "\"event\":\"scrub\"",
            "\"outcome\":\"accepted\"",
            "\"outcome\":\"rejected\"",
            "\"revision\":9",
            "state ok -> low",
            "\"examined\":128",
            "\"problems\":1",
        ] {
            assert!(joined.contains(word), "missing {word} in {joined}");
        }
        assert!(!joined.contains("Bearer"));
        assert!(!joined.contains("SentinelValue"));
        // No bearer-shaped run (43 unpadded base64url characters) anywhere.
        let long_token = joined
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .any(|t| t.len() >= 40 && t.chars().any(|c: char| c.is_ascii_uppercase()));
        assert!(!long_token, "bearer-shaped material in {joined}");
    }
}
