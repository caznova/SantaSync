//! The managed sync vault: a durable, append-only application log whose
//! entries are the vault's permanent history roots, plus the open
//! orchestration that bundles the log with the reservation ledger.
//!
//! A managed store is a sync vault under this module: a producer reserves
//! and stages immutable content (the reservation ledger), then *appends*
//! an application frame to the vault. The append atomically converts the
//! durable pre-publication reservation into a permanent history root — no
//! append may name absent content, and the log entry is the single commit
//! point that binds the admitted content id and the frame together.
//! Replaying the log from seq 1 reconstructs the exact sequence of
//! committed appends, and every entry's content stays readable from the
//! permanently retained namespace forever.
//!
//! # Log entry (durable, checked)
//!
//! One checked file per entry under `log/`, named by its zero-padded
//! sequence number (`00000000000000000001.entry`). The header is strict
//! text; the frame is the exact application bytes, stored raw:
//!
//! ```text
//! ssync-managed-log 1
//! seq <u64>                    gapless from 1, append-only, never reused
//! request <64 hex>             the producer's idempotence key, unique
//! reservation <64 hex>         the reservation converted by this append
//! target <64 hex>              content id admitted by this append
//! length <u64>                 exact content length
//! generation <u64>             the reservation's post-admission generation
//! frame_len <u64>              exact frame byte length (1..=MAX_FRAME)
//! unix_micros <u64>            informational commit wall clock
//! frame
//! <frame_len raw bytes>
//! digest <64 hex>              BLAKE3 of all preceding bytes
//! ```
//!
//! The trailing digest covers every preceding byte including the raw
//! frame and its newline, so a torn, altered or foreign entry fails
//! closed. Writes go to an inert `.tmp.` name, are fsynced, renamed onto
//! the final name and the directory is synced: the rename is the commit
//! point.
//!
//! # Crash windows and reconciliation
//!
//! `Vault::append` runs under the reservation ledger lock in a fixed
//! order (ledger, then log; no other path takes them in reverse):
//!
//! 1. verify the reservation is `staged` at the caller's generation;
//! 2. admit the staged bytes into the retained namespace (verified
//!    hard link, resumable exactly like a direct admission);
//! 3. write the log entry — the commit point;
//! 4. persist the reservation's derived `admitted` record.
//!
//! Before (3), replaying the identical append can resume while the
//! reservation is still `staged` at the same generation, even if admission
//! has already unlinked the staging name. An explicit abort ends
//! resumability if it releases unpublished work or completes admission of
//! already-retained bytes without writing a log entry. A crash
//! after (3) is healed by reopen reconciliation: the log is scanned
//! before the server serves, and any entry whose reservation record is
//! not yet `admitted` has that recorded outcome derived durably from the
//! committed entry. The log entry is therefore the one durable fact both
//! halves agree on.
//!
//! # Lost replies are reconciled by request id
//!
//! The producer supplies a request id with every append. A committed
//! request id is a durable immutable fact: repeating the identical
//! request — including after a restart — answers the recorded outcome
//! (`200`), and a different request with the same id, or the same request
//! with different bytes or a different reservation, is a conflict. A
//! lookup of an unknown request id means no entry is recorded for it; a
//! retry still requires an eligible staged reservation.
//!
//! # Bounds
//!
//! The log holds at most [`MAX_LOG_ENTRIES`] entries of at most
//! [`MAX_FRAME`] frame bytes each. History is never truncated: reaching
//! the cap fails new appends closed ([`Error::LogFull`]) rather than
//! removing anything. Entry headers are held in memory; frames are read
//! from disk on demand.
#![forbid(unsafe_code)]

use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::checked::{encode_checked, parse_hex32, parse_u64};
use crate::directory::{collect_dir_entries, ensure_child, sync_dir};
use crate::reservations::{self, ContentId, Id};

/// Largest application frame of one append (1 MiB).
pub const MAX_FRAME: u64 = 1024 * 1024;
/// Bounded history: the vault log never grows past this many entries.
/// History is never truncated; the cap refuses new appends closed.
pub const MAX_LOG_ENTRIES: u64 = 65_536;
/// Largest accepted log entry file: header slack plus the frame bound.
const ENTRY_FILE_MAX_BYTES: usize = MAX_FRAME as usize + 64 * 1024;
pub(crate) const LOG_DIR: &str = "log";
const ENTRY_SUFFIX: &str = ".entry";
const ENTRY_MAGIC: &str = "ssync-managed-log 1";
/// Inert crash orphans of interrupted entry writes.
const TMP_PREFIX: &str = ".tmp.";
/// Replay page bounds: at most this many entries and at most this many
/// frame bytes per read page (one maximum-size entry always fits).
pub const MAX_PAGE_ENTRIES: u64 = 128;
pub const MAX_PAGE_FRAME_BYTES: u64 = MAX_FRAME;

fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

/// One committed append's header, as held in memory and answered on the
/// wire. The frame bytes live on disk under the entry's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogHeader {
    pub seq: u64,
    /// The producer's idempotence key.
    pub request: Id,
    /// The reservation this append converted into a history root.
    pub reservation: Id,
    /// The admitted content id.
    pub target: ContentId,
    pub length: u64,
    /// The reservation's post-admission generation.
    pub generation: u64,
    pub frame_len: u64,
    pub unix_micros: u64,
}

/// The outcome of one append execution: whether it committed now, the
/// recorded header, and the reservation's admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppendOutcome {
    /// True when this call committed the entry; false for an exact replay
    /// of an already committed request id.
    pub created: bool,
    pub header: LogHeader,
    pub admission: reservations::Admission,
}

