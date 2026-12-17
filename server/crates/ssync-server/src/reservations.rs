//! Durable managed-only staging reservations and admission of staged
//! immutable content into the permanently retained namespace.
//!
//! This slice is deliberately narrow. It adds no wire surface at all — no
//! route, no listener, no reply — so the wire contract is unchanged and
//! `docs/PROTOCOL.md` is untouched. It is a library subsystem on top of the
//! managed store format ([`crate::managed`]): a future managed runtime can
//! drive these calls from request handlers, but nothing in this build serves
//! them. Legacy v1 uploads (`crate::blobs`) and every sweep path (`crate::gc`)
//! are untouched and unreachable from here.
//!
//! # Managed-only
//!
//! [`Reservations::open`] validates the managed format marker first. A
//! legacy v1 vault (or any other directory) is refused with
//! [`Error::NotManaged`] and is never modified: reservations cannot leak
//! into the legacy namespace, and legacy data can never enter one.
//!
//! # Layout (created lazily under the managed root)
//!
//! ```text
//! <managed>/format           the managed marker (written by init-managed)
//! <managed>/reservations/    durable ledger: <64-hex>.rec per reservation
//! <managed>/staging/         private staged bytes: <64-hex>.stage (plus an
//!                            inert <64-hex>.stage.partial during a write)
//! <managed>/retained/        the permanently retained namespace,
//!                            <2-hex>/<62-hex> keyed by content id
//! <managed>/sweeps/          sealed sweep manifests and receipts
//! ```
//!
//! Staged bytes are invisible outside `staging/` until admission. The
//! retained namespace is permanent: nothing in this build (or reachable from
//! it) ever removes or replaces a retained entry.
//!
//! # Reservation record (durable, checked)
//!
//! Each reservation is one record file with a strict text form and a
//! trailing BLAKE3 digest over every preceding byte. The parser refuses
//! anything whose re-encoded canonical form is not byte-identical to what
//! was read, so a torn, altered or foreign record fails closed:
//!
//! ```text
//! ssync-reservation 2
//! id <64 hex>                  reservation id = BLAKE3("ssync/managed-reservation/1" ‖ target ‖ seq u64be)
//! seq <u64>                    per-store creation sequence, never reused
//! target <64 hex>              content id the staged bytes must hash to
//! length <u64>                 exact declared content length
//! generation <u64>             checked generation (fencing token)
//! state reserved|staged|admitted|released
//! lease_term_micros <u64>
//! grace_term_micros <u64>
//! created_unix_micros <u64>   informational wall clock
//! admitted_unix_micros <u64>   informational; 0 unless admitted
//! released_unix_micros <u64>   wall clock of the explicit producer abort;
//!                              0 unless released; the only eligibility
//!                              anchor for physical reclamation, so it
//!                              must survive restarts and cannot use the
//!                              process-local monotonic clock
//! digest <64 hex>              BLAKE3 of all preceding bytes
//! ```
//!
//! Record writes go to an inert `.tmp.` name, are fsynced, renamed onto the
//! final name and the ledger directory is synced. A crash between any two of
//! those steps leaves either the old record or the complete new one.
//!
//! # Checked generation
//!
//! Every accepted transition bumps `generation`, and every mutating call
//! carries the `expected_generation` the caller believes is current; a
//! mismatch is [`Error::GenerationMismatch`] and changes nothing. This
//! fences stale or concurrent callers: at most one of two racing mutations
//! carrying the same generation can commit. The single exception is
//! promotion of an already-admitted reservation: the admission outcome is a
//! durable immutable fact, so a replayed promote is a *read* of that fact —
//! it succeeds with the recorded outcome regardless of generation and
//! changes nothing. That is what makes promotion idempotent across lost
//! replies and restarts.
//!
//! # Explicit producer abort, and what may ever be reclaimed
//!
//! The durable state is `reserved → staged → admitted`, or `reserved`/
//! `staged → released` by an **explicit producer abort**
//! ([`Reservations::abort`]). Each reservation also carries a lease term
//! and a grace term (both durable); the *deadlines* are measured on an
//! injected monotonic [`Clock`] and are therefore process-local:
//!
//! * within the lease the reservation is [`Lease::Active`];
//! * after lease expiry a grace window runs ([`Lease::InGrace`]);
//! * past the grace window the observation is [`Lease::Abandoned`].
//!
//! `Abandoned` is an observation on the monotonic clock. It fences stale
//! producers and informs clients, but it is **never** proof that work was
//! abandoned: an unresolved reservation (still `reserved` or `staged`) is
//! preserved indefinitely, no matter how old it is or how far its lease
//! and grace have elapsed. Only the producer's own explicit abort — a
//! durable `released` record carrying the wall-clock
//! `released_unix_micros` — declares the work abandoned. The abort is
//! reconciled like every recorded outcome: a replayed abort on an
//! already-aborted reservation answers the recorded summary, so a lost
//! reply can always be resolved by repeating or re-reading the
//! reservation.
//!
//! A restart resets the lease clock: every open record reloads with its
//! durable generation and state, and its lease deadline is recomputed as
//! `now + lease_term` at open. Released and admitted records are terminal
//! and carry no clock. Renewal is the only operation that extends a lease.
//!
//! The abort keeps the staged bytes in place: physical reclamation of
//! those blocks is the sealed sweep's reviewed decision, never the
//! abort's side effect. A released record frees its content id for a
//! fresh reservation of the same content (a producer retry in a new
//! generation) while the old staging blocks wait for a reviewed sweep.
//!
//! # Admission
//!
//! Promotion verifies the staged bytes against the reservation (exact
//! length and BLAKE3 content id) *at admission time*, then publishes the
//! object into `retained/` with no-replace semantics (a hard link, which
//! fails if the name exists — an existing retained entry is never
//! overwritten or removed). The publication is fsynced before the record
//! commit; a crash in any window is resumable by replaying the promote:
//!
//! | crash window | on-disk state | replayed promote |
//! |---|---|---|
//! | after link, before staging unlink | staged name + retained entry | verifies retained entry, completes |
//! | after staging unlink, before record | retained entry only | verifies retained entry, completes |
//! | before link | staged name only | publishes normally |
//!
//! A retained name occupied by anything that does not verify to the
//! reservation's content id is [`Error::RetainedConflict`]; it is never
//! overwritten.
//!
//! # Sealed sweep: physical reclaim of explicitly abandoned staging blocks
//!
//! Abandoned staging is never reclaimed implicitly. The reclaim is an
//! explicit, two-step protocol on this handle set, and it is managed-only
//! by construction: the handle set exists only on a managed store, and a
//! legacy v1 vault is never opened, read or modified here.
//!
//! 1. [`Reservations::sweep_seal`] freezes the eligible set into a durable,
//!    content-addressed manifest under `sweeps/`. A reservation is
//!    eligible only when the producer explicitly aborted it (durable
//!    `released` at the recorded abort wall clock) at least [`ABORT_GRACE`]
//!    (14 days) ago and its content id has no retained entry (an aborted
//!    staging name that shares an inode with the permanent object through
//!    an interrupted promote is left alone: reclaiming the name would free
//!    nothing and the admission stays resumable). An unresolved reservation
//!    — anything still `reserved` or `staged`, however old or lease-expired
//!    — is never eligible, and neither is an already reclaimed one (named
//!    by an existing receipt). The manifest binds every entry's checked
//!    generation. Re-sealing the same eligible set is byte-exact
//!    idempotent; while a live seal exists, a different set is refused.
//! 2. [`Reservations::sweep_reclaim`] executes a sealed manifest exactly
//!    once per caller-supplied request id. Before anything changes it
//!    re-validates every binding: each record must still be the explicitly
//!    aborted reservation at its sealed generation, and the post-abort
//!    grace must still have fully elapsed. Released records are terminal,
//!    so no transition runs at reclaim time — the producer's abort already
//!    committed before the seal, and no crash window can leave staging
//!    bytes missing while a record still says `staged`. Only the sealed
//!    reservations' staging blocks are unlinked: the retained namespace is
//!    never written, linked or removed here, and released record files
//!    stay in the ledger (record compaction remains out of scope). The
//!    receipt is written last; its existence is the durable completion
//!    proof, so a replayed request — including after a restart — returns
//!    the exact same receipt and a different request id is refused. A
//!    manifest whose bindings drifted, or whose [`SEAL_LIFETIME`] passed,
//!    is retired unexecuted and a fresh seal is required.
//!
//! # Concurrency
//!
//! All mutations run in one serialized ledger turn (check generation, act,
//! persist the record). Racing callers therefore observe strict outcomes:
//! one wins, the rest get a typed error or the idempotent recorded result —
//! never a torn record and never two different admissions.
//!
//! One [`Reservations`] handle set per managed store per process (the
//! managed store is served by one process, like a v1 vault directory).
#![forbid(unsafe_code)]

use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::checked::{encode_checked, kv, parse_hex32, parse_u64, split_checked_lines};
use crate::directory::{collect_dir_entries, ensure_child, sync_dir};

/// Reservation identifier: 32 bytes, hex-encoded on disk.
pub type Id = [u8; 32];
/// Content identity: the BLAKE3 digest of the immutable content.
pub type ContentId = [u8; 32];

/// Largest staged content this slice accepts (matches the v1 blob bound).
pub const MAX_CONTENT: u64 = 16 * 1024 * 1024;
/// Bounded ledger: the reservation directory never grows past this many
/// records in this slice. The sealed sweep releases staging blocks and
/// marks records released, but never removes record files: ledger
/// compaction remains out of scope.
pub const MAX_RECORDS: usize = 8192;
/// Default lease term; a renewal restarts it.
pub const DEFAULT_LEASE: Duration = Duration::from_secs(60 * 60);
/// Default grace window after lease expiry before a reservation is observed
/// as abandoned. An observation only: it fences stale producers and
/// informs clients, but it is never an authority to reclaim anything.
pub const DEFAULT_GRACE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// Largest accepted lease or grace term (one year of microseconds).
pub const MAX_TERM: Duration = Duration::from_secs(365 * 24 * 60 * 60);
/// Minimum uninterrupted wall-clock span between the producer's explicit
/// abort and any physical reclamation of that reservation's staging
/// blocks. Measured from the durable `released_unix_micros`, so it
/// survives restarts; a fresh seal cannot shorten it and a restart does
/// not reset it. Nothing is reclaimable before this grace has fully
/// elapsed after an explicit abandonment.
pub const ABORT_GRACE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// A sealed sweep manifest may be reclaimed for 28 days of wall-clock time
/// after sealing; past that it is retired unexecuted and a fresh seal is
/// required (the same shape as the GC seal expiry).
pub const SEAL_LIFETIME: Duration = Duration::from_secs(28 * 24 * 60 * 60);

const RECORDS_DIR: &str = "reservations";
pub(crate) const STAGING_DIR: &str = "staging";
const RETAINED_DIR: &str = "retained";
const RECORD_SUFFIX: &str = ".rec";
const STAGE_SUFFIX: &str = ".stage";
const PARTIAL_SUFFIX: &str = ".stage.partial";
/// Inert crash orphans of interrupted record writes.
const TMP_PREFIX: &str = ".tmp.";
const RECORD_MAGIC: &str = "ssync-reservation 2";
const RECORD_MAX_BYTES: usize = 4096;
const ID_DOMAIN: &[u8] = b"ssync/managed-reservation/1";
const SWEEPS_DIR: &str = "sweeps";
const MANIFEST_SUFFIX: &str = ".manifest";
const RECEIPT_SUFFIX: &str = ".receipt";
const MANIFEST_MAGIC: &str = "ssync-sweep-manifest 2";
const RECEIPT_MAGIC: &str = "ssync-sweep-receipt 1";
const MANIFEST_DOMAIN: &[u8] = b"ssync/managed-sweep-manifest/1";
/// Upper bound per sealed manifest or receipt file. `MAX_RECORDS` entries
/// cannot come near this.
const SWEEP_FILE_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Finished seals and receipts stay on disk; this bounds how many sealed
/// manifests may exist before an operator prunes `sweeps/` by hand.
const MAX_SWEEP_SEALS: usize = 256;

fn dur_micros(d: Duration) -> u64 {
    d.as_micros().min(u64::MAX as u128) as u64
}

fn micros_dur(m: u64) -> Duration {
    Duration::from_micros(m)
}

fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(dur_micros)
        .unwrap_or(0)
}

/// Monotonic microsecond clock. Never wall clock: lease and grace decisions
/// use elapsed monotonic time only, so wall-clock jumps can neither extend
/// nor shorten a lease.
pub trait Clock: Send + Sync + 'static {
    /// Monotonic microseconds since an arbitrary fixed origin.
    fn now_micros(&self) -> u64;
}

/// Production clock: monotonic elapsed time since construction.
pub struct SystemClock {
    origin: Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now_micros(&self) -> u64 {
        dur_micros(self.origin.elapsed())
    }
}

/// Deterministic clock for tests and simulations: time only moves when
/// [`ManualClock::advance`] moves it. Not used by production entry points.
#[derive(Default)]
pub struct ManualClock {
    micros: AtomicU64,
}

impl ManualClock {
    pub fn new() -> Self {
        Self::default()
    }

    /// Move this clock forward.
    pub fn advance(&self, by: Duration) {
        self.micros.fetch_add(dur_micros(by), Ordering::Release);
    }
}

impl Clock for ManualClock {
    fn now_micros(&self) -> u64 {
        self.micros.load(Ordering::Acquire)
    }
}

/// Durable reservation state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Created; no staged bytes yet.
    Reserved,
    /// Immutable bytes staged and verified; awaiting admission.
    Staged,
    /// Admitted into the permanently retained namespace. Terminal.
    Admitted,
    /// Explicitly aborted; staged bytes discarded. Terminal.
    Released,
}

impl State {
    pub fn as_str(&self) -> &'static str {
        match self {
            State::Reserved => "reserved",
            State::Staged => "staged",
            State::Admitted => "admitted",
            State::Released => "released",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "reserved" => Some(State::Reserved),
            "staged" => Some(State::Staged),
            "admitted" => Some(State::Admitted),
            "released" => Some(State::Released),
            _ => None,
        }
    }

    /// Open states accept mutations; terminal states do not.
    fn is_open(self) -> bool {
        matches!(self, State::Reserved | State::Staged)
    }
}

/// Lease/grace observation on the injected monotonic clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lease {
    /// Within the lease term.
    Active { remaining: Duration },
    /// Lease expired; the post-expiry grace window is running.
    InGrace { remaining: Duration },
    /// Lease and grace both elapsed. An observation on the monotonic
    /// clock only: it fences stale producers and informs clients, and it
    /// is never an authority to reclaim anything — eligibility requires
    /// the producer's explicit, durable abort.
    Abandoned,
}

/// One reservation's observable summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub id: Id,
    pub seq: u64,
    pub target: ContentId,
    pub length: u64,
    /// The checked generation; pass it back on every mutation.
    pub generation: u64,
    pub state: State,
    pub lease: Lease,
    pub lease_term: Duration,
    pub grace_term: Duration,
}

/// The recorded outcome of an admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Admission {
    pub id: Id,
    pub target: ContentId,
    pub length: u64,
    /// Generation of the reservation at admission.
    pub generation: u64,
}

/// One entry of a sealed sweep manifest: a never-admitted reservation
/// eligible for physical reclaim, frozen with its checked generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepEntry {
    pub id: Id,
    /// The generation bound at seal time; reclaim refuses any drift.
    pub generation: u64,
    pub state: State,
    pub length: u64,
}

/// A durable sealed sweep manifest under `sweeps/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepManifest {
    /// Content address: BLAKE3 over the canonical, generation-bound entries.
    pub manifest: Id,
    /// Wall-clock seal time; feeds only the [`SEAL_LIFETIME`] validity.
    pub sealed_unix_micros: u64,
    /// Canonical order (strictly ascending id).
    pub entries: Vec<SweepEntry>,
}

/// One reclaimed reservation in a sweep receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepReceiptEntry {
    pub id: Id,
    pub target: ContentId,
    pub length: u64,
    /// The post-reclaim generation: sealed generation + 1.
    pub generation: u64,
}