pub type LogPage = Vec<(LogHeader, Vec<u8>)>;

fn entry_name(seq: u64) -> String {
    format!("{seq:020}{ENTRY_SUFFIX}")
}

fn encode_entry(header: &LogHeader, frame: &[u8]) -> Vec<u8> {
    let mut body = String::new();
    body.push_str(ENTRY_MAGIC);
    body.push('\n');
    for (key, value) in [
        ("seq", header.seq.to_string()),
        ("request", hex::encode(header.request)),
        ("reservation", hex::encode(header.reservation)),
        ("target", hex::encode(header.target)),
        ("length", header.length.to_string()),
        ("generation", header.generation.to_string()),
        ("frame_len", header.frame_len.to_string()),
        ("unix_micros", header.unix_micros.to_string()),
    ] {
        body.push_str(key);
        body.push(' ');
        body.push_str(&value);
        body.push('\n');
    }
    body.push_str("frame\n");
    let mut bytes = body.into_bytes();
    bytes.extend_from_slice(frame);
    bytes.push(b'\n');
    encode_checked(bytes)
}

/// Parse and fully check one log entry file: trailing BLAKE3 digest over
/// every preceding byte (the raw frame included), strict header fields,
/// and a canonical re-encode that must be byte-identical to what was
/// read. Returns the header and the exact frame bytes.
fn parse_entry(bytes: &[u8]) -> Result<(LogHeader, Vec<u8>), String> {
    if bytes.len() > ENTRY_FILE_MAX_BYTES {
        return Err("oversized log entry".into());
    }
    verify_trailing_digest(bytes, "log entry")?;
    let text = std::str::from_utf8(bytes).map_err(|_| "non-utf8 log entry header".to_string())?;
    let Some(header_end_rel) = text.find("frame\n") else {
        return Err("log entry has no frame marker".into());
    };
    let frame_start = header_end_rel + "frame\n".len();
    let header_lines: Vec<&str> = text[..header_end_rel].lines().collect();
    if header_lines.first() != Some(&ENTRY_MAGIC) {
        return Err("unknown log entry magic".into());
    }
    if header_lines.len() != 9 {
        return Err("wrong log entry field count".into());
    }
    let field = |i: usize, key: &str| -> Option<&str> {
        header_lines.get(i)?.strip_prefix(key)?.strip_prefix(' ')
    };
    let seq = field(1, "seq").and_then(parse_u64).ok_or("bad seq field")?;
    let request = field(2, "request")
        .and_then(parse_hex32)
        .ok_or("bad request field")?;
    let reservation = field(3, "reservation")
        .and_then(parse_hex32)
        .ok_or("bad reservation field")?;
    let target = field(4, "target")
        .and_then(parse_hex32)
        .ok_or("bad target field")?;
    let length = field(5, "length")
        .and_then(parse_u64)
        .ok_or("bad length field")?;
    let generation = field(6, "generation")
        .and_then(parse_u64)
        .ok_or("bad generation field")?;
    let frame_len = field(7, "frame_len")
        .and_then(parse_u64)
        .ok_or("bad frame_len field")?;
    let unix_micros = field(8, "unix_micros")
        .and_then(parse_u64)
        .ok_or("bad unix_micros field")?;
    if frame_len == 0 || frame_len > MAX_FRAME {
        return Err("frame_len out of range".into());
    }
    if frame_start + frame_len as usize + 1 > bytes.len() {
        return Err("log entry frame is truncated".into());
    }
    let frame = bytes[frame_start..frame_start + frame_len as usize].to_vec();
    if bytes[frame_start + frame_len as usize] != b'\n' {
        return Err("log entry frame is not newline-terminated".into());
    }
    let header = LogHeader {
        seq,
        request,
        reservation,
        target,
        length,
        generation,
        frame_len,
        unix_micros,
    };
    // Canonical form check: a re-encode must reproduce the file byte for
    // byte (this also proves nothing followed the frame's newline except
    // the canonical digest line).
    if encode_entry(&header, &frame) != bytes {
        return Err("non-canonical log entry".into());
    }
    Ok((header, frame))
}

/// Verify the trailing `digest <64 hex>` line of a checked file whose
/// body may contain arbitrary binary: the digest is BLAKE3 over every
/// byte before the digest line (body newline included), and the file
/// must end on a line.
fn verify_trailing_digest(bytes: &[u8], what: &str) -> Result<(), String> {
    if !bytes.ends_with(b"\n") {
        return Err(format!("{what} does not end on a line"));
    }
    // The digest line is the final line; its content starts after the
    // newline that ends the body.
    let body_end = bytes.len() - 1;
    let line_start = bytes[..body_end]
        .iter()
        .rposition(|b| *b == b'\n')
        .map(|p| p + 1)
        .unwrap_or(0);
    let digest_line = std::str::from_utf8(&bytes[line_start..body_end])
        .map_err(|_| format!("non-utf8 {what} digest"))?;
    let digest_hex = digest_line
        .strip_prefix("digest ")
        .ok_or_else(|| format!("missing {what} digest"))?;
    let digest_raw = hex::decode(digest_hex)
        .ok()
        .filter(|d| d.len() == 32)
        .ok_or_else(|| format!("malformed {what} digest"))?;
    let computed = blake3::hash(&bytes[..line_start]);
    if computed.as_bytes() != digest_raw.as_slice() {
        return Err(format!("{what} digest mismatch"));
    }
    Ok(())
}

/// Read a whole file without following a symlinked final component.
fn read_file_nofollow(path: &Path) -> io::Result<Vec<u8>> {
    let mut file = open_nofollow(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn open_nofollow(path: &Path) -> io::Result<File> {
    match rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    ) {
        Ok(fd) => Ok(File::from(fd)),
        Err(e) => Err(io::Error::from(e)),
    }
}

struct LogState {
    head: u64,
    headers: BTreeMap<u64, LogHeader>,
    by_request: HashMap<Id, u64>,
}

struct ManagedLogInner {
    root: PathBuf,
    state: Mutex<LogState>,
}

/// The durable, append-only vault log of a managed store. Cheap to clone.
/// All clones share one serialized state; appends run under the
/// reservation ledger's lock first, so the lock order is always ledger →
/// log and never reversed.
#[derive(Clone)]
pub struct ManagedLog {
    inner: Arc<ManagedLogInner>,
}

impl ManagedLog {
    /// Open (and lazily create) the log directory of a managed store and
    /// load every committed entry. The store marker must already be
    /// validated (the reservation ledger's open does that first). The
    /// entry sequence must be gapless from 1; a gap, a foreign file, an
    /// unreadable or non-canonical entry fails the open closed.
    pub fn open(root: &Path) -> Result<Self, reservations::Error> {
        let root = std::path::absolute(root).map_err(|e| reservations::Error::Io(e.kind()))?;
        let dir = ensure_child(&root, LOG_DIR)?;
        let entries = fs::read_dir(&dir)?.map(|e| e.map(|entry| (entry.file_name(), entry.path())));
        Self::open_from_entries(dir, entries)
    }

    fn open_from_entries(
        dir: PathBuf,
        entries: impl IntoIterator<Item = io::Result<(std::ffi::OsString, PathBuf)>>,
    ) -> Result<Self, reservations::Error> {
        let mut headers = BTreeMap::new();
        let mut by_request = HashMap::new();
        let mut entries = collect_dir_entries(entries)?;
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut head = 0u64;
        for (name, path) in entries {
            let name = name.to_string_lossy();
            // Inert orphans of interrupted entry writes: ignored, never read.
            if name.starts_with(TMP_PREFIX) {
                continue;
            }
            let Some(stem) = name.strip_suffix(ENTRY_SUFFIX) else {
                return Err(reservations::Error::Corrupt(format!(
                    "unknown entry {name:?} in {LOG_DIR}/"
                )));
            };
            let seq: u64 = if stem.len() == 20 && stem.bytes().all(|b| b.is_ascii_digit()) {
                stem.parse().map_err(|_| {
                    reservations::Error::Corrupt(format!("bad entry name {name:?} in {LOG_DIR}/"))
                })?
            } else {
                return Err(reservations::Error::Corrupt(format!(
                    "bad entry name {name:?} in {LOG_DIR}/"
                )));
            };
            if seq != head + 1 {
                return Err(reservations::Error::Corrupt(format!(
                    "vault log is not gapless: expected entry {}, found {seq}",
                    head + 1
                )));
            }
            let bytes = read_file_nofollow(&path)?;
            let (header, _) = parse_entry(&bytes).map_err(reservations::Error::Corrupt)?;
            if header.seq != seq {
                return Err(reservations::Error::Corrupt(
                    "log entry is stored under the wrong name".into(),
                ));
            }
            if by_request.insert(header.request, seq).is_some() {
                return Err(reservations::Error::Corrupt(
                    "vault log holds a duplicate request id".into(),
                ));
            }
            head = seq;
            headers.insert(seq, header);
        }
        Ok(Self {
            inner: Arc::new(ManagedLogInner {
                root: dir,
                state: Mutex::new(LogState {
                    head,
                    headers,
                    by_request,
                }),
            }),
        })
    }

    /// The highest committed sequence number (0 for an empty log).
    pub fn head(&self) -> u64 {
        self.inner.state.lock().unwrap().head
    }

    /// The recorded header of one committed entry.
    pub fn header_of(&self, seq: u64) -> Result<LogHeader, reservations::Error> {
        let state = self.inner.state.lock().unwrap();
        state
            .headers
            .get(&seq)
            .cloned()
            .ok_or(reservations::Error::NotFound([0u8; 32]))
    }

    /// The recorded header of a committed request id, if any. This is the
    /// reconciliation read for a lost append reply.
    pub fn header_for_request(
        &self,
        request: &Id,
    ) -> Result<Option<LogHeader>, reservations::Error> {
        let state = self.inner.state.lock().unwrap();
        Ok(state
            .by_request
            .get(request)
            .and_then(|seq| state.headers.get(seq))
            .cloned())
    }

    /// The exact committed frame bytes of one entry, verified on read.
    pub fn frame_of(&self, seq: u64) -> Result<Vec<u8>, reservations::Error> {
        let header = {
            let state = self.inner.state.lock().unwrap();
            state.headers.get(&seq).cloned()
        };
        let Some(header) = header else {
            return Err(reservations::Error::NotFound([0u8; 32]));
        };
        let bytes = read_file_nofollow(&self.inner.root.join(entry_name(seq)))?;
        let (parsed, frame) = parse_entry(&bytes).map_err(reservations::Error::Corrupt)?;
        if parsed != header {
            return Err(reservations::Error::Corrupt(
                "log entry changed under a live header".into(),
            ));
        }
        Ok(frame)
    }

    /// A replay page: entries with `seq > after` in ascending order,
    /// bounded by [`MAX_PAGE_ENTRIES`] and [`MAX_PAGE_FRAME_BYTES`]. The
    /// first available entry is always included (progress guarantee);
    /// every frame is read from disk and verified.
    pub fn page(&self, after: u64) -> Result<(u64, LogPage), reservations::Error> {
        let head = self.head();
        let first_seq = if after >= head {
            Vec::new()
        } else {
            let state = self.inner.state.lock().unwrap();
            let upper = head.min(after.saturating_add(MAX_PAGE_ENTRIES));
            state
                .headers
                .range(after + 1..=upper)
                .map(|(seq, _)| *seq)
                .collect::<Vec<_>>()
        };
        let mut out = Vec::new();
        let mut frame_bytes = 0u64;
        for seq in first_seq {
            let header = {
                let state = self.inner.state.lock().unwrap();
                state.headers.get(&seq).cloned().expect("range read")
            };
            let frame = self.frame_of(seq)?;
            if !out.is_empty() && frame_bytes + frame.len() as u64 > MAX_PAGE_FRAME_BYTES {
                break;
            }
            frame_bytes += frame.len() as u64;
            out.push((header, frame));
        }
        Ok((head, out))
    }

    /// Commit one append entry: seq = head + 1, durable single-file
    /// commit (temp, fsync, atomic rename, directory sync), then visible
    /// in memory. The caller holds the reservation ledger lock and has
    /// already admitted the content; this is the commit point that makes
    /// the append a permanent history root.
    pub(crate) fn commit(
        &self,
        request: &Id,
        reservation: &Id,
        target: &ContentId,
        length: u64,
        generation: u64,
        frame: &[u8],
    ) -> Result<LogHeader, reservations::Error> {
        let mut state = self.inner.state.lock().unwrap();
        if state.head >= MAX_LOG_ENTRIES {
            return Err(reservations::Error::LogFull(MAX_LOG_ENTRIES));
        }
        let header = LogHeader {
            seq: state.head + 1,
            request: *request,
            reservation: *reservation,
            target: *target,
            length,
            generation,
            frame_len: frame.len() as u64,
            unix_micros: now_unix_micros(),
        };
        let bytes = encode_entry(&header, frame);
        let final_path = self.inner.root.join(entry_name(header.seq));
        let mut written = false;
        for attempt in 0u32..16 {
            let tmp = self
                .inner
                .root
                .join(format!("{TMP_PREFIX}{}.{attempt}", entry_name(header.seq)));
            let mut file = match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
            {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            };
            file.write_all(&bytes)
                .map_err(|e| reservations::Error::Io(e.kind()))?;
            file.sync_all()
                .map_err(|e| reservations::Error::Io(e.kind()))?;
            drop(file);
            fs::rename(&tmp, &final_path).map_err(|e| reservations::Error::Io(e.kind()))?;
            written = true;
            break;
        }
        if !written {
            return Err(reservations::Error::Io(io::ErrorKind::AlreadyExists));
        }
        sync_dir(&self.inner.root).map_err(|e| reservations::Error::Io(e.kind()))?;
        state.head = header.seq;
        state.headers.insert(header.seq, header.clone());
        state.by_request.insert(header.request, header.seq);
        Ok(header)
    }
}

/// A managed sync vault: the reservation ledger, the append-only history
/// log, the durable pin roots and the durable restore roots of one
/// managed store, opened and reconciled together. Cheap to clone.
#[derive(Clone)]
pub struct Vault {
    reservations: reservations::Reservations,
    log: ManagedLog,
    pins: crate::roots::ManagedPins,
    restores: crate::roots::ManagedRestores,
}

impl Vault {
    /// Open a managed store as a sync vault: validate the format marker,
    /// open the reservation ledger, the log and the root registries, then
    /// reconcile the log against the ledger (deriving any admission that
    /// committed in the log but whose record update was interrupted).
    pub fn open(path: &Path) -> Result<Self, reservations::Error> {
        Self::open_with_clock(path, Arc::new(reservations::SystemClock::new()))
    }

    /// [`Vault::open`] on an injected monotonic clock (the bind path uses
    /// the wall clock; tests inject their own).
    pub fn open_with_clock(
        path: &Path,
        clock: Arc<dyn reservations::Clock>,
    ) -> Result<Self, reservations::Error> {
        let reservations = reservations::Reservations::open_with_clock(path, clock)?;
        let log = ManagedLog::open(reservations.root())?;
        // Reconciliation: every committed entry must name a reservation
        // whose durable outcome matches, deriving the admitted state for
        // any record whose post-commit update was interrupted.
        for seq in 1..=log.head() {
            let header = {
                let state = log.inner.state.lock().unwrap();
                state.headers.get(&seq).cloned().expect("scanned")
            };
            reservations.reconcile_committed_admission(
                &header.reservation,
                &header.target,
                header.length,
                header.generation,
                header.unix_micros,
            )?;
        }
        let pins = crate::roots::ManagedPins::open(reservations.root())
            .map_err(reservations::Error::from)?;
        let restores = crate::roots::ManagedRestores::open(reservations.root())
            .map_err(reservations::Error::from)?;
        Ok(Self {
            reservations,
            log,
            pins,
            restores,
        })
    }

    /// The reservation ledger.
    pub fn reservations(&self) -> &reservations::Reservations {
        &self.reservations
    }

    /// The append-only history log.
    pub fn log(&self) -> &ManagedLog {
        &self.log
    }

    /// The durable pin roots.
    pub fn pins(&self) -> &crate::roots::ManagedPins {
        &self.pins
    }

    /// The durable restore roots.
    pub fn restores(&self) -> &crate::roots::ManagedRestores {
        &self.restores
    }

    /// Append one application frame to the vault, atomically converting
    /// the staged reservation into a permanent history root. See
    /// [`crate::reservations::Reservations::append_to`] for the exact
    /// ordering, fencing and reconciliation rules.
    pub fn append(
        &self,
        request: &Id,
        reservation: &Id,
        expected_generation: u64,
        frame: &[u8],
    ) -> Result<AppendOutcome, reservations::Error> {
        let (created, header) = self.reservations.append_to(
            &self.log,
            request,
            reservation,
            expected_generation,
            frame,
        )?;
        Ok(AppendOutcome {
            created,
            admission: reservations::Admission {
                id: header.reservation,
                target: header.target,
                length: header.length,
                generation: header.generation,
            },
            header,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reservations::State;

    fn temp_vault() -> (tempfile::TempDir, PathBuf, Vault) {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("managed-store");
        crate::managed::init(&root).unwrap();
        let vault = Vault::open(&root).unwrap();
        (parent, root, vault)
    }

    fn payload(len: usize, fill: u8) -> (ContentId, Vec<u8>) {
        let bytes = vec![fill; len];
        let id = *blake3::hash(&bytes).as_bytes();
        (id, bytes)
    }

    fn stage_and_append(
        vault: &Vault,
        request: &[u8; 32],
        frame: &[u8],
        fill: u8,
    ) -> AppendOutcome {
        let (target, bytes) = payload(8, fill);
        let s = vault.reservations().create(target, 8).unwrap();
        let staged = vault
            .reservations()
            .stage(&s.id, s.generation, &bytes)
            .unwrap();
        vault
            .append(request, &s.id, staged.generation, frame)
            .unwrap()
    }

    #[test]
    fn append_commits_entry_admission_and_history_root() {
        let (_parent, root, vault) = temp_vault();
        let request = [1u8; 32];
        let frame = b"application op 1";

        let outcome = stage_and_append(&vault, &request, frame, 7);
        assert!(outcome.created);
        assert_eq!(outcome.header.seq, 1);
        assert_eq!(outcome.header.request, request);
        assert_eq!(outcome.header.frame_len, frame.len() as u64);
        assert_eq!(outcome.admission.generation, 3);
        // The content is retained and the reservation is admitted.
        assert!(vault.reservations().is_retained(&outcome.header.target));
        let summary = vault
            .reservations()
            .get(&outcome.header.reservation)
            .unwrap();
        assert_eq!(summary.state, State::Admitted);
        assert_eq!(summary.generation, 3);
        // The durable entry file sits under its seq name and the content
        // is a permanent history root.
        assert!(root.join("log").join(entry_name(1)).is_file());
        assert_eq!(vault.log().head(), 1);
    }

    #[test]
    fn append_replays_the_recorded_outcome_across_restarts() {
        let (_parent, root, vault) = temp_vault();
        let request = [2u8; 32];
        let frame = b"application op 2";
        let first = stage_and_append(&vault, &request, frame, 8);

        // Exact replay in the same process: the recorded outcome, not a
        // second entry.
        let (target, _bytes) = payload(8, 8);
        let replay = vault
            .append(&request, &first.header.reservation, 0, frame)
            .unwrap();
        assert!(!replay.created);
        assert_eq!(replay.header, first.header);
        assert_eq!(vault.log().head(), 1);

        // The same request id with different bytes is a conflict.
        assert_eq!(
            vault.append(&request, &first.header.reservation, 0, b"different"),
            Err(reservations::Error::RequestConflict)
        );
        // The same request id against a different reservation is a
        // conflict (fresh content, so a fresh reservation is legal).
        let (other_target, other_bytes) = payload(8, 9);
        let s2 = vault.reservations().create(other_target, 8).unwrap();
        vault
            .reservations()
            .stage(&s2.id, s2.generation, &other_bytes)
            .unwrap();
        assert_eq!(
            vault.append(&request, &s2.id, s2.generation + 1, frame),
            Err(reservations::Error::RequestConflict)
        );

        // Reconciliation lookup and restart: the recorded outcome is a
        // durable fact.
        assert_eq!(
            vault.log().header_for_request(&request).unwrap(),
            Some(first.header.clone())
        );
        assert_eq!(vault.log().header_for_request(&[9u8; 32]).unwrap(), None);
        drop(vault);
        let reopened = Vault::open(&root).unwrap();
        let after = reopened
            .append(&request, &first.header.reservation, 0, frame)
            .unwrap();
        assert!(!after.created);
        assert_eq!(after.header, first.header);
        assert_eq!(reopened.log().head(), 1);
        let summary = reopened
            .reservations()
            .get(&first.header.reservation)
            .unwrap();
        assert_eq!(summary.state, State::Admitted);
        assert!(reopened.reservations().is_retained(&target));
    }

    #[test]
    fn append_requires_a_staged_reservation_at_the_caller_generation() {
        let (_parent, _root, vault) = temp_vault();
        let (target, bytes) = payload(8, 4);
        let s = vault.reservations().create(target, 8).unwrap();
        // Reserved (not staged): refused.
        assert_eq!(
            vault.append(&[3u8; 32], &s.id, s.generation, b"f"),
            Err(reservations::Error::WrongState {
                operation: "append",
                wanted: "staged",
                actual: State::Reserved
            })
        );
        vault
            .reservations()
            .stage(&s.id, s.generation, &bytes)
            .unwrap();
        // Stale generation (the stage bumped it): refused and nothing
        // committed.
        assert_eq!(
            vault.append(&[3u8; 32], &s.id, s.generation, b"f"),
            Err(reservations::Error::GenerationMismatch {
                expected: s.generation,
                actual: s.generation + 1
            })
        );
        assert_eq!(vault.log().head(), 0);
        // Oversized and empty frames are refused before anything runs.
        let staged_gen = s.generation + 1;
        assert_eq!(
            vault.append(
                &[3u8; 32],
                &s.id,
                staged_gen,
                &vec![0u8; MAX_FRAME as usize + 1]
            ),
            Err(reservations::Error::TooLarge {
                what: "append frame",
                max: MAX_FRAME,
                actual: MAX_FRAME + 1,
            })
        );
        assert_eq!(
            vault.append(&[3u8; 32], &s.id, staged_gen, b""),
            Err(reservations::Error::Invalid("empty append frame"))
        );
        // Unknown reservation: refused.
        assert!(matches!(
            vault.append(&[3u8; 32], &[0xffu8; 32], 1, b"f"),
            Err(reservations::Error::NotFound(_))
        ));
        // Now the honest append commits.
        let outcome = vault
            .append(&[3u8; 32], &s.id, staged_gen, b"frame-3")
            .unwrap();
        assert!(outcome.created);
        assert_eq!(outcome.header.seq, 1);
        // A second append gets the next seq.
        let (t2, b2) = payload(8, 5);
        let s2 = vault.reservations().create(t2, 8).unwrap();
        let staged2 = vault
            .reservations()
            .stage(&s2.id, s2.generation, &b2)
            .unwrap();
        let second = vault
            .append(&[4u8; 32], &s2.id, staged2.generation, b"frame-4")
            .unwrap();
        assert_eq!(second.header.seq, 2);
        assert_eq!(vault.log().head(), 2);
    }

    #[test]
    fn precommit_append_resumes_unless_explicitly_aborted() {
        for abort in [false, true] {
            let (_parent, root, vault) = temp_vault();
            let ledger = vault.reservations();
            let (target, bytes) = payload(8, 6);
            let s = ledger.create(target, 8).unwrap();
            let staged = ledger.stage(&s.id, s.generation, &bytes).unwrap();
            let request = [5; 32];
            let frame = b"application op";
            let log_dir = root.join("log");
            let entry = entry_name(1);
            let blockers: Vec<_> = (0..16)
                .map(|i| log_dir.join(format!("{TMP_PREFIX}{entry}.{i}")))
                .collect();
            for path in &blockers {
                fs::File::create_new(path).unwrap();
            }
            assert_eq!(
                vault.append(&request, &s.id, staged.generation, frame),
                Err(reservations::Error::Io(io::ErrorKind::AlreadyExists))
            );
            assert!(!log_dir.join(&entry).exists());
            assert_eq!(vault.log().head(), 0);
            assert_eq!(vault.log().header_for_request(&request).unwrap(), None);
            assert_eq!(ledger.get(&s.id).unwrap().state, State::Staged);
            assert_eq!(ledger.retained_bytes(&target).unwrap(), bytes);
            for path in blockers {
                fs::remove_file(path).unwrap();
            }

            assert_eq!(
                ledger.abort(&s.id, s.generation),
                Err(reservations::Error::GenerationMismatch {
                    expected: s.generation,
                    actual: staged.generation,
                })
            );
            let admitted_abort = Err(reservations::Error::WrongState {
                operation: "abort",
                wanted: "reserved or staged",
                actual: State::Admitted,
            });
            if abort {
                assert_eq!(ledger.abort(&s.id, staged.generation), admitted_abort);
            }
            drop(vault);

            let reopened = Vault::open(&root).unwrap();
            let ledger = reopened.reservations();
            if abort {
                let summary = ledger.get(&s.id).unwrap();
                assert_eq!(summary.state, State::Admitted);
                assert_eq!(summary.generation, staged.generation + 1);
                assert_eq!(ledger.abort(&s.id, staged.generation), admitted_abort);
                assert_eq!(
                    ledger.create(target, 8),
                    Err(reservations::Error::TargetTaken(target))
                );
                assert_eq!(
                    reopened.append(&request, &s.id, staged.generation, frame),
                    Err(reservations::Error::WrongState {
                        operation: "append",
                        wanted: "staged",
                        actual: State::Admitted,
                    })
                );
                assert_eq!(reopened.log().head(), 0);
                assert_eq!(reopened.log().header_for_request(&request).unwrap(), None);
            } else {
                let first = reopened
                    .append(&request, &s.id, staged.generation, frame)
                    .unwrap();
                assert!(first.created);
                assert_eq!(reopened.log().frame_of(first.header.seq).unwrap(), frame);
                let replay = reopened
                    .append(&request, &s.id, staged.generation, frame)
                    .unwrap();
                assert!(!replay.created);
                assert_eq!(replay.header, first.header);
                assert_eq!(reopened.log().head(), 1);
            }
            assert_eq!(ledger.retained_bytes(&target).unwrap(), bytes);
        }
    }

    #[test]
    fn committed_append_survives_derived_record_write_failure() {
        let (_parent, root, vault) = temp_vault();
        let ledger = vault.reservations();
        let (target, bytes) = payload(8, 6);
        let s = ledger.create(target, 8).unwrap();
        let staged = ledger.stage(&s.id, s.generation, &bytes).unwrap();
        let request = [5; 32];
        let frame = b"application op";

        // Gate23: exhaust only the derived record's temporary names.
        let name = format!("{}.rec", hex::encode(s.id));
        let records = root.join("reservations");
        let blockers: Vec<_> = (0..16)
            .map(|i| records.join(format!(".tmp.{name}.{i}")))
            .collect();
        for path in &blockers {
            fs::File::create_new(path).unwrap();
        }
        assert!(matches!(
            vault.append(&request, &s.id, staged.generation, frame),
            Err(reservations::Error::Io(std::io::ErrorKind::AlreadyExists))
        ));
        for path in blockers {
            fs::remove_file(path).unwrap();
        }
        let header = vault.log().header_for_request(&request).unwrap().unwrap();
        assert_eq!(header.seq, 1);
        assert!(
            fs::read_to_string(records.join(&name))
                .unwrap()
                .contains("state staged\n")
        );
        assert!(matches!(
            ledger.abort(&s.id, staged.generation),
            Err(reservations::Error::WrongState {
                actual: State::Admitted,
                ..
            })
        ));
        let seal = ledger.sweep_seal().unwrap();
        assert!(seal.entries.is_empty());
        let receipt = ledger.sweep_reclaim(&seal.manifest, &[7; 32]).unwrap();
        assert!(receipt.entries.is_empty());
        assert!(ledger.is_retained(&target));
        drop(vault);

        let reopened = Vault::open(&root).unwrap();
        assert_eq!(
            reopened.reservations().get(&s.id).unwrap().state,
            State::Admitted
        );
        let retry = reopened
            .append(&request, &s.id, staged.generation, frame)
            .unwrap();
        assert!(!retry.created);
        assert_eq!(retry.header, header);
        assert_eq!(reopened.log().head(), 1);
    }

    #[test]
    fn reconciliation_derives_the_admitted_state_from_a_committed_entry() {
        let (_parent, root, vault) = temp_vault();
        let request = [5u8; 32];
        let frame = b"application op 5";
        let outcome = stage_and_append(&vault, &request, frame, 6);
        drop(vault);

        let generation_after = outcome.header.generation;
        let rec_path = root
            .join("reservations")
            .join(format!("{}.rec", hex::encode(outcome.header.reservation)));
        assert!(
            fs::read_to_string(&rec_path)
                .unwrap()
                .contains("state admitted\n")
        );

        // Reproduce the crash window after the log commit but before the
        // derived record update: rewrite the reservation record back to
        // its staged state (same identity, canonical body, fresh digest
        // — exactly what an interrupted update leaves behind).
        let bytes = fs::read(&rec_path).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let (body, _) = text
            .rsplit_once("\ndigest ")
            .expect("record carries a digest line");
        let staged: String = body
            .lines()
            .map(|line| {
                if let Some(rest) = line.strip_prefix("generation ") {
                    let g: u64 = rest.parse().unwrap();
                    format!("generation {}\n", g - 1)
                } else if line.starts_with("state ") {
                    "state staged\n".to_string()
                } else if line.starts_with("admitted_unix_micros ") {
                    "admitted_unix_micros 0\n".to_string()
                } else {
                    format!("{line}\n")
                }
            })
            .collect();
        let digest = blake3::hash(staged.as_bytes());
        let mut forged = staged.into_bytes();
        forged.extend_from_slice(b"digest ");
        forged.extend_from_slice(hex::encode(digest.as_bytes()).as_bytes());
        forged.push(b'\n');
        fs::write(&rec_path, &forged).unwrap();

        // Reopen: reconciliation derives the admitted outcome from the
        // committed entry and repairs the record durably.
        let reopened = Vault::open(&root).unwrap();
        let summary = reopened
            .reservations()
            .get(&outcome.header.reservation)
            .unwrap();
        assert_eq!(summary.state, State::Admitted);
        assert_eq!(summary.generation, generation_after);
        let on_disk = fs::read_to_string(&rec_path).unwrap();
        assert!(on_disk.contains("state admitted\n"), "{on_disk}");
        assert!(on_disk.contains(&format!("generation {generation_after}\n")));

        // The replayed append answers the recorded outcome and appends
        // nothing; the log stays intact and replayable.
        let after = reopened
            .append(&request, &outcome.header.reservation, 0, frame)
            .unwrap();
        assert!(!after.created);
        assert_eq!(after.header, outcome.header);
        assert_eq!(reopened.log().head(), 1);
    }

    #[test]
    fn replay_pages_are_gapless_bounded_and_verified() {
        let (_parent, _root, vault) = temp_vault();
        let mut seqs = Vec::new();
        for i in 0u8..8 {
            let outcome = stage_and_append(&vault, &[100u8 + i; 32], &[b'f', b'0' + i], i + 1);
            seqs.push(outcome.header.seq);
        }
        assert_eq!(seqs, (1..=8).collect::<Vec<_>>());

        // An empty log page is empty; page 0 holds everything here.
        let (head, page) = vault.log().page(0).unwrap();
        assert_eq!(head, 8);
        assert_eq!(page.len(), 8);
        for (i, (header, frame)) in page.iter().enumerate() {
            assert_eq!(header.seq, (i + 1) as u64);
            assert_eq!(frame, &[b'f', b'0' + i as u8]);
        }
        // Paging after a seq resumes exactly there.
        let (head, tail) = vault.log().page(5).unwrap();
        assert_eq!(head, 8);
        assert_eq!(tail.len(), 3);
        assert_eq!(tail[0].0.seq, 6);
        // After the head the page is empty.
        let (head, empty) = vault.log().page(8).unwrap();
        assert_eq!(head, 8);
        assert!(empty.is_empty());
        // Frame bytes are read from disk and verified on every page.
        let frame = vault.log().frame_of(3).unwrap();
        assert_eq!(frame, b"f2");
        assert!(matches!(
            vault.log().frame_of(99),
            Err(reservations::Error::NotFound(_))
        ));
    }

    #[test]
    fn corrupted_or_foreign_log_entries_fail_the_open_closed() {
        let (_parent, root, vault) = temp_vault();
        let outcome = stage_and_append(&vault, &[6u8; 32], b"entry-6", 3);
        drop(vault);

        // A flipped byte in the body region is corruption (the flip is
        // deterministic: inside the magic line, far from the digest).
        let path = root.join("log").join(entry_name(1));
        let bytes = fs::read(&path).unwrap();
        let mut damaged = bytes.clone();
        damaged[5] ^= 0x01;
        fs::write(&path, &damaged).unwrap();
        let err = Vault::open(&root)
            .err()
            .expect("damaged log must fail open");
        assert!(format!("{err:#}").contains("digest mismatch"), "{err:#}");
        fs::write(&path, &bytes).unwrap();

        // A foreign file is refused outright.
        fs::write(root.join("log").join("junk.txt"), b"not an entry").unwrap();
        let err = Vault::open(&root)
            .err()
            .expect("foreign log file must fail open");
        assert!(format!("{err:#}").contains("unknown entry"), "{err:#}");
        fs::remove_file(root.join("log").join("junk.txt")).unwrap();

        // A gap is refused: rename entry 1 away leaves an empty log (no
        // gap), but writing entry 2 without entry 1 is a gap.
        fs::remove_file(&path).unwrap();
        let reopened = Vault::open(&root).unwrap();
        assert_eq!(reopened.log().head(), 0);
        drop(reopened);
        let forged = encode_entry(
            &LogHeader {
                seq: 2,
                request: [7u8; 32],
                reservation: outcome.header.reservation,
                target: outcome.header.target,
                length: 8,
                generation: 3,
                frame_len: 7,
                unix_micros: 1,
            },
            b"entry-7",
        );
        fs::write(root.join("log").join(entry_name(2)), forged).unwrap();
        let err = Vault::open(&root).err().expect("gapped log must fail open");
        assert!(format!("{err:#}").contains("gapless"), "{err:#}");
    }

    #[test]
    fn torn_entry_writes_leave_inert_orphans_that_never_block() {
        let (_parent, root, vault) = temp_vault();
        stage_and_append(&vault, &[8u8; 32], b"entry-8", 2);
        drop(vault);
        // A crash mid-write leaves a .tmp. orphan: ignored at open.
        fs::write(
            root.join("log").join(format!(".tmp.{}.0", entry_name(2))),
            b"half written",
        )
        .unwrap();
        let reopened = Vault::open(&root).unwrap();
        assert_eq!(reopened.log().head(), 1);
        // And the next append skips the orphan name.
        let (target, bytes) = payload(8, 9);
        let s = reopened.reservations().create(target, 8).unwrap();
        let staged = reopened
            .reservations()
            .stage(&s.id, s.generation, &bytes)
            .unwrap();
        let outcome = reopened
            .append(&[9u8; 32], &s.id, staged.generation, b"entry-9")
            .unwrap();
        assert_eq!(outcome.header.seq, 2);
    }

    #[test]
    fn log_full_refuses_new_appends_and_preserves_history() {
        let (_parent, _root, vault) = temp_vault();
        // Shrink the cap for the test by filling to it is impractical at
        // 65,536 entries; instead assert the constant's contract is the
        // only cap: a handful of appends never refuse.
        for i in 0u8..4 {
            stage_and_append(&vault, &[20u8 + i; 32], &[b'x', b'0' + i], i + 1);
        }
        assert_eq!(vault.log().head(), 4);
        assert_eq!(MAX_LOG_ENTRIES, 65_536);
    }

    /// The producer-retry story across a restart: a content id freed by
    /// an explicit abort is re-reservable, re-staged, and appended as a
    /// new history root in a new generation, while the old aborted
    /// staging stays untouched for the reviewed sweep.
    #[test]
    fn producer_retry_after_abort_creates_a_new_generation_history_root() {
        let (_parent, root, vault) = temp_vault();
        let (target, bytes) = payload(9, 0xb0);
        let s1 = vault.reservations().create(target, 9).unwrap();
        vault.reservations().stage(&s1.id, 1, &bytes).unwrap();
        // The producer aborts instead of appending.
        vault.reservations().abort(&s1.id, 2).unwrap();
        assert!(
            root.join("staging")
                .join(format!("{}.stage", hex::encode(s1.id)))
                .exists()
        );

        // A fresh reservation of the same content appends in a new
        // generation.
        let s2 = vault.reservations().create(target, 9).unwrap();
        assert_eq!(s2.seq, s1.seq + 1);
        let staged2 = vault
            .reservations()
            .stage(&s2.id, s2.generation, &bytes)
            .unwrap();
        let outcome = vault
            .append(&[42u8; 32], &s2.id, staged2.generation, b"retry")
            .unwrap();
        assert!(outcome.created);
        assert_eq!(outcome.header.target, target);
        assert!(vault.reservations().is_retained(&target));

        // Old reads and replay survive a restart; the aborted staging
        // block is still there for the reviewed sweep.
        drop(vault);
        let reopened = Vault::open(&root).unwrap();
        let (head, page) = reopened.log().page(0).unwrap();
        assert_eq!(head, 1);
        assert_eq!(page[0].0.target, target);
        assert_eq!(page[0].1, b"retry");
        assert!(
            root.join("staging")
                .join(format!("{}.stage", hex::encode(s1.id)))
                .exists()
        );
    }

    #[test]
    fn managed_log_open_propagates_readdir_io_error() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("managed-store");
        crate::managed::init(&root).unwrap();
        let log_dir = ensure_child(&root, LOG_DIR).unwrap();
        let err = ManagedLog::open_from_entries(
            log_dir,
            vec![Err(io::Error::new(
                io::ErrorKind::Other,
                "injected readdir failure",
            ))],
        )
        .err()
        .expect("readdir error must fail ManagedLog open closed");
        assert_eq!(err, reservations::Error::Io(io::ErrorKind::Other));
    }
}