/// The durable, byte-exact outcome of one sweep request. Written last, so
/// its existence is the completion proof: a replayed request returns
/// exactly this, across restarts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepReceipt {
    pub manifest: Id,
    /// The caller's idempotence key.
    pub request: Id,
    pub reclaimed_unix_micros: u64,
    /// Same canonical order as the sealed manifest.
    pub entries: Vec<SweepReceiptEntry>,
}

/// Typed outcomes. Every conflict is distinct so callers (and tests) never
/// have to guess which check refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The directory is not a managed store; it was not modified.
    NotManaged(String),
    /// No reservation with this id.
    NotFound(Id),
    /// The caller's expected generation is not the current one.
    GenerationMismatch { expected: u64, actual: u64 },
    /// The operation does not apply in the reservation's current state.
    WrongState {
        operation: &'static str,
        wanted: &'static str,
        actual: State,
    },
    /// The content id is already taken (retained, or reserved/admitted).
    TargetTaken(ContentId),
    /// Staged content length does not match the reservation.
    LengthMismatch { expected: u64, actual: u64 },
    /// Content does not hash to the reservation's content id.
    HashMismatch {
        expected: ContentId,
        actual: ContentId,
    },
    /// A length or term is out of range.
    TooLarge {
        what: &'static str,
        max: u64,
        actual: u64,
    },
    /// A zero lease term or another invalid parameter.
    Invalid(&'static str),
    /// A retained entry exists that does not verify to this content id.
    /// Nothing was overwritten.
    RetainedConflict,
    /// The bounded ledger is full.
    LedgerFull(usize),
    /// No sealed sweep manifest under this id.
    UnknownSweep,
    /// A live seal of a different set, or a second request on an already
    /// reclaimed manifest. Nothing was changed.
    SweepConflict,
    /// A bound reservation moved after the seal. The manifest was retired
    /// unexecuted; seal a fresh manifest.
    SweepDrift { id: Id, why: &'static str },
    /// A sealed reservation is no longer observed abandoned (for example a
    /// restart re-armed its fresh lease). The manifest stays sealed; retry
    /// once the lease and grace have fully elapsed again.
    NotAbandoned { id: Id },
    /// The sealed manifest passed its wall-clock lifetime and was retired
    /// unexecuted; seal a fresh manifest.
    SweepExpired,
    /// Too many retained sealed manifests in `sweeps/`.
    SweepFull(usize),
    /// The append request id is already durably committed with different
    /// bytes or a different reservation. Nothing was changed.
    RequestConflict,
    /// The bounded vault log is at its entry cap; history is preserved and
    /// new appends are refused.
    LogFull(u64),
    /// On-disk state does not verify; the operation failed closed.
    Corrupt(String),
    /// I/O failure; the operation failed closed.
    Io(io::ErrorKind),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::NotManaged(why) => {
                write!(f, "managed reservations require a managed store: {why}")
            }
            Error::NotFound(id) => write!(f, "no reservation {}", hex::encode(id)),
            Error::GenerationMismatch { expected, actual } => write!(
                f,
                "generation mismatch: caller expected {expected}, reservation is at {actual}"
            ),
            Error::WrongState {
                operation,
                wanted,
                actual,
            } => write!(
                f,
                "{operation} requires state {wanted}, reservation is {}",
                actual.as_str()
            ),
            Error::TargetTaken(target) => {
                write!(f, "content id {} is already taken", hex::encode(target))
            }
            Error::LengthMismatch { expected, actual } => {
                write!(f, "length mismatch: expected {expected}, got {actual}")
            }
            Error::HashMismatch { expected, actual } => write!(
                f,
                "content hash mismatch: expected {}, got {}",
                hex::encode(expected),
                hex::encode(actual)
            ),
            Error::TooLarge { what, max, actual } => {
                write!(f, "{what} {actual} exceeds the maximum {max}")
            }
            Error::Invalid(what) => write!(f, "invalid {what}"),
            Error::RetainedConflict => write!(
                f,
                "a retained entry exists that does not verify to this content id; \
                 it was left untouched"
            ),
            Error::LedgerFull(cap) => {
                write!(f, "reservation ledger is full at {cap} records")
            }
            Error::UnknownSweep => {
                write!(f, "no sealed sweep manifest under this id")
            }
            Error::SweepConflict => write!(
                f,
                "conflicting sweep request: a live seal or a committed receipt \
                 governs this manifest"
            ),
            Error::SweepDrift { id, why } => write!(
                f,
                "sealed reservation {} drifted before reclaim ({why}); the seal \
                 was retired and nothing was reclaimed",
                hex::encode(id)
            ),
            Error::NotAbandoned { id } => write!(
                f,
                "sealed reservation {} is no longer observed abandoned; its \
                 lease or grace is running",
                hex::encode(id)
            ),
            Error::SweepExpired => write!(
                f,
                "the sealed sweep manifest passed its lifetime and was retired; \
                 seal a fresh manifest"
            ),
            Error::SweepFull(cap) => {
                write!(f, "sweep ledger is full at {cap} sealed manifests")
            }
            Error::RequestConflict => write!(
                f,
                "append request id is already committed with different \
                 bytes or a different reservation"
            ),
            Error::LogFull(cap) => {
                write!(f, "vault log is full at {cap} entries")
            }
            Error::Corrupt(why) => write!(f, "corrupt reservation state: {why}"),
            Error::Io(kind) => write!(f, "i/o failure: {kind:?}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e.kind())
    }
}

impl From<String> for Error {
    fn from(why: String) -> Self {
        Error::Corrupt(why)
    }
}

impl From<crate::roots::Error> for Error {
    fn from(e: crate::roots::Error) -> Self {
        match e {
            crate::roots::Error::Corrupt(why) => Error::Corrupt(why),
            crate::roots::Error::Io(kind) => Error::Io(kind),
            other => Error::Corrupt(format!("{other}")),
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// The durable record exactly as written to disk.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Record {
    id: Id,
    seq: u64,
    target: ContentId,
    length: u64,
    generation: u64,
    state: State,
    lease_term_micros: u64,
    grace_term_micros: u64,
    created_unix_micros: u64,
    admitted_unix_micros: u64,
    /// Wall clock of the explicit producer abort; 0 unless `state` is
    /// `Released`. The one eligibility anchor for physical reclamation.
    released_unix_micros: u64,
}

fn derive_id(target: &ContentId, seq: u64) -> Id {
    let mut h = blake3::Hasher::new();
    h.update(ID_DOMAIN);
    h.update(target);
    h.update(&seq.to_be_bytes());
    *h.finalize().as_bytes()
}

fn encode_record(rec: &Record) -> Vec<u8> {
    let mut body = String::new();
    body.push_str(RECORD_MAGIC);
    body.push('\n');
    for (key, value) in [
        ("id", hex::encode(rec.id)),
        ("seq", rec.seq.to_string()),
        ("target", hex::encode(rec.target)),
        ("length", rec.length.to_string()),
        ("generation", rec.generation.to_string()),
        ("state", rec.state.as_str().to_string()),
        ("lease_term_micros", rec.lease_term_micros.to_string()),
        ("grace_term_micros", rec.grace_term_micros.to_string()),
        ("created_unix_micros", rec.created_unix_micros.to_string()),
        ("admitted_unix_micros", rec.admitted_unix_micros.to_string()),
        ("released_unix_micros", rec.released_unix_micros.to_string()),
    ] {
        body.push_str(key);
        body.push(' ');
        body.push_str(&value);
        body.push('\n');
    }
    encode_checked(body.into_bytes())
}

/// Parse and fully check a record: trailing BLAKE3 digest over the
/// preceding bytes, strict fields, and a canonical re-encode that must be
/// byte-identical to what was read. Anything else is corruption.
fn parse_record(bytes: &[u8]) -> Result<Record> {
    if bytes.len() > RECORD_MAX_BYTES {
        return Err(Error::Corrupt("oversized record".into()));
    }
    let body = split_checked_lines(bytes, "record")?;
    if body.first() != Some(&RECORD_MAGIC) {
        return Err(Error::Corrupt("unknown record magic".into()));
    }
    if body.len() != 12 {
        return Err(Error::Corrupt("wrong record field count".into()));
    }
    let id = kv(body[1], "id")
        .and_then(parse_hex32)
        .ok_or_else(|| Error::Corrupt("bad id field".into()))?;
    let seq = kv(body[2], "seq")
        .and_then(parse_u64)
        .ok_or_else(|| Error::Corrupt("bad seq field".into()))?;
    let target = kv(body[3], "target")
        .and_then(parse_hex32)
        .ok_or_else(|| Error::Corrupt("bad target field".into()))?;
    let length = kv(body[4], "length")
        .and_then(parse_u64)
        .ok_or_else(|| Error::Corrupt("bad length field".into()))?;
    let generation = kv(body[5], "generation")
        .and_then(parse_u64)
        .ok_or_else(|| Error::Corrupt("bad generation field".into()))?;
    let state = kv(body[6], "state")
        .and_then(State::parse)
        .ok_or_else(|| Error::Corrupt("bad state field".into()))?;
    let lease_term_micros = kv(body[7], "lease_term_micros")
        .and_then(parse_u64)
        .ok_or_else(|| Error::Corrupt("bad lease_term_micros field".into()))?;
    let grace_term_micros = kv(body[8], "grace_term_micros")
        .and_then(parse_u64)
        .ok_or_else(|| Error::Corrupt("bad grace_term_micros field".into()))?;
    let created_unix_micros = kv(body[9], "created_unix_micros")
        .and_then(parse_u64)
        .ok_or_else(|| Error::Corrupt("bad created_unix_micros field".into()))?;
    let admitted_unix_micros = kv(body[10], "admitted_unix_micros")
        .and_then(parse_u64)
        .ok_or_else(|| Error::Corrupt("bad admitted_unix_micros field".into()))?;
    let released_unix_micros = kv(body[11], "released_unix_micros")
        .and_then(parse_u64)
        .ok_or_else(|| Error::Corrupt("bad released_unix_micros field".into()))?;
    if state == State::Released && released_unix_micros == 0 {
        return Err(Error::Corrupt(
            "released record carries no explicit producer abort time".into(),
        ));
    }
    if state != State::Released && released_unix_micros != 0 {
        return Err(Error::Corrupt(
            "non-released record carries an abort time".into(),
        ));
    }
    if state == State::Admitted && admitted_unix_micros == 0 {
        return Err(Error::Corrupt(
            "admitted record carries no admission time".into(),
        ));
    }
    let rec = Record {
        id,
        seq,
        target,
        length,
        generation,
        state,
        lease_term_micros,
        grace_term_micros,
        created_unix_micros,
        admitted_unix_micros,
        released_unix_micros,
    };
    // Canonical form check: a re-encode must reproduce the file byte for
    // byte, so non-canonical numbers or reordering are refused too.
    if encode_record(&rec) != bytes {
        return Err(Error::Corrupt("non-canonical record".into()));
    }
    Ok(rec)
}

/// The canonical sweep-manifest id: BLAKE3 over the domain and the
/// generation-bound entries in canonical (ascending id) order.
fn derive_manifest_id(entries: &[SweepEntry]) -> Id {
    let mut h = blake3::Hasher::new();
    h.update(MANIFEST_DOMAIN);
    for entry in entries {
        h.update(&entry.id);
        h.update(&entry.generation.to_be_bytes());
        h.update(entry.state.as_str().as_bytes());
        h.update(&entry.length.to_be_bytes());
    }
    *h.finalize().as_bytes()
}

fn encode_manifest(m: &SweepManifest) -> Vec<u8> {
    let mut body = String::new();
    body.push_str(MANIFEST_MAGIC);
    body.push('\n');
    for (key, value) in [
        ("manifest", hex::encode(m.manifest)),
        ("sealed_unix_micros", m.sealed_unix_micros.to_string()),
        ("entries", m.entries.len().to_string()),
    ] {
        body.push_str(key);
        body.push(' ');
        body.push_str(&value);
        body.push('\n');
    }
    for entry in &m.entries {
        body.push_str("entry ");
        body.push_str(&hex::encode(entry.id));
        body.push(' ');
        body.push_str(&entry.generation.to_string());
        body.push(' ');
        body.push_str(entry.state.as_str());
        body.push(' ');
        body.push_str(&entry.length.to_string());
        body.push('\n');
    }
    encode_checked(body.into_bytes())
}

/// One `entry <id> <generation> <state> <length>` line.
fn parse_entry_line(line: &str) -> Option<(Id, u64, State, u64)> {
    let rest = line.strip_prefix("entry ")?;
    let mut parts = rest.split(' ');
    let id = parse_hex32(parts.next()?)?;
    let generation = parse_u64(parts.next()?)?;
    let state = State::parse(parts.next()?)?;
    let length = parse_u64(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((id, generation, state, length))
}

/// Parse and fully check a sealed sweep manifest: trailing BLAKE3 digest,
/// strict fields, canonical re-encode, canonical entry order, an id that
/// binds the entries, and only never-admitted states.
fn parse_manifest(bytes: &[u8]) -> Result<SweepManifest> {
    if bytes.len() > SWEEP_FILE_MAX_BYTES {
        return Err(Error::Corrupt("oversized sweep manifest".into()));
    }
    let body = split_checked_lines(bytes, "sweep manifest")?;
    if body.first() != Some(&MANIFEST_MAGIC) {
        return Err(Error::Corrupt("unknown sweep manifest magic".into()));
    }
    if body.len() < 4 {
        return Err(Error::Corrupt("truncated sweep manifest".into()));
    }
    let manifest = kv(body[1], "manifest")
        .and_then(parse_hex32)
        .ok_or_else(|| Error::Corrupt("bad manifest id field".into()))?;
    let sealed_unix_micros = kv(body[2], "sealed_unix_micros")
        .and_then(parse_u64)
        .ok_or_else(|| Error::Corrupt("bad sealed_unix_micros field".into()))?;
    let count = kv(body[3], "entries")
        .and_then(parse_u64)
        .ok_or_else(|| Error::Corrupt("bad entries field".into()))?;
    if count > MAX_RECORDS as u64 || body.len() != 4 + count as usize {
        return Err(Error::Corrupt("sweep manifest entry count mismatch".into()));
    }
    let mut entries = Vec::with_capacity(count as usize);
    for line in &body[4..] {
        let Some((id, generation, state, length)) = parse_entry_line(line) else {
            return Err(Error::Corrupt("bad sweep manifest entry".into()));
        };
        if state != State::Released {
            return Err(Error::Corrupt(
                "sweep manifest entry is not an explicitly abandoned reservation".into(),
            ));
        }
        entries.push(SweepEntry {
            id,
            generation,
            state,
            length,
        });
    }
    if !entries.windows(2).all(|w| w[0].id < w[1].id) {
        return Err(Error::Corrupt(
            "sweep manifest entries are not canonical".into(),
        ));
    }
    let parsed = SweepManifest {
        manifest,
        sealed_unix_micros,
        entries,
    };
    if encode_manifest(&parsed) != bytes {
        return Err(Error::Corrupt("non-canonical sweep manifest".into()));
    }
    if derive_manifest_id(&parsed.entries) != parsed.manifest {
        return Err(Error::Corrupt(
            "sweep manifest id does not bind its entries".into(),
        ));
    }
    Ok(parsed)
}

fn encode_receipt(r: &SweepReceipt) -> Vec<u8> {
    let mut body = String::new();
    body.push_str(RECEIPT_MAGIC);
    body.push('\n');
    for (key, value) in [
        ("manifest", hex::encode(r.manifest)),
        ("request", hex::encode(r.request)),
        ("reclaimed_unix_micros", r.reclaimed_unix_micros.to_string()),
        ("entries", r.entries.len().to_string()),
    ] {
        body.push_str(key);
        body.push(' ');
        body.push_str(&value);
        body.push('\n');
    }
    for entry in &r.entries {
        body.push_str("entry ");
        body.push_str(&hex::encode(entry.id));
        body.push(' ');
        body.push_str(&hex::encode(entry.target));
        body.push(' ');
        body.push_str(&entry.length.to_string());
        body.push(' ');
        body.push_str(&entry.generation.to_string());
        body.push('\n');
    }
    encode_checked(body.into_bytes())
}

/// One `entry <id> <target> <length> <generation>` line.
fn parse_receipt_entry_line(line: &str) -> Option<(Id, ContentId, u64, u64)> {
    let rest = line.strip_prefix("entry ")?;
    let mut parts = rest.split(' ');
    let id = parse_hex32(parts.next()?)?;
    let target = parse_hex32(parts.next()?)?;
    let length = parse_u64(parts.next()?)?;
    let generation = parse_u64(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((id, target, length, generation))
}

/// Parse and fully check a sweep receipt: trailing BLAKE3 digest, strict
/// fields, canonical re-encode and canonical entry order.
fn parse_receipt(bytes: &[u8]) -> Result<SweepReceipt> {
    if bytes.len() > SWEEP_FILE_MAX_BYTES {
        return Err(Error::Corrupt("oversized sweep receipt".into()));
    }
    let body = split_checked_lines(bytes, "sweep receipt")?;
    if body.first() != Some(&RECEIPT_MAGIC) {
        return Err(Error::Corrupt("unknown sweep receipt magic".into()));
    }
    if body.len() < 5 {
        return Err(Error::Corrupt("truncated sweep receipt".into()));
    }
    let manifest = kv(body[1], "manifest")
        .and_then(parse_hex32)
        .ok_or_else(|| Error::Corrupt("bad manifest id field".into()))?;
    let request = kv(body[2], "request")
        .and_then(parse_hex32)
        .ok_or_else(|| Error::Corrupt("bad request field".into()))?;
    let reclaimed_unix_micros = kv(body[3], "reclaimed_unix_micros")
        .and_then(parse_u64)
        .ok_or_else(|| Error::Corrupt("bad reclaimed_unix_micros field".into()))?;
    let count = kv(body[4], "entries")
        .and_then(parse_u64)
        .ok_or_else(|| Error::Corrupt("bad entries field".into()))?;
    if count > MAX_RECORDS as u64 || body.len() != 5 + count as usize {
        return Err(Error::Corrupt("sweep receipt entry count mismatch".into()));
    }
    let mut entries = Vec::with_capacity(count as usize);
    for line in &body[5..] {
        let Some((id, target, length, generation)) = parse_receipt_entry_line(line) else {
            return Err(Error::Corrupt("bad sweep receipt entry".into()));
        };
        entries.push(SweepReceiptEntry {
            id,
            target,
            length,
            generation,
        });
    }
    if !entries.windows(2).all(|w| w[0].id < w[1].id) {
        return Err(Error::Corrupt(
            "sweep receipt entries are not canonical".into(),
        ));
    }
    let parsed = SweepReceipt {
        manifest,
        request,
        reclaimed_unix_micros,
        entries,
    };
    if encode_receipt(&parsed) != bytes {
        return Err(Error::Corrupt("non-canonical sweep receipt".into()));
    }
    Ok(parsed)
}

/// Read a whole file without following a symlinked final component.
fn read_file_nofollow(path: &Path) -> io::Result<Vec<u8>> {
    let mut file = open_nofollow(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Read a file without following a symlinked final component and return its
/// length and BLAKE3 digest.
fn read_checked(path: &Path) -> io::Result<(u64, ContentId)> {
    checked_digest(&mut open_nofollow(path)?)
}

fn checked_digest(file: &mut File) -> io::Result<(u64, ContentId)> {
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut h = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = match file.read(&mut buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => other?,
        };
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        total += n as u64;
    }
    Ok((total, *h.finalize().as_bytes()))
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

struct Live {
    /// Process-local lease deadline in [`Clock::Origin`] microseconds.
    lease_deadline_micros: u64,
}

struct Ledger {
    records: BTreeMap<Id, Record>,
    live: HashMap<Id, Live>,
    /// Open or admitted reservations per content id (released do not block).
    by_target: HashMap<ContentId, Id>,
    next_seq: u64,
}

struct Inner {
    root: PathBuf,
    clock: Arc<dyn Clock>,
    ledger: Mutex<Ledger>,
}

/// Durable managed-only staging reservations. Cheap to clone; all clones of
/// one handle set share one serialized ledger turn per managed store.
#[derive(Clone)]
pub struct Reservations(Arc<Inner>);

impl Reservations {
    /// Open the reservation ledger of a managed store with the production
    /// monotonic clock.
    pub fn open(root: &Path) -> Result<Self> {
        Self::open_with_clock(root, Arc::new(SystemClock::new()))
    }

    /// Open the reservation ledger of a managed store with an injected
    /// monotonic clock (deterministic tests and simulations).
    ///
    /// The directory must be a managed store; anything else — including a
    /// legacy v1 vault — is refused and never modified. The managed
    /// sub-directories are created lazily and synced. A restart reloads
    /// every durable record (id, target, length, generation, state, terms)
    /// and grants each a fresh process-local lease: the grace clock is
    /// reset, never carried across restarts.
    pub fn open_with_clock(root: &Path, clock: Arc<dyn Clock>) -> Result<Self> {
        let root = std::path::absolute(root).map_err(|e| Error::Io(e.kind()))?;
        if let Err(e) = crate::managed::validate(&root) {
            return Err(Error::NotManaged(format!("{e:#}")));
        }
        let records_dir = ensure_child(&root, RECORDS_DIR)?;
        ensure_child(&root, STAGING_DIR)?;
        ensure_child(&root, RETAINED_DIR)?;
        ensure_child(&root, SWEEPS_DIR)?;

        let entries =
            fs::read_dir(&records_dir)?.map(|e| e.map(|entry| (entry.file_name(), entry.path())));
        Self::open_with_entries(root, clock, entries)
    }

    fn open_with_entries(
        root: PathBuf,
        clock: Arc<dyn Clock>,
        entries: impl IntoIterator<Item = io::Result<(std::ffi::OsString, PathBuf)>>,
    ) -> Result<Self> {
        let mut records = BTreeMap::new();
        let mut by_target = HashMap::new();
        let mut next_seq = 1u64;
        let mut entries = collect_dir_entries(entries)?;
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, path) in entries {
            let name = name.to_string_lossy();
            // Inert orphans of interrupted record writes: ignored, never read.
            if name.starts_with(TMP_PREFIX) {
                continue;
            }
            let id = name
                .strip_suffix(RECORD_SUFFIX)
                .filter(|hex_id| {
                    hex_id.len() == 64 && hex_id.bytes().all(|b| b.is_ascii_hexdigit())
                })
                .and_then(parse_hex32)
                .ok_or_else(|| {
                    Error::Corrupt(format!("unknown entry {name:?} in {RECORDS_DIR}/"))
                })?;
            let bytes = read_file_nofollow(&path)?;
            if bytes.len() > RECORD_MAX_BYTES {
                return Err(Error::Corrupt(format!(
                    "oversized record {}",
                    hex::encode(id)
                )));
            }
            let rec = parse_record(&bytes)?;
            if rec.id != id {
                return Err(Error::Corrupt(format!(
                    "record {} is stored under the wrong name",
                    hex::encode(id)
                )));
            }
            next_seq = next_seq.max(rec.seq.saturating_add(1));
            if rec.state != State::Released && by_target.insert(rec.target, rec.id).is_some() {
                return Err(Error::Corrupt(format!(
                    "content id {} has more than one live reservation",
                    hex::encode(rec.target)
                )));
            }
            records.insert(id, rec);
        }

        let now = clock.now_micros();
        let live = records
            .values()
            .map(|rec| {
                (
                    rec.id,
                    Live {
                        lease_deadline_micros: now.saturating_add(rec.lease_term_micros),
                    },
                )
            })
            .collect();
        Ok(Self(Arc::new(Inner {
            root,
            clock,
            ledger: Mutex::new(Ledger {
                records,
                live,
                by_target,
                next_seq,
            }),
        })))
    }

    /// The managed store root this ledger belongs to.
    pub fn root(&self) -> &Path {
        &self.0.root
    }

    /// The canonical retained location of a content id. An entry here is
    /// permanent: nothing in this build removes or replaces it.
    pub fn retained_path(&self, target: &ContentId) -> PathBuf {
        let hex_id = hex::encode(target);
        self.0
            .root
            .join(RETAINED_DIR)
            .join(&hex_id[..2])
            .join(&hex_id[2..])
    }

    /// Whether a content id is present in the permanently retained
    /// namespace. Presence is read conservatively: any entry at the name
    /// counts as retained (admission itself always verifies the bytes).
    pub fn is_retained(&self, target: &ContentId) -> bool {
        fs::symlink_metadata(self.retained_path(target)).is_ok()
    }

    /// Synchronized, verified retained check for root declarations (pins and
    /// restore roots). Serializes with admission under the ledger lock so an
    /// in-flight `hard_link` cannot be observed before `sync_dir` and durable
    /// commit complete, refuses targets whose live reservation is not yet
    /// `Admitted`, and opens the retained path with `O_NOFOLLOW` to verify it
    /// is a regular, non-empty file within [`MAX_CONTENT`] whose BLAKE3 digest
    /// equals `target`.
    pub fn verify_retained(&self, target: &ContentId) -> Result<bool> {
        let ledger = self.0.ledger.lock().unwrap();
        if let Some(id) = ledger.by_target.get(target)
            && ledger
                .records
                .get(id)
                .is_some_and(|rec| rec.state != State::Admitted)
        {
            return Ok(false);
        }
        let path = self.retained_path(target);
        let mut file = match open_nofollow(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) if rustix::io::Errno::from_io_error(&e) == Some(rustix::io::Errno::LOOP) => {
                return Err(Error::Corrupt(format!(
                    "retained entry {} is a symlink",
                    hex::encode(target)
                )));
            }
            Err(e) => return Err(e.into()),
        };
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(Error::Corrupt(format!(
                "retained entry {} is not a regular file",
                hex::encode(target)
            )));
        }
        let mut h = blake3::Hasher::new();
        let mut buf = [0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let n = match file.read(&mut buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                other => other?,
            };
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            if total > MAX_CONTENT {
                return Err(Error::Corrupt(format!(
                    "retained entry {} exceeds maximum content length",
                    hex::encode(target)
                )));
            }
            h.update(&buf[..n]);
        }
        if total == 0 {
            return Err(Error::Corrupt(format!(
                "retained entry {} is empty",
                hex::encode(target)
            )));
        }
        if *h.finalize().as_bytes() != *target {
            return Err(Error::Corrupt(format!(
                "retained entry {} does not verify to its content id",
                hex::encode(target)
            )));
        }
        Ok(true)
    }

    /// The exact bytes of the permanently retained entry of a content id.
    /// The read never follows a symlinked final component and is capped at
    /// one byte past [`MAX_CONTENT`] so a damaged, oversized entry cannot
    /// buffer unbounded memory; the bytes are then verified before they are
    /// returned: exactly 1..=[`MAX_CONTENT`] bytes whose BLAKE3 digest is
    /// the content id. Anything else is [`Error::Corrupt`] — a damaged
    /// entry fails this read closed and can never serve a wrong byte.
    /// Staged (not yet admitted) bytes live under `staging/` and are
    /// unreachable from this read, as is every name outside `retained/`.
    pub fn retained_bytes(&self, target: &ContentId) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        {
            let mut file = open_nofollow(&self.retained_path(target))?;
            // The cap is one byte past the admission bound, so an
            // oversized damaged entry is detected, never buffered.
            let mut bounded = (&mut file).take(MAX_CONTENT + 1);
            bounded.read_to_end(&mut bytes)?;
        }
        if bytes.is_empty() || bytes.len() as u64 > MAX_CONTENT {
            return Err(Error::Corrupt(
                "retained entry is empty or oversized".into(),
            ));
        }
        if *blake3::hash(&bytes).as_bytes() != *target {
            return Err(Error::Corrupt(format!(
                "retained entry {} does not verify to its content id",
                hex::encode(target)
            )));
        }
        Ok(bytes)
    }

    /// Reserve a staging slot for immutable content with the default lease
    /// and grace terms.
    pub fn create(&self, target: ContentId, length: u64) -> Result<Summary> {
        self.create_with_terms(target, length, DEFAULT_LEASE, DEFAULT_GRACE)
    }

    /// Reserve a staging slot for `length` bytes that will hash to
    /// `target`. Refuses a content id that is already retained or has a
    /// live (open or admitted) reservation; a released reservation frees
    /// its content id again.
    pub fn create_with_terms(
        &self,
        target: ContentId,
        length: u64,
        lease_term: Duration,
        grace_term: Duration,
    ) -> Result<Summary> {
        if length > MAX_CONTENT {
            return Err(Error::TooLarge {
                what: "content length",
                max: MAX_CONTENT,
                actual: length,
            });
        }
        if lease_term.is_zero() {
            return Err(Error::Invalid("zero lease term"));
        }
        if lease_term > MAX_TERM || grace_term > MAX_TERM {
            return Err(Error::TooLarge {
                what: "lease or grace term",
                max: dur_micros(MAX_TERM),
                actual: dur_micros(lease_term.max(grace_term)),
            });
        }
        let mut ledger = self.0.ledger.lock().unwrap();
        if ledger.records.len() >= MAX_RECORDS {
            return Err(Error::LedgerFull(MAX_RECORDS));
        }
        if ledger.by_target.contains_key(&target) || self.is_retained(&target) {
            return Err(Error::TargetTaken(target));
        }
        let seq = ledger.next_seq;
        ledger.next_seq = ledger.next_seq.saturating_add(1);
        let rec = Record {
            id: derive_id(&target, seq),
            seq,
            target,
            length,
            generation: 1,
            state: State::Reserved,
            lease_term_micros: dur_micros(lease_term),
            grace_term_micros: dur_micros(grace_term),
            created_unix_micros: now_unix_micros(),
            admitted_unix_micros: 0,
            released_unix_micros: 0,
        };
        self.persist(&rec)?;
        let deadline = self
            .0
            .clock
            .now_micros()
            .saturating_add(rec.lease_term_micros);
        ledger.live.insert(
            rec.id,
            Live {
                lease_deadline_micros: deadline,
            },
        );
        ledger.by_target.insert(target, rec.id);
        ledger.records.insert(rec.id, rec.clone());
        Ok(self.summary(&ledger, &rec))
    }

    /// Stage the immutable content of a reserved slot. The bytes are
    /// written privately under `staging/`, fsynced and read back before the
    /// record moves to `staged`; nothing is visible in the retained
    /// namespace until [`Self::promote`]. Exact length and content id are
    /// checked before any write; on failure the reservation stays
    /// `reserved` and staging may be retried.
    pub fn stage(&self, id: &Id, expected_generation: u64, content: &[u8]) -> Result<Summary> {
        let mut ledger = self.0.ledger.lock().unwrap();
        let rec = current(&ledger, id)?;
        if rec.state != State::Reserved {
            return Err(Error::WrongState {
                operation: "stage",
                wanted: "reserved",
                actual: rec.state,
            });
        }
        check_generation(rec, expected_generation)?;
        let actual_len = content.len() as u64;
        if actual_len != rec.length {
            return Err(Error::LengthMismatch {
                expected: rec.length,
                actual: actual_len,
            });
        }
        let actual = *blake3::hash(content).as_bytes();
        if actual != rec.target {
            return Err(Error::HashMismatch {
                expected: rec.target,
                actual,
            });
        }
        let records = self.0.root.join(RECORDS_DIR);
        let staging = self.0.root.join(STAGING_DIR);
        crate::space::refuse_low_volume([self.root(), &records, &staging])?;
        self.write_staged(&rec.id, content)?;
        let mut updated = rec.clone();
        updated.state = State::Staged;
        updated.generation += 1;
        self.persist(&updated)?;
        ledger.records.insert(updated.id, updated.clone());
        Ok(self.summary(&ledger, &updated))
    }

    /// Renew the lease of an open reservation. Bumps the checked generation
    /// and restarts the lease term; the grace window follows the lease.
    /// Terminal states (admitted, released) are never renewed.
    pub fn renew(&self, id: &Id, expected_generation: u64) -> Result<Summary> {
        let mut ledger = self.0.ledger.lock().unwrap();
        let rec = current(&ledger, id)?;
        if !rec.state.is_open() {
            return Err(Error::WrongState {
                operation: "renew",
                wanted: "reserved or staged",
                actual: rec.state,
            });
        }
        check_generation(rec, expected_generation)?;
        let mut updated = rec.clone();
        updated.generation += 1;
        self.persist(&updated)?;
        let deadline = self
            .0
            .clock
            .now_micros()
            .saturating_add(updated.lease_term_micros);
        ledger.live.insert(
            updated.id,
            Live {
                lease_deadline_micros: deadline,
            },
        );
        ledger.records.insert(updated.id, updated.clone());
        Ok(self.summary(&ledger, &updated))
    }

    /// Admit the staged immutable content into the permanently retained
    /// namespace.
    ///
    /// Idempotent: once admitted, the outcome is a durable immutable fact,
    /// so a replayed promote — including one carrying a stale generation
    /// after a lost reply — succeeds with the recorded outcome and changes
    /// nothing. An open reservation is checked against `expected_generation`
    /// and its staged bytes are verified again at admission time before
    /// they are published.
    pub fn promote(&self, id: &Id, expected_generation: u64) -> Result<Admission> {
        let mut ledger = self.0.ledger.lock().unwrap();
        let rec = current(&ledger, id)?;
        if rec.state == State::Admitted {
            // Idempotent read of the recorded outcome; no generation check.
            return Ok(Admission {
                id: rec.id,
                target: rec.target,
                length: rec.length,
                generation: rec.generation,
            });
        }
        if rec.state != State::Staged {
            return Err(Error::WrongState {
                operation: "promote",
                wanted: "staged",
                actual: rec.state,
            });
        }
        check_generation(rec, expected_generation)?;
        if !self.installed_direct(rec)? {
            self.admit(rec)?;
        }
        let updated = self.record_direct(rec)?;
        ledger.records.insert(updated.id, updated.clone());
        Ok(Admission {
            id: updated.id,
            target: updated.target,
            length: updated.length,
            generation: updated.generation,
        })
    }

    fn record_direct(&self, rec: &Record) -> Result<Record> {
        let mut updated = rec.clone();
        updated.state = State::Admitted;
        updated.generation += 1;
        updated.admitted_unix_micros = now_unix_micros();
        self.persist(&updated)?;
        Ok(updated)
    }

    /// Explicitly abort a producer's reservation. A `released` record
    /// replays its recorded summary at any generation; an `admitted`
    /// record returns [`Error::WrongState`] at any generation. An open
    /// reservation is fenced by `expected_generation` before any change.
    ///
    /// If a staged reservation already has a retained entry from an
    /// interrupted admission, verify and sync it, unlink only a staging
    /// name for the same file (or accept an absent name), and sync staging.
    /// Persist admission at generation + 1 and return [`Error::WrongState`].
    /// This releases nothing, records no abort time, and leaves the content
    /// id taken. A conflicting entry returns [`Error::RetainedConflict`];
    /// storage errors propagate without releasing. This does not commit a
    /// log entry: an uncommitted append can no longer resume against the
    /// now-admitted reservation, but committed entries still replay.
    ///
    /// Otherwise, release the open reservation at generation + 1, record
    /// the wall-clock abort time, and free the content id. Staged bytes
    /// stay in place for sealed sweep after the post-abort grace.
    pub fn abort(&self, id: &Id, expected_generation: u64) -> Result<Summary> {
        let mut ledger = self.0.ledger.lock().unwrap();
        let rec = current(&ledger, id)?;
        if rec.state == State::Released {
            // The recorded outcome is a durable immutable fact; a replay
            // is a read of that fact, like a recorded admission.
            return Ok(self.summary(&ledger, rec));
        }
        if !rec.state.is_open() {
            return Err(Error::WrongState {
                operation: "abort",
                wanted: "reserved or staged",
                actual: rec.state,
            });
        }
        check_generation(rec, expected_generation)?;
        if rec.state == State::Staged && self.installed_direct(rec)? {
            let updated = self.record_direct(rec)?;
            ledger.records.insert(updated.id, updated);
            return Err(Error::WrongState {
                operation: "abort",
                wanted: "reserved or staged",
                actual: State::Admitted,
            });
        }
        let mut updated = rec.clone();
        updated.state = State::Released;
        updated.generation += 1;
        updated.released_unix_micros = now_unix_micros();
        self.persist(&updated)?;
        ledger.records.insert(updated.id, updated.clone());
        ledger.by_target.remove(&updated.target);
        Ok(self.summary(&ledger, &updated))
    }

    /// One reservation's current durable state and lease observation.
    pub fn get(&self, id: &Id) -> Result<Summary> {
        let ledger = self.0.ledger.lock().unwrap();
        let rec = current(&ledger, id)?;
        Ok(self.summary(&ledger, rec))
    }

    /// Append one application frame to the vault log, atomically
    /// converting the staged reservation into a permanent history root:
    /// the staged bytes are admitted into the retained namespace and the
    /// log entry — the single durable commit point — binds the request
    /// id, the reservation, the content id and the frame together.
    ///
    /// Lock order is ledger, then log; no other path takes them in
    /// reverse. A committed request id is a durable immutable fact: the
    /// identical replay (same id, same reservation, byte-identical
    /// frame) answers the recorded outcome and appends nothing; any
    /// other reuse of the id is [`Error::RequestConflict`]. Before the
    /// log commit, retry re-runs admission while the reservation is still
    /// staged at `expected_generation`; an explicit [`Self::abort`] can
    /// end resumability without committing the frame. After the log commit,
    /// reopen reconciliation derives the admitted state from the entry
    /// (see [`Self::reconcile_committed_admission`]).
    pub fn append_to(
        &self,
        log: &crate::vault::ManagedLog,
        request: &Id,
        id: &Id,
        expected_generation: u64,
        frame: &[u8],
    ) -> Result<(bool, crate::vault::LogHeader)> {
        if frame.is_empty() {
            return Err(Error::Invalid("empty append frame"));
        }
        if frame.len() as u64 > crate::vault::MAX_FRAME {
            return Err(Error::TooLarge {
                what: "append frame",
                max: crate::vault::MAX_FRAME,
                actual: frame.len() as u64,
            });
        }
        let mut ledger = self.0.ledger.lock().unwrap();
        // 1. A committed request id replays its recorded outcome first,
        //    like a recorded admission — regardless of any generation.
        if let Some(header) = log.header_for_request(request)? {
            if header.reservation != *id {
                return Err(Error::RequestConflict);
            }
            let stored = log.frame_of(header.seq)?;
            if stored != frame {
                return Err(Error::RequestConflict);
            }
            return Ok((false, header));
        }
        // 2. The reservation must be staged at the caller's generation.
        let rec = ledger.records.get_mut(id).ok_or(Error::NotFound(*id))?;
        if rec.state != State::Staged {
            return Err(Error::WrongState {
                operation: "append",
                wanted: "staged",
                actual: rec.state,
            });
        }
        check_generation(rec, expected_generation)?;
        // 3. Admit the staged bytes into the retained namespace (verified
        //    hard link, resumable exactly like a direct admission).
        self.admit(rec)?;
        // 4. The log entry is the single commit point binding the record
        //    and the permanent history root together.
        let header = log.commit(
            request,
            id,
            &rec.target,
            rec.length,
            rec.generation + 1,
            frame,
        )?;
        // The log has committed. Publish its outcome under the ledger lock
        // even if the derived write fails; reopen repairs the disk record.
        rec.state = State::Admitted;
        rec.generation = header.generation;
        rec.admitted_unix_micros = header.unix_micros;
        self.persist(rec)?;
        Ok((true, header))
    }

    /// Reopen reconciliation: derive the durable admitted outcome of one
    /// committed log entry onto its reservation record. Called for every
    /// entry at open, before the store serves. Idempotent: an already
    /// consistent record is left untouched; any mismatch between the
    /// committed entry and the record is corruption and fails closed.
    pub(crate) fn reconcile_committed_admission(
        &self,
        reservation: &Id,
        target: &ContentId,
        length: u64,
        generation: u64,
        admitted_unix_micros: u64,
    ) -> Result<()> {
        let mut ledger = self.0.ledger.lock().unwrap();
        let rec = ledger.records.get_mut(reservation).ok_or_else(|| {
            Error::Corrupt(format!(
                "committed log entry names unknown reservation {}",
                hex::encode(reservation)
            ))
        })?;
        if rec.target != *target || rec.length != length {
            return Err(Error::Corrupt(format!(
                "committed log entry {} disagrees with its reservation",
                hex::encode(reservation)
            )));
        }
        match rec.state {
            State::Admitted => {
                if rec.generation != generation {
                    return Err(Error::Corrupt(format!(
                        "committed log entry {} disagrees with its admitted record",
                        hex::encode(reservation)
                    )));
                }
            }
            State::Staged => {
                if rec.generation + 1 != generation {
                    return Err(Error::Corrupt(format!(
                        "committed log entry {} disagrees with its staged record",
                        hex::encode(reservation)
                    )));
                }
                rec.state = State::Admitted;
                rec.generation = generation;
                rec.admitted_unix_micros = admitted_unix_micros;
                self.persist(rec)?;
            }
            _ => {
                return Err(Error::Corrupt(format!(
                    "committed log entry {} names a non-appendable reservation",
                    hex::encode(reservation)
                )));
            }
        }
        Ok(())
    }

    /// The lease observation of a record on the injected monotonic clock.
    fn lease_of(&self, ledger: &Ledger, rec: &Record, now: u64) -> Lease {
        let deadline = ledger
            .live
            .get(&rec.id)
            .map(|live| live.lease_deadline_micros)
            .unwrap_or_else(|| now.saturating_add(rec.lease_term_micros));
        if now < deadline {
            Lease::Active {
                remaining: micros_dur(deadline - now),
            }
        } else {
            let grace_end = deadline.saturating_add(rec.grace_term_micros);
            if now < grace_end {
                Lease::InGrace {
                    remaining: micros_dur(grace_end - now),
                }
            } else {
                Lease::Abandoned
            }
        }
    }

    /// The never-admitted reservations eligible for the next seal, in
    /// canonical (ascending id) order. Eligibility is the server's own
    /// decision and always rests on the producer's explicit, durable
    /// abort: an unresolved reservation is never eligible, no matter how
    /// old it is or how far its lease and grace have elapsed.
    fn sweep_candidates(&self, ledger: &Ledger) -> Result<Vec<SweepEntry>> {
        let now_unix = now_unix_micros();
        let grace = dur_micros(ABORT_GRACE);
        let mut entries = Vec::new();
        for rec in ledger.records.values() {
            // Only an explicit producer abort (a released record carrying
            // its abort wall clock) declares the work abandoned. Open
            // reservations are preserved indefinitely; admitted ones are
            // permanent history.
            if rec.state != State::Released || rec.released_unix_micros == 0 {
                continue;
            }
            // The post-abort grace runs on the durable wall clock, so it
            // survives restarts and no seal can shorten it.
            if now_unix.saturating_sub(rec.released_unix_micros) < grace {
                continue;
            }
            // A retained entry shares the inode of an interrupted
            // admission's staging name (or the admission is resumable);
            // either way the staging name is not freeable garbage.
            if fs::symlink_metadata(self.retained_path(&rec.target)).is_ok() {
                continue;
            }
            entries.push(SweepEntry {
                id: rec.id,
                generation: rec.generation,
                state: rec.state,
                length: rec.length,
            });
        }
        // Already-reclaimed records are named by an existing receipt;
        // their staging is gone and they never re-enter a fresh seal.
        let reclaimed = self.reclaimed_ids()?;
        entries.retain(|entry| !reclaimed.contains(&entry.id));
        entries.sort_by_key(|entry| entry.id);
        Ok(entries)
    }

    /// Load and fully check a sealed manifest. `Ok(None)` only when no file
    /// is stored under its id.
    fn load_manifest(&self, manifest: &Id) -> Result<Option<SweepManifest>> {
        let path = self
            .0
            .root
            .join(SWEEPS_DIR)
            .join(format!("{}{MANIFEST_SUFFIX}", hex::encode(manifest)));
        let bytes = match read_file_nofollow(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let parsed = parse_manifest(&bytes)?;
        if parsed.manifest != *manifest {
            return Err(Error::Corrupt(
                "sealed manifest is stored under the wrong name".into(),
            ));
        }
        Ok(Some(parsed))
    }

    /// Load and fully check the receipt of a manifest. `Ok(None)` only when
    /// no receipt exists yet.
    fn load_receipt(&self, manifest: &Id) -> Result<Option<SweepReceipt>> {
        let path = self
            .0
            .root
            .join(SWEEPS_DIR)
            .join(format!("{}{RECEIPT_SUFFIX}", hex::encode(manifest)));
        let bytes = match read_file_nofollow(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let parsed = parse_receipt(&bytes)?;
        if parsed.manifest != *manifest {
            return Err(Error::Corrupt(
                "sweep receipt is stored under the wrong name".into(),
            ));
        }
        Ok(Some(parsed))
    }

    /// The reservation ids named by committed sweep receipts: their
    /// staging was already reclaimed, so they never re-enter a fresh
    /// seal. Every receipt file must stay parseable: fail closed.
    fn reclaimed_ids(&self) -> Result<std::collections::HashSet<Id>> {
        let dir = self.0.root.join(SWEEPS_DIR);
        let mut ids = std::collections::HashSet::new();
        for entry in fs::read_dir(&dir)? {
            let entry = entry.map_err(|e| Error::Io(e.kind()))?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // Inert orphans of interrupted writes: ignored, never read.
            if name.starts_with(TMP_PREFIX) || name.ends_with(MANIFEST_SUFFIX) {
                continue;
            }
            let Some(stem) = name.strip_suffix(RECEIPT_SUFFIX) else {
                return Err(Error::Corrupt(format!(
                    "unknown entry {name:?} in {SWEEPS_DIR}/"
                )));
            };
            let Some(manifest) = parse_hex32(stem) else {
                return Err(Error::Corrupt(format!(
                    "unknown entry {name:?} in {SWEEPS_DIR}/"
                )));
            };
            let receipt = self
                .load_receipt(&manifest)?
                .ok_or_else(|| Error::Corrupt(format!("sweep receipt {stem} cannot be read")));
            for entry in receipt?.entries {
                ids.insert(entry.id);
            }
        }
        Ok(ids)
    }

    /// Durably create a sweep file (manifest or receipt) in `sweeps/`.
    fn persist_sweep(&self, final_name: &str, bytes: &[u8]) -> Result<()> {
        Self::persist_atomic(&self.0.root.join(SWEEPS_DIR), final_name, bytes)
    }

    /// Remove a sealed manifest without a receipt (drifted or expired): the
    /// decision can no longer execute as sealed, so a fresh seal may be
    /// made. Nothing was ever reclaimed under it.
    fn retire_manifest(&self, manifest: &Id) -> Result<()> {
        let dir = self.0.root.join(SWEEPS_DIR);
        match fs::remove_file(dir.join(format!("{}{MANIFEST_SUFFIX}", hex::encode(manifest)))) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        sync_dir(&dir)?;
        Ok(())
    }

    /// All reservations in creation order. Bounded by [`MAX_RECORDS`].
    pub fn list(&self) -> Result<Vec<Summary>> {
        let ledger = self.0.ledger.lock().unwrap();
        let mut recs: Vec<_> = ledger.records.values().collect();
        recs.sort_by_key(|rec| rec.seq);
        Ok(recs.iter().map(|rec| self.summary(&ledger, rec)).collect())
    }

    /// The live (open or admitted) reservation currently holding a content
    /// id, if any. Released reservations never hold their content id; a
    /// retained entry without a reservation is not reported here (read
    /// [`Self::is_retained`] for that). Wire callers use this to make a
    /// repeated reserve for the same content id and length an idempotent
    /// replay instead of a conflict, like an existing v1 blob.
    pub fn live_for_target(&self, target: &ContentId) -> Result<Option<Summary>> {
        let ledger = self.0.ledger.lock().unwrap();
        match ledger.by_target.get(target) {
            Some(id) => {
                let rec = ledger.records.get(id).expect("by_target is consistent");
                Ok(Some(self.summary(&ledger, rec)))
            }
            None => Ok(None),
        }
    }

    /// The durable receipt stored for a sealed sweep manifest, if one has
    /// committed. Read-only: wire callers use it to distinguish the first
    /// execution of a request (a new receipt) from its exact durable replay
    /// (the recorded one) and answer `201`/`200` accordingly.
    pub fn sweep_receipt(&self, manifest: &Id) -> Result<Option<SweepReceipt>> {
        self.load_receipt(manifest)
    }

    // ---- sealed sweep: managed-only physical reclaim ----

    /// Seal the eligible explicitly-abandoned reservations into a durable,
    /// content-addressed sweep manifest under `sweeps/`.
    ///
    /// Eligible: an explicit producer abort (a durable `released` record
    /// carrying its abort wall clock) at least [`ABORT_GRACE`] ago, not
    /// named by an existing receipt, and with no retained entry for its
    /// content id. The manifest binds every entry's checked generation.
    ///
    /// Re-sealing the same eligible set returns the same manifest. While a
    /// live (unreclaimed, unexpired) seal of a different set exists, a new
    /// seal is [`Error::SweepConflict`]; resolve the live one first.
    /// Managed-only by construction: this handle set exists only on a
    /// managed store, and legacy vaults are never opened, read or modified.
    pub fn sweep_seal(&self) -> Result<SweepManifest> {
        let ledger = self.0.ledger.lock().unwrap();
        let entries = self.sweep_candidates(&ledger)?;
        let manifest = derive_manifest_id(&entries);
        if let Some(existing) = self.load_manifest(&manifest)? {
            // Exact seal retry: the same eligible set is already sealed.
            return Ok(existing);
        }
        let dir = self.0.root.join(SWEEPS_DIR);
        let mut seals = 0usize;
        for entry in fs::read_dir(&dir)? {
            let entry = entry.map_err(|e| Error::Io(e.kind()))?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // Inert orphans of interrupted writes: ignored, never read.
            if name.starts_with(TMP_PREFIX) || name.ends_with(RECEIPT_SUFFIX) {
                continue;
            }
            let Some(stem) = name.strip_suffix(MANIFEST_SUFFIX) else {
                return Err(Error::Corrupt(format!(
                    "unknown entry {name:?} in {SWEEPS_DIR}/"
                )));
            };
            let Some(id) = parse_hex32(stem) else {
                return Err(Error::Corrupt(format!(
                    "unknown entry {name:?} in {SWEEPS_DIR}/"
                )));
            };
            // Every sealed manifest must stay parseable: fail closed.
            if self.load_manifest(&id)?.is_none() {
                return Err(Error::Corrupt(format!(
                    "sealed manifest {stem} cannot be read"
                )));
            }
            seals += 1;
            let receipt = dir.join(format!("{stem}{RECEIPT_SUFFIX}"));
            if fs::symlink_metadata(&receipt).is_err() {
                // A live seal of a different set must be resolved first.
                return Err(Error::SweepConflict);
            }
        }
        if seals >= MAX_SWEEP_SEALS {
            return Err(Error::SweepFull(MAX_SWEEP_SEALS));
        }
        let sealed = SweepManifest {
            manifest,
            sealed_unix_micros: now_unix_micros(),
            entries,
        };
        self.persist_sweep(
            &format!("{}{MANIFEST_SUFFIX}", hex::encode(sealed.manifest)),
            &encode_manifest(&sealed),
        )?;
        Ok(sealed)
    }

    /// Physically reclaim the staging blocks of a sealed sweep manifest,
    /// exactly once per request id (any 32 bytes; the caller's
    /// idempotence key).
    ///
    /// Every sealed entry is an explicitly producer-aborted reservation
    /// (durable `released` at the recorded abort wall clock), so no
    /// transition runs here: the abort already committed before the seal.
    /// Before anything changes, the manifest's bindings are re-validated:
    /// each record must still be the released reservation at its sealed
    /// generation, and the post-abort grace must still have fully
    /// elapsed. Only the sealed reservations' staging blocks are
    /// unlinked; the retained namespace is never touched, and a legacy
    /// vault has no sweep surface at all. The receipt is written last: a
    /// crash before it leaves the idempotent unlinks redoable, and its
    /// existence is the completion proof. Replaying the same request —
    /// including after a restart — returns the exact same receipt and
    /// changes nothing; a different request id on a reclaimed manifest is
    /// [`Error::SweepConflict`].
    pub fn sweep_reclaim(&self, manifest: &Id, request: &Id) -> Result<SweepReceipt> {
        let ledger = self.0.ledger.lock().unwrap();
        let sealed = self.load_manifest(manifest)?.ok_or(Error::UnknownSweep)?;
        // Idempotent replay first: a receipt is a durable immutable fact,
        // like a recorded admission. No generation or clock check applies.
        if let Some(prev) = self.load_receipt(manifest)? {
            if &prev.request == request {
                return Ok(prev);
            }
            return Err(Error::SweepConflict);
        }
        // Wall-clock seal validity: durable across restarts.
        let now_unix = now_unix_micros();
        if now_unix.saturating_sub(sealed.sealed_unix_micros) > dur_micros(SEAL_LIFETIME) {
            self.retire_manifest(manifest)?;
            return Err(Error::SweepExpired);
        }
        // All-or-nothing preflight against the sealed bindings. Released
        // records are terminal, so nothing can have moved them since the
        // seal; any deviation is external damage and fails closed.
        let grace = dur_micros(ABORT_GRACE);
        let mut plan: Vec<(SweepEntry, ContentId)> = Vec::with_capacity(sealed.entries.len());
        for entry in &sealed.entries {
            if entry.state != State::Released {
                // A seal never names anything but explicitly abandoned
                // reservations; a crafted or foreign manifest is refused.
                self.retire_manifest(manifest)?;
                return Err(Error::SweepDrift {
                    id: entry.id,
                    why: "sealed entry is not an explicitly abandoned reservation",
                });
            }
            let Some(rec) = ledger.records.get(&entry.id) else {
                self.retire_manifest(manifest)?;
                return Err(Error::SweepDrift {
                    id: entry.id,
                    why: "record missing",
                });
            };
            if rec.state != State::Released
                || rec.released_unix_micros == 0
                || rec.generation != entry.generation
            {
                let why = if rec.generation != entry.generation {
                    "generation moved since the seal"
                } else {
                    "record is not an explicitly abandoned reservation"
                };
                self.retire_manifest(manifest)?;
                return Err(Error::SweepDrift { id: entry.id, why });
            }
            if now_unix.saturating_sub(rec.released_unix_micros) < grace {
                // The seal stays valid; only early. The post-abort grace
                // runs on the durable wall clock, so this is a question
                // of elapsed time, never of a re-armed lease.
                return Err(Error::NotAbandoned { id: entry.id });
            }
            plan.push((entry.clone(), rec.target));
        }
        // Physical reclaim: only the sealed reservations' staging blocks.
        // The retained namespace is never touched here.
        let staging = self.0.root.join(STAGING_DIR);
        for (entry, _) in &plan {
            let hex_id = hex::encode(entry.id);
            for name in [
                format!("{hex_id}{STAGE_SUFFIX}"),
                format!("{hex_id}{PARTIAL_SUFFIX}"),
            ] {
                match fs::remove_file(staging.join(&name)) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        if !plan.is_empty() {
            sync_dir(&staging)?;
        }
        // Receipt last: writing it is the completion point. A crash before
        // it leaves every unlink idempotently redoable.
        let receipt = SweepReceipt {
            manifest: *manifest,
            request: *request,
            reclaimed_unix_micros: now_unix_micros(),
            entries: plan
                .iter()
                .map(|(entry, target)| SweepReceiptEntry {
                    id: entry.id,
                    target: *target,
                    length: entry.length,
                    // No transition runs at reclaim time: the entry is
                    // already terminal at its sealed generation.
                    generation: entry.generation,
                })
                .collect(),
        };
        self.persist_sweep(
            &format!("{}{RECEIPT_SUFFIX}", hex::encode(receipt.manifest)),
            &encode_receipt(&receipt),
        )?;
        Ok(receipt)
    }

    // ---- internals ----

    fn summary(&self, ledger: &Ledger, rec: &Record) -> Summary {
        let now = self.0.clock.now_micros();
        let lease = self.lease_of(ledger, rec, now);
        Summary {
            id: rec.id,
            seq: rec.seq,
            target: rec.target,
            length: rec.length,
            generation: rec.generation,
            state: rec.state,
            lease,
            lease_term: micros_dur(rec.lease_term_micros),
            grace_term: micros_dur(rec.grace_term_micros),
        }
    }

    /// Durably replace a record: inert temp name, fsync, atomic rename,
    /// ledger directory sync. The rename is the commit point; a crash
    /// before it leaves the previous record complete.
    fn persist(&self, rec: &Record) -> Result<()> {
        let dir = self.0.root.join(RECORDS_DIR);
        let bytes = encode_record(rec);
        Self::persist_atomic(
            &dir,
            &format!("{}{RECORD_SUFFIX}", hex::encode(rec.id)),
            &bytes,
        )
    }

    /// Durably create a checked file: inert temp name, fsync, atomic rename,
    /// directory sync. The rename is the commit point; a crash before it
    /// leaves the previous file complete.
    pub(crate) fn persist_atomic(dir: &Path, final_name: &str, bytes: &[u8]) -> Result<()> {
        let final_path = dir.join(final_name);
        let mut written = false;
        for attempt in 0u32..16 {
            let tmp = dir.join(format!("{TMP_PREFIX}{final_name}.{attempt}"));
            let mut file = match OpenOptions::new().write(true).create_new(true).open(&tmp) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            };
            file.write_all(bytes).map_err(|e| Error::Io(e.kind()))?;
            file.sync_all().map_err(|e| Error::Io(e.kind()))?;
            drop(file);
            fs::rename(&tmp, &final_path).map_err(|e| Error::Io(e.kind()))?;
            written = true;
            break;
        }
        if !written {
            return Err(Error::Io(io::ErrorKind::AlreadyExists));
        }
        sync_dir(dir).map_err(|e| Error::Io(e.kind()))?;
        Ok(())
    }

    /// Write the staging body: unlink any stale attempt of ours, write an
    /// inert partial, fsync, read the whole body back and verify it, then
    /// publish the final staging name and sync. The staged bytes stay
    /// invisible outside `staging/`.
    fn write_staged(&self, id: &Id, content: &[u8]) -> Result<()> {
        let dir = self.0.root.join(STAGING_DIR);
        let hex_id = hex::encode(id);
        let stage = dir.join(format!("{hex_id}{STAGE_SUFFIX}"));
        let partial = dir.join(format!("{hex_id}{PARTIAL_SUFFIX}"));
        for stale in [&stage, &partial] {
            match fs::remove_file(stale) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        sync_dir(&dir)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&partial)?;
        file.write_all(content).map_err(|e| Error::Io(e.kind()))?;
        file.sync_all().map_err(|e| Error::Io(e.kind()))?;
        drop(file);
        // Read back: what was staged must verify before it can be admitted.
        let (len, hash) = read_checked(&partial)?;
        if len != content.len() as u64 || hash != *blake3::hash(content).as_bytes() {
            return Err(Error::Corrupt("staged read-back mismatch".into()));
        }
        fs::rename(&partial, &stage).map_err(|e| Error::Io(e.kind()))?;
        sync_dir(&dir)?;
        Ok(())
    }

    /// Discard any staged bytes of a reservation (release path). The
    /// retained namespace is never touched here.
    fn discard_staged(&self, id: &Id) -> Result<()> {
        let dir = self.0.root.join(STAGING_DIR);
        let hex_id = hex::encode(id);
        for name in [
            format!("{hex_id}{STAGE_SUFFIX}"),
            format!("{hex_id}{PARTIAL_SUFFIX}"),
        ] {
            match fs::remove_file(dir.join(name)) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        sync_dir(&dir)?;
        Ok(())
    }

    fn installed_direct(&self, rec: &Record) -> Result<bool> {
        use std::os::unix::fs::MetadataExt;

        let path = self.retained_path(&rec.target);
        let shard = path.parent().expect("retained shard");
        for dir in [self.0.root.join(RETAINED_DIR).as_path(), shard] {
            match fs::symlink_metadata(dir) {
                Ok(meta) if meta.is_dir() => (),
                Ok(_) => return Err(Error::RetainedConflict),
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e.into()),
            }
        }
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => (),
            Ok(_) => return Err(Error::RetainedConflict),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        let mut file = open_nofollow(&path)?;
        let retained = file.metadata()?;
        if retained.len() != rec.length || checked_digest(&mut file)? != (rec.length, rec.target) {
            return Err(Error::RetainedConflict);
        }
        file.sync_all()?;
        sync_dir(shard)?;
        sync_dir(&self.0.root.join(RETAINED_DIR))?;
        let staging = self.0.root.join(STAGING_DIR);
        let stage = staging.join(format!("{}{STAGE_SUFFIX}", hex::encode(rec.id)));
        match fs::symlink_metadata(&stage) {
            Ok(meta) if (meta.dev(), meta.ino()) == (retained.dev(), retained.ino()) => {
                fs::remove_file(&stage)?;
            }
            Ok(_) => return Err(Error::RetainedConflict),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        sync_dir(&staging)?;
        Ok(true)
    }

    /// Publish staged bytes into the permanently retained namespace with
    /// no-replace semantics, verifying everything on the way. Safe to
    /// replay after a crash in any window: an existing retained entry that
    /// verifies to the reservation completes the admission; anything else
    /// is a conflict and is never overwritten.
    fn admit(&self, rec: &Record) -> Result<()> {
        let staging = self.0.root.join(STAGING_DIR);
        let hex_id = hex::encode(rec.id);
        let stage = staging.join(format!("{hex_id}{STAGE_SUFFIX}"));
        let retained = self.retained_path(&rec.target);

        let records = self.0.root.join(RECORDS_DIR);
        let retained_root = self.0.root.join(RETAINED_DIR);
        let shard = retained
            .parent()
            .ok_or_else(|| Error::Corrupt("retained path has no parent".into()))?;
        crate::space::refuse_low_volume([
            self.root(),
            records.as_path(),
            &staging,
            &retained_root,
            shard,
        ])?;

        if fs::symlink_metadata(&stage).is_ok() {
            // Checked admission: the staged bytes are re-verified now, not
            // trusted from the earlier staging call.
            let (len, hash) = read_checked(&stage)?;
            if len != rec.length || hash != rec.target {
                return Err(Error::Corrupt(
                    "staged content no longer matches its reservation".into(),
                ));
            }
            // Ensure the shard and publish by hard link: it fails if the
            // name exists, so an earlier admitted object is never replaced.
            let shard = retained
                .parent()
                .ok_or_else(|| Error::Corrupt("retained path has no parent".into()))?;
            let target_hex = hex::encode(rec.target);
            ensure_child(&self.0.root.join(RETAINED_DIR), &target_hex[..2])?;
            match fs::hard_link(&stage, &retained) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    self.check_retained(rec)?;
                }
                Err(e) => return Err(e.into()),
            }
            sync_dir(shard)?;
            self.discard_staged(&rec.id)?;
            self.check_retained(rec)?;
            return Ok(());
        }

        // No staged name: either a crash after the staging unlink of a
        // previous promote attempt (the retained entry must verify), or the
        // content is genuinely gone (fail closed).
        self.check_retained(rec)?;
        Ok(())
    }

    /// The retained entry must exist and verify exactly to this
    /// reservation's content id and length.
    fn check_retained(&self, rec: &Record) -> Result<()> {
        let retained = self.retained_path(&rec.target);
        match read_checked(&retained) {
            Ok((len, hash)) if len == rec.length && hash == rec.target => Ok(()),
            Ok(_) => Err(Error::RetainedConflict),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(Error::Corrupt(
                "staged content missing and no retained object for this reservation".into(),
            )),
            Err(e) if e.kind() == io::ErrorKind::InvalidInput => Err(Error::RetainedConflict),
            Err(e) => Err(e.into()),
        }
    }
}

fn current<'a>(ledger: &'a Ledger, id: &Id) -> Result<&'a Record> {
    ledger.records.get(id).ok_or(Error::NotFound(*id))
}

fn check_generation(rec: &Record, expected: u64) -> Result<()> {
    if rec.generation != expected {
        return Err(Error::GenerationMismatch {
            expected,
            actual: rec.generation,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real managed store in a real temp directory. The parent TempDir is
    /// returned so the store outlives the caller's borrows of `root`.
    fn temp_store() -> (tempfile::TempDir, PathBuf) {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("managed-store");
        crate::managed::init(&root).unwrap();
        (parent, root)
    }

    fn payload(len: usize, fill: u8) -> (ContentId, Vec<u8>) {
        let bytes = vec![fill; len];
        let id = *blake3::hash(&bytes).as_bytes();
        (id, bytes)
    }

    /// Compare the durable outcome of two summaries, ignoring the
    /// process-local lease observation (whose `remaining` moves with the
    /// clock between calls).
    fn same_outcome(a: &Summary, b: &Summary) -> bool {
        a.id == b.id
            && a.seq == b.seq
            && a.target == b.target
            && a.length == b.length
            && a.generation == b.generation
            && a.state == b.state
    }

    fn stage_file_name(id: &Id) -> String {
        format!("{}{STAGE_SUFFIX}", hex::encode(id))
    }

    fn record_contains(root: &Path, id: &Id, needle: &str) -> bool {
        let path = root
            .join(RECORDS_DIR)
            .join(format!("{}{RECORD_SUFFIX}", hex::encode(id)));
        let text = fs::read_to_string(path).unwrap();
        text.contains(needle)
    }

    /// The required restart slice: create and renew against real temp
    /// managed storage, drop the handle (process exit), reopen from disk
    /// and assert the identity and generation were persisted, and that the
    /// restarted process grants a fresh lease instead of carrying the old
    /// grace clock across the gap.
    #[test]
    fn reservation_reopens_after_restart() {
        let (_parent, root) = temp_store();
        let clock = Arc::new(ManualClock::new());
        let (target, bytes) = payload(11, 7);

        let first = Reservations::open_with_clock(&root, clock.clone()).unwrap();
        let created = first.create(target, bytes.len() as u64).unwrap();
        assert_eq!(created.generation, 1);
        assert_eq!(created.state, State::Reserved);
        assert_eq!(created.target, target);
        assert_eq!(created.length, bytes.len() as u64);
        assert_eq!(
            created.lease,
            Lease::Active {
                remaining: DEFAULT_LEASE
            }
        );

        let renewed = first.renew(&created.id, created.generation).unwrap();
        assert_eq!(renewed.generation, 2);

        // The durable record sits on disk under the reservation identity
        // before the restart, with the renewed generation.
        let id_hex = hex::encode(created.id);
        assert!(
            root.join(RECORDS_DIR)
                .join(format!("{id_hex}{RECORD_SUFFIX}"))
                .is_file()
        );
        assert!(record_contains(
            &root,
            &created.id,
            &format!("id {id_hex}\n")
        ));
        assert!(record_contains(
            &root,
            &created.id,
            &format!("target {}\n", hex::encode(target))
        ));
        assert!(record_contains(&root, &created.id, "generation 2\n"));

        drop(first); // process exit

        // Restart: a fresh process gets a fresh monotonic clock origin.
        let second = Reservations::open_with_clock(&root, Arc::new(ManualClock::new())).unwrap();
        let reopened = second.get(&created.id).unwrap();
        assert_eq!(reopened.id, created.id);
        assert_eq!(reopened.seq, created.seq);
        assert_eq!(reopened.target, target);
        assert_eq!(reopened.length, bytes.len() as u64);
        assert_eq!(reopened.generation, 2);
        assert_eq!(reopened.state, State::Reserved);
        // A restarted process grants a fresh lease, never abandonment.
        assert_eq!(
            reopened.lease,
            Lease::Active {
                remaining: DEFAULT_LEASE
            }
        );

        // Sequence numbering continues across restarts; ids are never reused.
        let (target2, bytes2) = payload(5, 9);
        let again = second.create(target2, bytes2.len() as u64).unwrap();
        assert_eq!(again.seq, created.seq + 1);
        assert_ne!(again.id, created.id);
    }

    #[test]
    fn renew_fences_stale_generation_and_extends_lease() {
        let (_parent, root) = temp_store();
        let clock = Arc::new(ManualClock::new());
        let rs = Reservations::open_with_clock(&root, clock.clone()).unwrap();
        let (target, _bytes) = payload(3, 1);
        let s = rs.create(target, 3).unwrap();

        // A stale generation is refused and changes nothing.
        assert_eq!(
            rs.renew(&s.id, 42),
            Err(Error::GenerationMismatch {
                expected: 42,
                actual: 1
            })
        );
        assert_eq!(rs.get(&s.id).unwrap().generation, 1);

        // Lease expiry runs the grace window, then observes abandonment.
        clock.advance(DEFAULT_LEASE + Duration::from_secs(1));
        assert!(matches!(
            rs.get(&s.id).unwrap().lease,
            Lease::InGrace { .. }
        ));
        clock.advance(DEFAULT_GRACE);
        assert_eq!(rs.get(&s.id).unwrap().lease, Lease::Abandoned);

        // Abandonment is an observation only: renewal still works and
        // regrants a fresh lease.
        let renewed = rs.renew(&s.id, 1).unwrap();
        assert_eq!(renewed.generation, 2);
        assert_eq!(
            renewed.lease,
            Lease::Active {
                remaining: DEFAULT_LEASE
            }
        );

        // The renewed generation is persisted for the next process.
        drop(rs);
        let reopened = Reservations::open_with_clock(&root, Arc::new(ManualClock::new())).unwrap();
        assert_eq!(reopened.get(&s.id).unwrap().generation, 2);
    }

    #[test]
    fn stage_rejects_wrong_length_and_hash_without_state_change() {
        let (_parent, root) = temp_store();
        let rs = Reservations::open(&root).unwrap();
        let (target, bytes) = payload(8, 0);
        let s = rs.create(target, 8).unwrap();

        assert_eq!(
            rs.stage(&s.id, s.generation, &[0u8; 7]),
            Err(Error::LengthMismatch {
                expected: 8,
                actual: 7
            })
        );
        let wrong = vec![1u8; 8];
        assert_eq!(
            rs.stage(&s.id, s.generation, &wrong),
            Err(Error::HashMismatch {
                expected: target,
                actual: *blake3::hash(&wrong).as_bytes()
            })
        );

        // Neither attempt wrote staging bytes nor moved the record.
        assert_eq!(fs::read_dir(root.join(STAGING_DIR)).unwrap().count(), 0);
        let after = rs.get(&s.id).unwrap();
        assert_eq!(after.state, State::Reserved);
        assert_eq!(after.generation, 1);

        let staged = rs.stage(&s.id, s.generation, &bytes).unwrap();
        assert_eq!(staged.state, State::Staged);
        assert_eq!(staged.generation, 2);
        assert!(
            !root
                .join(STAGING_DIR)
                .join(stage_file_name(&s.id) + PARTIAL_SUFFIX)
                .exists()
        );

        // Staging twice is refused.
        assert_eq!(
            rs.stage(&s.id, staged.generation, &bytes),
            Err(Error::WrongState {
                operation: "stage",
                wanted: "reserved",
                actual: State::Staged
            })
        );
    }

    #[test]
    fn promote_is_idempotent_and_the_target_cannot_be_taken_twice() {
        let (_parent, root) = temp_store();
        let rs = Reservations::open(&root).unwrap();
        let (target, bytes) = payload(8, 0);
        let s = rs.create(target, 8).unwrap();

        // A live reservation also takes the content id.
        assert_eq!(rs.create(target, 8), Err(Error::TargetTaken(target)));

        rs.stage(&s.id, 1, &bytes).unwrap();
        // The fencing token is the staged generation; the recorded outcome
        // carries the post-transition generation (a replay must return
        // exactly this).
        let admission = rs.promote(&s.id, 2).unwrap();
        assert_eq!(
            admission,
            Admission {
                id: s.id,
                target,
                length: 8,
                generation: 3
            }
        );
        assert!(rs.is_retained(&target));
        assert_eq!(fs::read(rs.retained_path(&target)).unwrap(), bytes);
        assert!(!root.join(STAGING_DIR).join(stage_file_name(&s.id)).exists());
        assert_eq!(rs.get(&s.id).unwrap().state, State::Admitted);

        // Replayed promote (lost reply, stale generation) returns the
        // recorded outcome and changes nothing.
        assert_eq!(rs.promote(&s.id, 0), Ok(admission));
        assert_eq!(rs.get(&s.id).unwrap().generation, 3);
        assert_eq!(fs::read(rs.retained_path(&target)).unwrap(), bytes);

        // The admitted content id is taken forever, including after restart.
        assert_eq!(rs.create(target, 8), Err(Error::TargetTaken(target)));
        drop(rs);
        let reopened = Reservations::open(&root).unwrap();
        assert_eq!(reopened.promote(&s.id, 0), Ok(admission));
        assert_eq!(reopened.get(&s.id).unwrap().generation, 3);
        assert_eq!(fs::read(reopened.retained_path(&target)).unwrap(), bytes);
        assert_eq!(reopened.create(target, 8), Err(Error::TargetTaken(target)));
    }

    #[test]
    fn promote_resumes_after_crash_before_record_commit() {
        let (_parent, root) = temp_store();
        let rs = Reservations::open(&root).unwrap();
        let (target, bytes) = payload(6, 3);
        let s = rs.create(target, 6).unwrap();
        rs.stage(&s.id, 1, &bytes).unwrap();

        // Crash window: the retained entry was linked but the staging
        // unlink and record commit never ran. Replaying the promote must
        // verify the retained entry and complete.
        let hex_target = hex::encode(target);
        ensure_child(&root.join(RETAINED_DIR), &hex_target[..2]).unwrap();
        let retained = rs.retained_path(&target);
        fs::hard_link(
            root.join(STAGING_DIR).join(stage_file_name(&s.id)),
            &retained,
        )
        .unwrap();

        let admission = rs.promote(&s.id, 2).unwrap();
        assert_eq!(admission.generation, 3);
        assert_eq!(rs.get(&s.id).unwrap().state, State::Admitted);
        assert_eq!(fs::read(&retained).unwrap(), bytes);
        assert!(!root.join(STAGING_DIR).join(stage_file_name(&s.id)).exists());
    }

    #[test]
    fn promote_resumes_after_crash_after_staging_unlink() {
        let (_parent, root) = temp_store();
        let rs = Reservations::open(&root).unwrap();
        let (target, bytes) = payload(6, 4);
        let s = rs.create(target, 6).unwrap();
        rs.stage(&s.id, 1, &bytes).unwrap();

        // Crash window: the retained entry was published and the staging
        // name unlinked, but the record commit never ran.
        let hex_target = hex::encode(target);
        ensure_child(&root.join(RETAINED_DIR), &hex_target[..2]).unwrap();
        let retained = rs.retained_path(&target);
        fs::write(&retained, &bytes).unwrap();
        fs::remove_file(root.join(STAGING_DIR).join(stage_file_name(&s.id))).unwrap();

        let admission = rs.promote(&s.id, 2).unwrap();
        assert_eq!(admission.generation, 3);
        assert_eq!(rs.get(&s.id).unwrap().state, State::Admitted);
        assert_eq!(fs::read(&retained).unwrap(), bytes);
    }

    #[test]
    fn direct_reconciliation_requires_the_staging_directory_barrier() {
        let (_parent, root) = temp_store();
        let rs = Reservations::open(&root).unwrap();
        let (target, bytes) = payload(6, 11);
        let s = rs.create(target, 6).unwrap();
        let staged = rs.stage(&s.id, s.generation, &bytes).unwrap();
        let staging = root.join(STAGING_DIR);
        let stage = staging.join(stage_file_name(&s.id));
        let retained = rs.retained_path(&target);
        ensure_child(&root.join(RETAINED_DIR), &hex::encode(target)[..2]).unwrap();
        fs::hard_link(&stage, &retained).unwrap();
        fs::remove_file(&stage).unwrap();
        fs::remove_dir(&staging).unwrap();

        assert_eq!(
            rs.promote(&s.id, staged.generation),
            Err(Error::Io(io::ErrorKind::NotFound))
        );
        assert_eq!(
            rs.abort(&s.id, staged.generation),
            Err(Error::Io(io::ErrorKind::NotFound))
        );
        assert!(same_outcome(&rs.get(&s.id).unwrap(), &staged));
        assert!(record_contains(&root, &s.id, "state staged\n"));

        ensure_child(&root, STAGING_DIR).unwrap();
        assert_eq!(
            rs.abort(&s.id, staged.generation - 1),
            Err(Error::GenerationMismatch {
                expected: staged.generation - 1,
                actual: staged.generation,
            })
        );
        assert_eq!(
            rs.abort(&s.id, staged.generation),
            Err(Error::WrongState {
                operation: "abort",
                wanted: "reserved or staged",
                actual: State::Admitted,
            })
        );
        assert_eq!(rs.create(target, 6), Err(Error::TargetTaken(target)));
        drop(rs);

        let reopened = Reservations::open(&root).unwrap();
        let admission = reopened.promote(&s.id, staged.generation).unwrap();
        assert_eq!(admission.generation, staged.generation + 1);
        assert_eq!(fs::read(&retained).unwrap(), bytes);
        assert!(!stage.exists());
    }

    #[test]
    fn promote_refuses_a_conflicting_retained_entry_without_overwrite() {
        let (_parent, root) = temp_store();
        let rs = Reservations::open(&root).unwrap();
        let (target, bytes) = payload(6, 5);
        let s = rs.create(target, 6).unwrap();
        rs.stage(&s.id, 1, &bytes).unwrap();

        // A foreign entry already occupies the retained name.
        let hex_target = hex::encode(target);
        ensure_child(&root.join(RETAINED_DIR), &hex_target[..2]).unwrap();
        let retained = rs.retained_path(&target);
        let foreign = vec![0xff; 6];
        fs::write(&retained, &foreign).unwrap();

        assert_eq!(rs.promote(&s.id, 2), Err(Error::RetainedConflict));
        // The foreign entry was left untouched and the record stays staged.
        assert_eq!(fs::read(&retained).unwrap(), foreign);
        assert_eq!(rs.get(&s.id).unwrap().state, State::Staged);
    }

    #[test]
    fn retained_reads_are_verified_and_never_serve_staged_bytes() {
        let (_parent, root) = temp_store();
        let rs = Reservations::open(&root).unwrap();

        // Nothing retained yet: a plain miss (the caller maps this to the
        // unknown-object envelope; the read itself is unreachable).
        let (target, bytes) = payload(7, 0x71);
        assert!(matches!(
            rs.retained_bytes(&target),
            Err(Error::Io(io::ErrorKind::NotFound))
        ));

        // Admission publishes verified bytes; the read answers them
        // byte-exactly.
        let s = rs.create(target, 7).unwrap();
        rs.stage(&s.id, 1, &bytes).unwrap();
        rs.promote(&s.id, 2).unwrap();
        assert_eq!(rs.retained_bytes(&target).unwrap(), bytes);

        // Staged (uncommitted) bytes are never reachable: a second
        // reservation staged but not admitted reads as a miss.
        let (t2, b2) = payload(5, 0x72);
        let s2 = rs.create(t2, 5).unwrap();
        rs.stage(&s2.id, 1, &b2).unwrap();
        assert!(
            root.join(STAGING_DIR)
                .join(stage_file_name(&s2.id))
                .exists()
        );
        assert!(matches!(
            rs.retained_bytes(&t2),
            Err(Error::Io(io::ErrorKind::NotFound))
        ));

        // Damage fails closed, never a wrong byte: a flipped byte, an
        // empty entry and an oversized entry are all corruption. A name
        // that is a symlink is refused by the no-follow open.
        let retained = rs.retained_path(&target);
        let good = fs::read(&retained).unwrap();
        let mut damaged = good.clone();
        damaged[3] ^= 0x01;
        fs::write(&retained, &damaged).unwrap();
        assert!(matches!(rs.retained_bytes(&target), Err(Error::Corrupt(_))));
        fs::write(&retained, b"").unwrap();
        assert!(matches!(rs.retained_bytes(&target), Err(Error::Corrupt(_))));
        fs::write(&retained, vec![0x9du8; MAX_CONTENT as usize + 1]).unwrap();
        assert!(matches!(rs.retained_bytes(&target), Err(Error::Corrupt(_))));
        std::fs::remove_file(&retained).unwrap();
        std::os::unix::fs::symlink(root.join("staging"), &retained).unwrap();
        assert!(rs.retained_bytes(&target).is_err());
    }

    #[test]
    fn abort_is_explicit_reconciled_and_preserves_staged_bytes() {
        let (_parent, root) = temp_store();
        let rs = Reservations::open(&root).unwrap();
        let (target, bytes) = payload(4, 2);
        let s = rs.create(target, 4).unwrap();
        rs.stage(&s.id, 1, &bytes).unwrap();

        // A stale generation is refused and nothing changed.
        assert_eq!(
            rs.abort(&s.id, 0),
            Err(Error::GenerationMismatch {
                expected: 0,
                actual: 2
            })
        );
        assert!(root.join(STAGING_DIR).join(stage_file_name(&s.id)).exists());

        let released = rs.abort(&s.id, 2).unwrap();
        assert_eq!(released.state, State::Released);
        assert_eq!(released.generation, 3);
        // The staged bytes stay in place: only a sealed sweep reclaims
        // them, never the abort.
        assert!(root.join(STAGING_DIR).join(stage_file_name(&s.id)).exists());
        assert_eq!(
            fs::read(root.join(STAGING_DIR).join(stage_file_name(&s.id))).unwrap(),
            bytes
        );
        assert!(!rs.is_retained(&target));
        assert_eq!(
            rs.promote(&s.id, 3),
            Err(Error::WrongState {
                operation: "promote",
                wanted: "staged",
                actual: State::Released
            })
        );
        assert_eq!(
            rs.renew(&s.id, 3),
            Err(Error::WrongState {
                operation: "renew",
                wanted: "reserved or staged",
                actual: State::Released
            })
        );
        assert_eq!(
            rs.stage(&s.id, 3, &bytes),
            Err(Error::WrongState {
                operation: "stage",
                wanted: "reserved",
                actual: State::Released
            })
        );

        // Reconciliation: a replayed abort — with any generation, as after
        // a lost reply — answers the recorded released summary and changes
        // nothing.
        let replay = rs.abort(&s.id, 0).unwrap();
        assert!(same_outcome(&replay, &released), "{replay:?}");
        assert!(root.join(STAGING_DIR).join(stage_file_name(&s.id)).exists());

        // The aborted content id is free again for a new reservation, and
        // the old record stays in the ledger.
        let again = rs.create(target, 4).unwrap();
        assert_ne!(again.id, s.id);
        assert_eq!(again.seq, s.seq + 1);
        assert_eq!(again.generation, 1);
        assert!(record_contains(&root, &s.id, "state released\n"));
        assert!(record_contains(&root, &s.id, "generation 3\n"));
        assert!(record_contains(&root, &s.id, "released_unix_micros"));
        assert!(
            fs::read_to_string(record_path(&root, &s.id))
                .unwrap()
                .lines()
                .rev()
                .nth(1)
                .unwrap()
                .starts_with("released_unix_micros ")
        );

        // The abort time is durable: it survives a restart unchanged.
        drop(rs);
        let reopened = Reservations::open(&root).unwrap();
        assert!(same_outcome(&reopened.abort(&s.id, 0).unwrap(), &released));
        assert_eq!(reopened.get(&again.id).unwrap().state, State::Reserved);
    }

    #[test]
    fn abort_works_from_reserved_state_too() {
        let (_parent, root) = temp_store();
        let rs = Reservations::open(&root).unwrap();
        let (target, _bytes) = payload(4, 3);
        let s = rs.create(target, 4).unwrap();
        let released = rs.abort(&s.id, 1).unwrap();
        assert_eq!(released.state, State::Released);
        assert_eq!(released.generation, 2);
        assert_eq!(fs::read_dir(root.join(STAGING_DIR)).unwrap().count(), 0);
        assert!(same_outcome(&rs.abort(&s.id, 0).unwrap(), &released));
        assert_eq!(rs.create(target, 4).unwrap().seq, s.seq + 1);
    }

    #[test]
    fn open_refuses_non_managed_directories_without_touching_them() {
        let parent = tempfile::tempdir().unwrap();

        // An empty directory is not a managed store.
        let plain = parent.path().join("plain");
        fs::create_dir(&plain).unwrap();
        match Reservations::open(&plain) {
            Err(Error::NotManaged(_)) => {}
            Err(other) => panic!("expected NotManaged, got {other}"),
            Ok(_) => panic!("plain directory accepted as a managed store"),
        }
        assert!(!plain.join(RECORDS_DIR).exists());
        assert!(!plain.join(STAGING_DIR).exists());
        assert!(!plain.join(RETAINED_DIR).exists());

        // A legacy v1 vault layout is likewise refused, untouched.
        let legacy = parent.path().join("legacy");
        fs::create_dir(&legacy).unwrap();
        for name in ["lock", "blobs", "tmp", "staged", "committed", "published"] {
            fs::create_dir(legacy.join(name)).unwrap();
        }
        match Reservations::open(&legacy) {
            Err(Error::NotManaged(_)) => {}
            Err(other) => panic!("expected NotManaged, got {other}"),
            Ok(_) => panic!("legacy v1 vault accepted as a managed store"),
        }
        assert!(!legacy.join(RECORDS_DIR).exists());
        assert!(!legacy.join(STAGING_DIR).exists());
        assert!(!legacy.join(RETAINED_DIR).exists());
    }

    const HOUR: Duration = Duration::from_secs(60 * 60);
    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    /// Write one durable record file directly, exactly as the strict parser
    /// accepts it. `released_age` sets the wall-clock age of an explicit
    /// producer abort (a `Released` record must carry one); `None` keeps
    /// the record open or admitted.
    #[allow(clippy::too_many_arguments)]
    fn write_aged_record(
        root: &Path,
        target: &ContentId,
        seq: u64,
        length: u64,
        state: State,
        generation: u64,
        age: Duration,
        released_age: Option<Duration>,
    ) -> Id {
        let dir = ensure_child(root, RECORDS_DIR).unwrap();
        let created = now_unix_micros().saturating_sub(dur_micros(age));
        let released_unix = released_age
            .map(|a| now_unix_micros().saturating_sub(dur_micros(a)))
            .unwrap_or(0);
        let rec = Record {
            id: derive_id(target, seq),
            seq,
            target: *target,
            length,
            generation,
            state,
            lease_term_micros: dur_micros(HOUR),
            grace_term_micros: dur_micros(14 * DAY),
            created_unix_micros: created,
            admitted_unix_micros: if state == State::Admitted {
                created + dur_micros(DAY)
            } else {
                0
            },
            released_unix_micros: released_unix,
        };
        fs::write(
            dir.join(format!("{}{RECORD_SUFFIX}", hex::encode(rec.id))),
            encode_record(&rec),
        )
        .unwrap();
        sync_dir(&dir).unwrap();
        rec.id
    }

    /// Leave a real staging block, exactly as stage() publishes it.
    fn write_stage_block(root: &Path, id: &Id, bytes: &[u8]) -> PathBuf {
        let dir = ensure_child(root, STAGING_DIR).unwrap();
        let path = dir.join(stage_file_name(id));
        fs::write(&path, bytes).unwrap();
        sync_dir(&dir).unwrap();
        path
    }

    /// Write a permanently retained entry, exactly as admission publishes
    /// it (sharded by the leading hex pair).
    fn write_retained(root: &Path, target: &ContentId, bytes: &[u8]) -> PathBuf {
        let retained = ensure_child(root, RETAINED_DIR).unwrap();
        let hex_target = hex::encode(target);
        let shard = ensure_child(&retained, &hex_target[..2]).unwrap();
        let path = shard.join(&hex_target[2..]);
        fs::write(&path, bytes).unwrap();
        sync_dir(&shard).unwrap();
        path
    }

    fn staging_names(root: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(root.join(STAGING_DIR))
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn record_path(root: &Path, id: &Id) -> PathBuf {
        root.join(RECORDS_DIR)
            .join(format!("{}{RECORD_SUFFIX}", hex::encode(id)))
    }

    fn manifest_path(root: &Path, id: &Id) -> PathBuf {
        root.join(SWEEPS_DIR)
            .join(format!("{}{MANIFEST_SUFFIX}", hex::encode(id)))
    }

    fn receipt_path(root: &Path, id: &Id) -> PathBuf {
        root.join(SWEEPS_DIR)
            .join(format!("{}{RECEIPT_SUFFIX}", hex::encode(id)))
    }

    /// The required managed sweep slice, on a real managed store in a real
    /// temp directory: the sealed manifest reclaims exactly the explicitly
    /// producer-aborted staging blocks, unresolved reservations and every
    /// other byte survive, and the exact request/receipt pair replays
    /// across a restart.
    #[test]
    fn sweep_reclaims_only_explicitly_abandoned_staging() {
        let (_parent, root) = temp_store();
        let clock = Arc::new(ManualClock::new());
        let age = 15 * DAY;

        // Durable crafted history, exactly as the strict ledger parser
        // accepts it. A was explicitly aborted by its producer 15 days
        // ago (past the post-abort grace). B is an unresolved staged
        // reservation, equally ancient with a fully elapsed lease and
        // grace — it is preserved forever. C was admitted (permanent
        // history). D's content id has a retained entry, so even an
        // aborted record stays out of any seal. E was aborted only two
        // days ago (inside the post-abort grace).
        let (target_a, bytes_a) = payload(9, 0xa1);
        let (target_b, bytes_b) = payload(11, 0xb2);
        let (target_c, bytes_c) = payload(13, 0xc3);
        let (target_d, bytes_d) = payload(7, 0xd4);
        let (target_e, _bytes_e) = payload(5, 0xe5);
        let a = write_aged_record(&root, &target_a, 1, 9, State::Released, 2, age, Some(age));
        let b = write_aged_record(&root, &target_b, 2, 11, State::Staged, 1, age, None);
        let c = write_aged_record(&root, &target_c, 3, 13, State::Admitted, 3, age, None);
        let d = write_aged_record(&root, &target_d, 4, 7, State::Released, 2, age, Some(age));
        let e = write_aged_record(
            &root,
            &target_e,
            5,
            5,
            State::Released,
            2,
            age,
            Some(2 * DAY),
        );

        // A, B and D hold real staged blocks; C's content is permanently
        // retained, as is D's (the interrupted admission whose staging
        // name shares its inode with the permanent object).
        write_stage_block(&root, &a, &bytes_a);
        write_stage_block(&root, &b, &bytes_b);
        write_stage_block(&root, &d, &bytes_d);
        let c_blob = write_retained(&root, &target_c, &bytes_c);
        let d_blob = write_retained(&root, &target_d, &bytes_d);

        let first = Reservations::open_with_clock(&root, clock.clone()).unwrap();

        // Fresh live reservations through the API: young and actively
        // leased, so they must never appear in any seal.
        let (target_g, bytes_g) = payload(4, 0xf6);
        let g = first.create(target_g, 4).unwrap();
        let staged = first.stage(&g.id, g.generation, &bytes_g).unwrap();
        assert_eq!(staged.state, State::Staged);

        let snap = |id: &Id| fs::read(record_path(&root, id)).unwrap();
        let b_rec = snap(&b);
        let c_rec = snap(&c);
        let d_rec = snap(&d);
        let e_rec = snap(&e);
        let g_rec = snap(&g.id);
        let c_blob_before = fs::read(&c_blob).unwrap();
        let d_blob_before = fs::read(&d_blob).unwrap();

        // Seal: exactly the one explicitly abandoned reservation past its
        // post-abort grace and without a retained entry. The unresolved
        // ancient record (B), the admitted record (C), the aborted record
        // with a retained entry (D), the freshly aborted record (E) and
        // the live young reservation (G) are all excluded.
        let manifest = first.sweep_seal().unwrap();
        assert_eq!(manifest.entries.len(), 1, "{manifest:?}");
        assert_eq!(manifest.entries[0].id, a);
        assert_eq!(manifest.entries[0].generation, 2);
        assert_eq!(manifest.entries[0].state, State::Released);
        assert_eq!(manifest.entries[0].length, 9);
        // Exact seal retry: the same eligible set returns the same manifest.
        assert_eq!(first.sweep_seal().unwrap(), manifest);

        let request: Id = [7; 32];
        let receipt = first.sweep_reclaim(&manifest.manifest, &request).unwrap();
        assert_eq!(receipt.manifest, manifest.manifest);
        assert_eq!(receipt.request, request);
        assert_eq!(
            receipt.entries,
            vec![SweepReceiptEntry {
                id: a,
                target: target_a,
                length: 9,
                // The record was already terminal at its sealed
                // generation; no transition runs at reclaim time.
                generation: 2,
            }]
        );

        // Only the abandoned staging block was reclaimed; every other
        // block survives.
        let mut surviving = vec![
            stage_file_name(&b),
            stage_file_name(&d),
            stage_file_name(&g.id),
        ];
        surviving.sort();
        assert_eq!(staging_names(&root), surviving);
        assert_eq!(fs::read(&c_blob).unwrap(), c_blob_before);
        assert_eq!(fs::read(&d_blob).unwrap(), d_blob_before);
        // The unresolved, admitted, retained-held and recently aborted
        // records are byte-identical: reclaim runs no transition at all.
        assert_eq!(snap(&b), b_rec);
        assert_eq!(snap(&c), c_rec);
        assert_eq!(snap(&d), d_rec);
        assert_eq!(snap(&e), e_rec);
        assert_eq!(snap(&g.id), g_rec);
        // The abandoned record stays released at its abort generation.
        assert!(record_contains(&root, &a, "state released\n"));
        assert!(record_contains(&root, &a, "generation 2\n"));
        let a_rec = snap(&a);
        // The aborted content id is free; the unresolved one never was.
        assert_eq!(first.create(target_a, 9).unwrap().state, State::Reserved);
        assert_eq!(
            first.create(target_b, 11),
            Err(Error::TargetTaken(target_b))
        );

        drop(first); // process exit

        // Restart with a fresh monotonic clock: the durable terminal
        // state is visible and the exact receipt replays.
        let second = Reservations::open_with_clock(&root, Arc::new(ManualClock::new())).unwrap();
        let reopened = second.get(&a).unwrap();
        assert_eq!(reopened.state, State::Released);
        assert_eq!(reopened.generation, 2);

        let replay = second.sweep_reclaim(&manifest.manifest, &request).unwrap();
        assert_eq!(replay, receipt);
        // A different request on the finished manifest is refused and
        // changes nothing.
        assert_eq!(
            second.sweep_reclaim(&manifest.manifest, &[8u8; 32]),
            Err(Error::SweepConflict)
        );
        assert_eq!(staging_names(&root), surviving);
        assert_eq!(fs::read(&c_blob).unwrap(), c_blob_before);
        assert_eq!(snap(&a), a_rec);
        assert_eq!(snap(&b), b_rec);

        // Nothing is eligible anymore: the reclaimed record is named by
        // the receipt, the unresolved and freshly-aborted records are
        // preserved, and the live reservation is young.
        let again = second.sweep_seal().unwrap();
        assert!(again.entries.is_empty());
        assert_ne!(again.manifest, manifest.manifest);
        assert_eq!(fs::read(&d_blob).unwrap(), d_blob_before);
    }

    /// The core M01 rule: eligibility rests on the producer's explicit,
    /// durable abort, never on age or lease/grace expiry alone. An
    /// unresolved reservation observed abandoned for any length of time
    /// is never sealed; aborting it starts the post-abort grace, and only
    /// its full elapse makes the record eligible.
    #[test]
    fn unresolved_reservations_are_never_eligible_however_old() {
        let (_parent, root) = temp_store();
        let clock = Arc::new(ManualClock::new());
        let (t1, bytes1) = payload(6, 0x61);
        let (t2, bytes2) = payload(6, 0x62);

        // Two ancient records with fully elapsed leases and graces: one
        // still reserved (never staged), one staged with a real block.
        let r = write_aged_record(&root, &t1, 1, 6, State::Reserved, 1, 400 * DAY, None);
        let s = write_aged_record(&root, &t2, 2, 6, State::Staged, 1, 400 * DAY, None);
        let stage = write_stage_block(&root, &s, &bytes2);

        let rs = Reservations::open_with_clock(&root, clock.clone()).unwrap();
        // The monotonic clock runs far past lease and grace; wall-clock
        // age is over a year. Nothing may be sealed; the operator's
        // look-at-the-empty-set seal is resolved by an empty receipt.
        clock.advance(400 * DAY);
        let empty = rs.sweep_seal().unwrap();
        assert!(empty.entries.is_empty(), "{empty:?}");
        assert!(stage.exists());
        assert!(
            rs.sweep_reclaim(&empty.manifest, &[1u8; 32])
                .unwrap()
                .entries
                .is_empty()
        );

        // The producer explicitly aborts the staged reservation now. The
        // block stays; the post-abort grace starts on the wall clock, so
        // the eligible set is still empty.
        let released = rs.abort(&s, 1).unwrap();
        assert_eq!(released.state, State::Released);
        assert!(stage.exists());
        let still = rs.sweep_seal().unwrap();
        assert!(still.entries.is_empty(), "{still:?}");

        // Even the explicitly aborted record is untouchable until the
        // post-abort grace has fully elapsed. Aging the record's abort
        // time on disk (what the elapsing of real wall-clock time leaves
        // behind) makes it eligible, and only then. The ledger is
        // reopened after the rewrite, like a restarted process.
        let aged = write_aged_record(
            &root,
            &t2,
            2,
            6,
            State::Released,
            2,
            400 * DAY,
            Some(15 * DAY),
        );
        assert_eq!(aged, s);
        drop(rs);
        let rs = Reservations::open_with_clock(&root, clock.clone()).unwrap();

        let manifest = rs.sweep_seal().unwrap();
        assert_eq!(manifest.entries.len(), 1);
        assert_eq!(manifest.entries[0].id, s);
        assert_eq!(manifest.entries[0].state, State::Released);
        let receipt = rs.sweep_reclaim(&manifest.manifest, &[1u8; 32]).unwrap();
        assert_eq!(receipt.entries[0].id, s);
        assert!(!stage.exists());
        // The never-aborted reserved record is still preserved, forever.
        assert_eq!(rs.sweep_seal().unwrap().entries.len(), 0);
        assert!(record_contains(&root, &r, "state reserved\n"));
        assert_eq!(
            fs::read(rs.retained_path(&t1)).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        let _ = bytes1;
    }

    /// A sealed entry whose post-abort grace has not fully elapsed at
    /// reclaim time is refused early and changes nothing; the seal stays
    /// valid and executes once the durable grace has run out.
    #[test]
    fn reclaim_refuses_entries_before_the_post_abort_grace_elapses() {
        let (_parent, root) = temp_store();
        let (target, bytes) = payload(6, 0x71);
        // Explicitly aborted, but only an hour ago: far inside the grace.
        let id = write_aged_record(&root, &target, 1, 6, State::Released, 2, DAY, Some(HOUR));
        let stage = write_stage_block(&root, &id, &bytes);

        // Hand-craft a manifest binding the fresh abort (a seal would
        // exclude it; this exercises the reclaim-time revalidation).
        let entries = vec![SweepEntry {
            id,
            generation: 2,
            state: State::Released,
            length: 6,
        }];
        let sealed = SweepManifest {
            manifest: derive_manifest_id(&entries),
            sealed_unix_micros: now_unix_micros(),
            entries,
        };
        ensure_child(&root, SWEEPS_DIR).unwrap();
        fs::write(
            manifest_path(&root, &sealed.manifest),
            encode_manifest(&sealed),
        )
        .unwrap();

        let rs = Reservations::open(&root).unwrap();
        assert_eq!(
            rs.sweep_reclaim(&sealed.manifest, &[1u8; 32]),
            Err(Error::NotAbandoned { id })
        );
        // Nothing was reclaimed and the seal stays sealed.
        assert!(stage.exists());
        assert!(manifest_path(&root, &sealed.manifest).exists());
        assert_eq!(rs.get(&id).unwrap().state, State::Released);
        assert_eq!(rs.get(&id).unwrap().generation, 2);

        // Real wall-clock time elapses the grace: rewrite the record's
        // abort time to 15 days ago (byte-exact, same identity) and
        // reopen, and the same manifest now executes exactly as sealed.
        write_aged_record(
            &root,
            &target,
            1,
            6,
            State::Released,
            2,
            DAY,
            Some(15 * DAY),
        );
        drop(rs);
        let rs = Reservations::open(&root).unwrap();
        let receipt = rs.sweep_reclaim(&sealed.manifest, &[1u8; 32]).unwrap();
        assert_eq!(receipt.entries.len(), 1);
        assert_eq!(receipt.entries[0].generation, 2);
        assert!(!stage.exists());
        assert!(record_contains(&root, &id, "state released\n"));
    }

    /// Sealed entries are terminal, so nothing can move them — but any
    /// external deviation is fail-closed drift that retires the seal
    /// unexecuted, and a manifest naming a non-abandoned entry is not
    /// even parseable.
    #[test]
    fn drift_and_foreign_manifests_retire_without_work() {
        let (_parent, root) = temp_store();
        let (t1, bytes1) = payload(6, 0x81);
        let (t2, _) = payload(6, 0x82);
        let id1 = write_aged_record(&root, &t1, 1, 6, State::Released, 2, DAY, Some(15 * DAY));
        let stage1 = write_stage_block(&root, &id1, &bytes1);
        let id2 = write_aged_record(&root, &t2, 2, 6, State::Reserved, 1, DAY, None);

        let rs = Reservations::open_with_clock(&root, Arc::new(ManualClock::new())).unwrap();
        let entries = vec![SweepEntry {
            id: id1,
            generation: 2,
            state: State::Released,
            length: 6,
        }];
        let sealed = SweepManifest {
            manifest: derive_manifest_id(&entries),
            sealed_unix_micros: now_unix_micros(),
            entries,
        };
        ensure_child(&root, SWEEPS_DIR).unwrap();
        fs::write(
            manifest_path(&root, &sealed.manifest),
            encode_manifest(&sealed),
        )
        .unwrap();

        // Externally rewrite the record past its sealed generation (the
        // one change a released record cannot make by itself) and reopen.
        write_aged_record(&root, &t1, 1, 6, State::Released, 3, DAY, Some(15 * DAY));
        drop(rs);
        let rs = Reservations::open_with_clock(&root, Arc::new(ManualClock::new())).unwrap();
        assert_eq!(
            rs.sweep_reclaim(&sealed.manifest, &[9u8; 32]),
            Err(Error::SweepDrift {
                id: id1,
                why: "generation moved since the seal"
            })
        );
        assert_eq!(fs::read(&stage1).unwrap(), bytes1);
        assert!(!manifest_path(&root, &sealed.manifest).exists());
        assert!(!receipt_path(&root, &sealed.manifest).exists());

        // A manifest entry naming a non-aborted reservation is refused at
        // parse time, so such a manifest can neither seal nor reclaim.
        let foreign = vec![SweepEntry {
            id: id2,
            generation: 1,
            state: State::Reserved,
            length: 6,
        }];
        let bad = SweepManifest {
            manifest: derive_manifest_id(&foreign),
            sealed_unix_micros: now_unix_micros(),
            entries: foreign,
        };
        fs::write(manifest_path(&root, &bad.manifest), encode_manifest(&bad)).unwrap();
        assert!(matches!(
            rs.sweep_reclaim(&bad.manifest, &[9u8; 32]),
            Err(Error::Corrupt(_))
        ));
        assert_eq!(rs.get(&id2).unwrap().state, State::Reserved);
    }

    #[test]
    fn sweep_receipts_replay_exactly_and_conflicts_change_nothing() {
        let (_parent, root) = temp_store();
        let (t1, _) = payload(6, 0x31);
        let (t2, _) = payload(6, 0x32);
        let id1 = write_aged_record(&root, &t1, 1, 6, State::Released, 2, DAY, Some(15 * DAY));
        let id2 = write_aged_record(&root, &t2, 2, 6, State::Released, 4, DAY, Some(15 * DAY));

        let rs = Reservations::open_with_clock(&root, Arc::new(ManualClock::new())).unwrap();
        let m1 = rs.sweep_seal().unwrap();
        assert_eq!(m1.entries.len(), 2);
        assert!(m1.entries.contains(&SweepEntry {
            id: id1,
            generation: 2,
            state: State::Released,
            length: 6,
        }));
        assert!(m1.entries.contains(&SweepEntry {
            id: id2,
            generation: 4,
            state: State::Released,
            length: 6,
        }));

        let r1 = rs.sweep_reclaim(&m1.manifest, &[1u8; 32]).unwrap();
        // Exact same-request replay, within the same process.
        assert_eq!(rs.sweep_reclaim(&m1.manifest, &[1u8; 32]).unwrap(), r1);
        // A different request on a finished manifest is a conflict.
        assert_eq!(
            rs.sweep_reclaim(&m1.manifest, &[2u8; 32]),
            Err(Error::SweepConflict)
        );
        // An unknown manifest id is refused.
        assert_eq!(
            rs.sweep_reclaim(&[0xffu8; 32], &[3u8; 32]),
            Err(Error::UnknownSweep)
        );
        drop(rs);

        // A new abandoned reservation plus a restart: the finished seal
        // does not block a fresh one, and the old receipt still replays
        // exactly.
        let (t3, _) = payload(6, 0x33);
        let id3 = write_aged_record(&root, &t3, 3, 6, State::Released, 2, DAY, Some(15 * DAY));
        let rs2 = Reservations::open_with_clock(&root, Arc::new(ManualClock::new())).unwrap();
        let m2 = rs2.sweep_seal().unwrap();
        assert_eq!(m2.entries.len(), 1);
        assert_eq!(m2.entries[0].id, id3);
        assert_ne!(m2.manifest, m1.manifest);
        let r2 = rs2.sweep_reclaim(&m2.manifest, &[4u8; 32]).unwrap();
        assert_eq!(
            r2.entries,
            vec![SweepReceiptEntry {
                id: id3,
                target: t3,
                length: 6,
                generation: 2,
            }]
        );
        assert_eq!(rs2.sweep_reclaim(&m1.manifest, &[1u8; 32]).unwrap(), r1);
    }

    #[test]
    fn sweep_reclaim_resumes_after_a_crash_before_the_receipt() {
        let (_parent, root) = temp_store();
        let (t1, bytes1) = payload(6, 0x51);
        let (t2, bytes2) = payload(6, 0x52);
        let id1 = write_aged_record(&root, &t1, 1, 6, State::Released, 2, DAY, Some(15 * DAY));
        let id2 = write_aged_record(&root, &t2, 2, 6, State::Released, 2, DAY, Some(15 * DAY));
        let stage1 = write_stage_block(&root, &id1, &bytes1);
        let stage2 = write_stage_block(&root, &id2, &bytes2);

        let rs = Reservations::open(&root).unwrap();
        let manifest = rs.sweep_seal().unwrap();
        let receipt = rs.sweep_reclaim(&manifest.manifest, &[1u8; 32]).unwrap();
        assert!(!stage1.exists() && !stage2.exists());

        // Reproduce the exact on-disk state a crash in the receipt window
        // leaves: both unlinks committed, no receipt.
        fs::remove_file(receipt_path(&root, &manifest.manifest)).unwrap();
        drop(rs);

        // Restart: the replayed request completes the interrupted reclaim.
        // No transition runs and no clock matters; the unlinks are
        // idempotent and the receipt commits exactly once.
        let rs2 = Reservations::open(&root).unwrap();
        let resumed = rs2.sweep_reclaim(&manifest.manifest, &[1u8; 32]).unwrap();
        assert_eq!(resumed.manifest, manifest.manifest);
        assert_eq!(resumed.request, receipt.request);
        assert_eq!(resumed.entries, receipt.entries);
        assert!(!stage1.exists() && !stage2.exists());

        // The committed receipt is exact and stable from here on.
        assert_eq!(
            rs2.sweep_reclaim(&manifest.manifest, &[1u8; 32]).unwrap(),
            resumed
        );
        assert_eq!(
            rs2.sweep_reclaim(&manifest.manifest, &[2u8; 32]),
            Err(Error::SweepConflict)
        );
    }

    #[test]
    fn sweep_refuses_expired_seals_and_re_seals_fresh() {
        let (_parent, root) = temp_store();
        let (target, _) = payload(6, 0x41);
        let id = write_aged_record(
            &root,
            &target,
            1,
            6,
            State::Released,
            2,
            DAY,
            Some(15 * DAY),
        );

        let rs = Reservations::open(&root).unwrap();
        let manifest = rs.sweep_seal().unwrap();

        // Rewrite the sealed manifest with a wall-clock seal time past
        // SEAL_LIFETIME (what 28 days of neglect leave on disk).
        let mut expired = manifest.clone();
        expired.sealed_unix_micros =
            now_unix_micros().saturating_sub(dur_micros(SEAL_LIFETIME) + 1);
        fs::write(
            manifest_path(&root, &manifest.manifest),
            encode_manifest(&expired),
        )
        .unwrap();

        assert_eq!(
            rs.sweep_reclaim(&manifest.manifest, &[1u8; 32]),
            Err(Error::SweepExpired)
        );
        // Retired unexecuted: re-sealing the same still-eligible set works
        // and executes. The id binds the entries, not the seal time, so
        // the fresh seal carries the same content address under a fresh
        // wall-clock seal time. No receipt can collide with it: a
        // reclaimed entry is named by its receipt and never re-seals.
        assert!(!manifest_path(&root, &manifest.manifest).exists());
        let fresh = rs.sweep_seal().unwrap();
        assert_eq!(fresh.entries, manifest.entries);
        assert_eq!(fresh.manifest, manifest.manifest);
        assert!(fresh.sealed_unix_micros >= manifest.sealed_unix_micros);
        let receipt = rs.sweep_reclaim(&fresh.manifest, &[1u8; 32]).unwrap();
        assert_eq!(receipt.entries.len(), 1);
        assert!(record_contains(&root, &id, "state released\n"));

        // The reclaimed record is named by the receipt: a third seal of
        // the same set is empty, not a resurrection of the old manifest.
        let third = rs.sweep_seal().unwrap();
        assert!(third.entries.is_empty());
        assert_ne!(third.manifest, manifest.manifest);
    }

    /// The reservation record grammar is strict about the explicit-abort
    /// invariant: a released record carries an abort wall clock, and no
    /// other state does. Hand-torn records fail closed at open.
    #[test]
    fn released_records_must_carry_their_abort_time() {
        let (_parent, root) = temp_store();
        let (t1, _) = payload(6, 0x91);
        let (t2, _) = payload(6, 0x92);
        // A released record without an abort time is refused.
        write_aged_record(&root, &t1, 1, 6, State::Released, 2, DAY, None);
        let err = match Reservations::open(&root) {
            Ok(_) => panic!("released record without abort time was accepted"),
            Err(e) => format!("{e:#}"),
        };
        assert!(err.contains("abort time"), "{err}");
        // And a non-released record carrying one is refused too.
        let (_parent, root2) = temp_store();
        write_aged_record(&root2, &t2, 1, 6, State::Reserved, 1, DAY, Some(DAY));
        let err = match Reservations::open(&root2) {
            Ok(_) => panic!("reserved record with abort time was accepted"),
            Err(e) => format!("{e:#}"),
        };
        assert!(err.contains("abort time"), "{err}");
    }

    #[test]
    fn reservations_open_propagates_readdir_io_error() {
        let (_parent, root) = temp_store();
        let clock: Arc<dyn Clock> = Arc::new(SystemClock {
            origin: std::time::Instant::now(),
        });
        let err = Reservations::open_with_entries(
            root,
            clock,
            vec![Err(io::Error::new(
                io::ErrorKind::Other,
                "injected readdir failure",
            ))],
        )
        .err()
        .expect("readdir error must fail Reservations open closed");
        assert_eq!(err, Error::Io(io::ErrorKind::Other));
    }
}
