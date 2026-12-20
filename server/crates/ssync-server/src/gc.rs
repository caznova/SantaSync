//! Opt-in GC plan/estimate under `/v2/gc`. This namespace deliberately reports a
//! reproducible **estimate**, not a delete list. For every current v1 vault the
//! report is `sweepable:false` with reason `legacy_v1`, and no code path here
//! removes a published blob. A plan captures a validated snapshot (head, header
//! ETag, store incarnation, policy revision, mutation epoch) *coherently* —
//! under the epoch discipline, so a concurrent commit invalidates the snapshot
//! before a plan can exist — accepts an uploaded **retained union** of opaque
//! IDs, seals it, and reports candidates = snapshot inventory minus the union.
//! Candidates are *not proven unreferenced*.
//!
//! Every durable mutation (log append, blob publish/repair/damage mark, vault
//! replacement, checkpoint publish) bumps the mutation epoch **at the commit
//! point**, so plan invalidation follows actual commits, not HTTP outcomes.
//!
//! Sweep is gated on: an explicit managed-store opt-in (never a v1 directory —
//! the server rejects that configuration at startup), exact reviewed seal,
//! unchanged incarnation/head/header/epoch, a complete still-ready manifest,
//! and an elapsed monotonic grace of at least `GRACE` after the seal. **Active
//! upload protection**: a non-empty set of in-flight mutation bodies invalidates
//! the epoch so no ready plan can sweep. Sweep is a single durable sidecar
//! transaction that writes a receipt and changes visibility for the fixed
//! manifest; it never unlinks or truncates blobs.
//!
//! **In-flight writer bracket (storage gate M04).** The epoch alone cannot
//! fence the blob namespace: `install` bumps it *before* the namespace effect,
//! so a capture taken after the bump and a seal revalidated after the effect
//! can both observe an unchanged epoch while the inventory moved between them.
//! Every blob publish and damage-mark turn therefore holds a real in-flight
//! writer bracket (`Writers`): entered before the turn's epoch bump and
//! released only after its last observable effect. Plan capture and seal
//! revalidation decide on a coherent read — epoch first, then the bracket —
//! so a writer whose epoch bump is already visible is also visible in the
//! bracket (or has fully settled before the capture), and no plan can be
//! captured or frozen over a store with a pending mutation. A monotone
//! completed-turn counter captured into each plan at creation is the
//! deterministic pending-change barrier at freeze and sweep: any writer turn
//! that completed during collection refuses the seal even without epoch
//! motion. Journal-side mutations need no bracket: they run on the one
//! serialized storage worker, where a snapshot turn can never overlap a
//! mutation turn.
//!
//! **Aggregate inventory budget (storage gate M05).** The blocking seal
//! build outlives a cancelled HTTP handler, and preflights deliberately
//! overlap (exact retries replay; lost acknowledgements rebuild), so one
//! per-plan scratch cap does not bound the *sum* across builds. Every build
//! is therefore admitted against a shared aggregate budget before any
//! blocking work: one worker slot plus worst-case reservations for its
//! scratch (the plan's whole cap), its structural descriptor bound and its
//! enumeration RAM — all-or-nothing, typed (`busy`/`insufficient_storage`),
//! held by a lease that moves into the blocking closure so the work is
//! never unaccounted and releases exactly once at completion. At most one
//! build per plan is live: a racing duplicate (the lost-ack retry) is
//! retriable-busy instead of a second enumeration racing the first build's
//! scratch directory. See [`crate::gc_budget`].
//!
//! The canonical prefix digest through the head is deliberately **not**
//! captured here: computing it requires the roadmap's canonical-frame digest
//! (audit 3 MUST 4), which no server code path implements yet. A plan without
//! a captured prefix can never certify managed coverage; `prefix` therefore
//! gates sweep in the disposable managed model and is only injectable by tests.

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{self, Read as _, Write as _},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, bail};

use crate::directory::sync_dir;
use crate::gc_budget::{
    BudgetFault, BuildLease, FD_PER_BUILD, InventoryBudget, InventoryLimits, Reservation,
};
use crate::gc_inventory::{DEFAULT_MEM_RECORDS, InventorySource, STREAM_BUF};

pub(crate) type Id = [u8; 32];

/// Default monotonic grace after a complete verified seal. The storage
/// roadmap proposes a seven-day minimum while `storage2-contract.md`
/// requires at least 14 days; the stricter contract wins. Expiry must remain
/// strictly beyond the grace window so a plan is eligible before it expires
/// — the window is never made to "work" by weakening expiry.
pub(crate) const GRACE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// Sealed plans expire 14 days after the grace window ends.
const SEAL_EXPIRY: Duration = Duration::from_secs(28 * 24 * 60 * 60);
const COLLECT_EXPIRY: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_MARK_IDS: usize = 4096;
const MAX_PAGE_BYTES: usize = MAX_MARK_IDS * 32;
/// Marks and manifest scratch per plan (roadmap: <= 1 GiB per plan including
/// inventory and manifest; exceeded caps yield refused work, not truncation).
const MAX_PLAN_SCRATCH: u64 = 1024 * 1024 * 1024;
/// Upper bound on mark pages per plan (2 MiB of in-memory page digests).
const MAX_PAGES: u64 = 65_536;
/// Tracked plans per process. Terminal plans are evicted past a keep horizon
/// or eagerly when the bound would otherwise refuse a new plan.
const MAX_PLANS: usize = 8;
/// Aggregate seal builds allowed at once across all plans (storage gate M05).
/// Each admitted build additionally reserves its plan's whole scratch cap and
/// its structural descriptor and RAM bounds against the shared budget, so the
/// aggregate scratch/FD/RAM footprint of inventory work is bounded even when
/// operators seal different plans concurrently. Excess seals are refused
/// retriable-busy, not queued.
const MAX_CONCURRENT_BUILDS: usize = 2;
/// Terminal (expired/done) reports and receipts stay queryable this long
/// past their expiry, then are evicted along with their sidecars.
const EVICT_KEEP: Duration = Duration::from_secs(24 * 60 * 60);
/// Orphan plan directories pruned at most per startup.
const ORPHAN_PRUNE_MAX: usize = 4096;

/// Revision of the GC policy (grace/expiry windows, coherence rules) captured
/// into every plan snapshot and its strong status ETag. Bump when the policy
/// changes so old plans cannot retain a stale authorization.
const POLICY_REVISION: u64 = 1;

#[derive(Debug)]
pub(crate) enum GcFault {
    /// GC routes disabled entirely.
    Disabled,
    /// Malformed request value (never request data in the message).
    InvalidFormat(&'static str),
    UnknownPlan,
    Busy,
    RequestConflict,
    PageConflict,
    /// The declared seal does not match the plan's frozen state or totals.
    Incomplete,
    /// A conflicting seal was attempted on an already frozen plan.
    SealConflict,
    Expired,
    /// Plan snapshot is no longer coherent with the vault (epoch or head).
    Stale,
    /// If-Match CAS did not match the current status representation.
    StaleCas,
    /// The declared head no longer matches the vault (409 with head).
    HeadMismatch(#[allow(dead_code)] u64),
    SweepDisabled,
    UnsafeCoverage,
    GracePending,
    /// A bounded scratch quota would be exceeded; constructed by the
    /// durable sidecar bounds in the bounded-manifest change.
    #[allow(dead_code)]
    Quota,
    /// Snapshot moved between the HTTP read and the locked decision; the
    /// handler re-reads the vault to report the precise condition.
    SnapshotStale,
    /// Inventory found a non-canonical, damaged or unsafe namespace entry.
    InventoryUnsafe,
    /// Internal invariant failure (never request data).
    Internal(&'static str),
}

impl std::fmt::Display for GcFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let msg = match self {
            Self::Disabled => "gc disabled",
            Self::InvalidFormat(m) => m,
            Self::UnknownPlan => "unknown plan",
            Self::Busy => "busy",
            Self::RequestConflict => "request_conflict",
            Self::PageConflict => "page_conflict",
            Self::Incomplete => "incomplete",
            Self::SealConflict => "seal_conflict",
            Self::Expired => "expired",
            Self::Stale => "stale",
            Self::StaleCas => "stale_cas",
            Self::HeadMismatch(_) => "head_mismatch",
            Self::SweepDisabled => "sweep_disabled",
            Self::UnsafeCoverage => "unsafe_coverage",
            Self::GracePending => "grace_pending",
            Self::Quota => "quota exceeded",
            Self::SnapshotStale => "snapshot_stale",
            Self::InventoryUnsafe => "inventory_unsafe",
            Self::Internal(m) => m,
        };
        f.write_str(msg)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Coverage {
    CurrentOnly,
    HistoryAndReservations,
}

impl Coverage {
    pub(crate) fn parse(s: &str) -> anyhow::Result<Self> {
        match s {
            "current-only" => Ok(Self::CurrentOnly),
            "history-and-reservations" => Ok(Self::HistoryAndReservations),
            _ => bail!("unknown coverage"),
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::CurrentOnly => "current-only",
            Self::HistoryAndReservations => "history-and-reservations",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    Collecting,
    Ready,
    Stale,
    Expired,
    Done,
}

impl State {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Collecting => "collecting",
            Self::Ready => "report",
            Self::Stale => "stale",
            Self::Expired => "expired",
            Self::Done => "done",
        }
    }
    fn open(self) -> bool {
        matches!(self, Self::Collecting | Self::Ready)
    }
}

pub(crate) struct CreatePlan {
    pub(crate) request_id: String,
    pub(crate) head: u64,
    pub(crate) vault_etag: String,
    pub(crate) coverage: Coverage,
}

/// The checked vault conditions, read directly from committed state and
/// captured into a plan atomically with the current mutation epoch. A plan is
/// only created while the epoch still matches, so an intervening commit
/// invalidates the snapshot before the plan can exist.
#[derive(Debug, Clone)]
pub(crate) struct CheckedSnapshot {
    pub(crate) head: u64,
    pub(crate) vault_etag: String,
    pub(crate) epoch: u64,
    pub(crate) prefix: Option<[u8; 32]>,
}

#[derive(Debug)]
pub(crate) enum CreateOutcome {
    Created(PlanStatus),
    Reused(PlanStatus),
}

/// Result of the locked seal preflight.
#[derive(Debug)]
pub(crate) enum SealStage {
    /// Exact seal retry on a frozen plan: return the stored representation.
    Replayed(PlanStatus, String),
    /// Proceed to the blocking inventory scan and merge, then commit.
    Ready(SealIntent),
}

/// Everything the seal pipeline needs after the locked preflight, so the
/// blocking inventory work can run without holding the plan lock.
#[derive(Clone, Debug)]
pub(crate) struct SealIntent {
    pub(crate) plan: String,
    pub(crate) pages: u64,
    pub(crate) ids: u64,
    pub(crate) mark_digest: [u8; 32],
    /// Durable page bytes already recorded; counts against the scratch cap.
    pub(crate) page_bytes: u64,
}

/// The durable manifest produced by the blocking seal stage, committed by
/// `commit_seal` under the plan lock.
#[derive(Debug)]
pub(crate) struct SealBuild {
    pub(crate) tmp: PathBuf,
    pub(crate) candidate_ids: u64,
    pub(crate) candidate_bytes: u64,
    pub(crate) manifest_digest: [u8; 32],
}

impl Drop for SealBuild {
    fn drop(&mut self) {
        // A cancelled handler or failed postflight must not strand scratch.
        let _ = fs::remove_file(&self.tmp);
    }
}

struct Plan {
    id: [u8; 16],
    request_id: String,
    body_fingerprint: [u8; 32],
    head: u64,
    vault_etag: String,
    coverage: Coverage,
    epoch: u64,
    /// Completed writer-turn barrier captured at creation. A freeze or sweep
    /// requires it unchanged: any publish/damage turn that completed after
    /// capture refuses the plan, deterministically, even if every other
    /// observed value still matches.
    turns: u64,
    incarnation: String,
    state: State,
    /// Checked mark totals; the union itself lives in durable page sidecars.
    ids: u64,
    page_bytes: u64,
    /// BLAKE3 over each recorded page's IDs, for exact-retry detection.
    page_digests: Vec<[u8; 32]>,
    /// Lexicographically greatest recorded ID, for cross-page ordering.
    last_id: Option<Id>,
    marks_pages: u64,
    sealed: Option<Sealed>,
    seal_time: Option<Instant>,
    not_before_wall: Option<u64>,
    expires_at: Option<u64>,
    sweep_request_id: Option<String>,
    /// The original CAS of a committed sweep, required for receipt replay.
    sweep_etag: Option<String>,
    /// Canonical prefix through the plan head.
    prefix: Option<[u8; 32]>,
    reclaimed: Option<(u64, u64)>,
}

struct Sealed {
    candidate_ids: u64,
    candidate_bytes: u64,
    manifest_digest: [u8; 32],
    marked_ids: u64,
    /// Digest the operator declared over the retained-union mark stream.
    mark_digest: [u8; 32],
}

#[derive(Debug, Clone)]
pub(crate) struct PlanStatus {
    pub(crate) plan: String,
    pub(crate) state: State,
    pub(crate) head: u64,
    pub(crate) epoch: u64,
    pub(crate) marked_ids: u64,
    pub(crate) candidate_ids: u64,
    pub(crate) candidate_bytes: u64,
    pub(crate) sweepable: bool,
    pub(crate) reason: String,
    pub(crate) not_before: Option<u64>,
    pub(crate) expires_at: Option<u64>,
    pub(crate) manifest_digest: Option<String>,
    pub(crate) reclaimed: Option<(u64, u64)>,
}

pub(crate) enum PhysicalSweepStage {
    Replay(SweepReceipt),
    Execute(PathBuf),
}

pub(crate) struct CandidatePage {
    pub(crate) items: Vec<(Id, u64)>,
    pub(crate) next: Option<Id>,
}

#[derive(Debug)]
pub(crate) struct SweepReceipt {
    pub(crate) status: PlanStatus,
    pub(crate) etag: String,
}

/// Process mutation epoch: every new/resumed upload, duplicate PUT/repair,
/// damage mark, log append, vault replacement or checkpoint publish bumps it
/// in commit order, invalidating any open plan before it can commit. The
/// bump is ordered at or before the first observable effect of its mutation
/// (inside the serialized publication turn where one exists), so any
/// observer that can see the mutation also sees the bumped epoch — a plan
/// can never freeze over a store that already moved. One instance is shared
/// by the journal worker, the blob store and this engine; separate epochs
/// would invalidate nothing. Blob publish/damage turns additionally hold the
/// in-flight [`Writers`] bracket (entered before the bump, released after the
/// last effect), because those turns run outside the serialized worker: the
/// epoch alone cannot distinguish a settled commit from one still mid-flight
/// between its bump and its namespace effect.
#[derive(Default)]
pub(crate) struct Epoch(AtomicU64);
impl Epoch {
    pub(crate) fn bump(&self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
    pub(crate) fn get(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
}

/// Count of in-flight mutation bodies (uploads being staged or published).
/// A ready plan must not sweep while any unprotected body is active; the
/// count is tracked at admission, not behind the publication mutex.
#[derive(Default)]
pub(crate) struct ActiveUploads(AtomicUsize);

pub(crate) struct ActiveUploadGuard<'a>(&'a AtomicUsize);

pub(crate) struct OwnedActiveUploadGuard(std::sync::Arc<ActiveUploads>);
impl Drop for OwnedActiveUploadGuard {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Real in-flight writer bracket across blob publish/damage mutation turns
/// (storage gate M04). Every turn that mutates the blob namespace enters the
/// bracket *before* its epoch bump and releases it only *after* the last
/// observable effect, so the bracket spans exactly the window in which the
/// store has conceptually moved but the namespace may not show it yet:
///
/// ```text
/// enter -> epoch bump -> namespace/index effect -> release (+1 turn)
/// ```
///
/// A GC decision that reads the epoch and *then* the bracket can therefore
/// trust both observations: a writer whose epoch bump it saw either still
/// holds the bracket (observed, refused) or released it before the decision
/// (its effects are settled and its turn is counted). Reading the bracket
/// before the epoch would be the unsafe order — a writer between enter and
/// bump would be invisible to an epoch-only read that followed. The bracket
/// is a counter, not a lock: nested turns (an install repairing a pending
/// damage mark) simply hold two slots. Completed turns are counted by the
/// released guard, first incrementing the turn barrier and only then
/// decrementing the live count, so an observer that reads a settled bracket
/// (after the epoch) and then the barrier sees the completed turn.
///
/// One instance is shared by the blob store (which enters it) and the GC
/// engine (which refuses capture/freeze/sweep on it); separate brackets
/// would fence nothing. Journal-side mutations (log append, vault
/// replacement, checkpoint publish) do not enter it: they execute on the one
/// serialized storage worker, where a GC snapshot turn can never overlap a
/// mutation turn, and their epoch bumps are already commit-ordered.
#[derive(Default)]
pub(crate) struct Writers {
    /// Turns currently between enter and release.
    live: AtomicUsize,
    /// Turns fully completed (all effects observable). Monotone barrier.
    turns: AtomicU64,
}

/// Held for the whole mutation turn. Dropping it completes the turn: the
/// turn barrier moves before the live count does, so a bracket observation
/// followed by a barrier read never misses a settled turn.
pub(crate) struct WriterGuard<'a>(&'a Writers);

impl Writers {
    /// Enter a mutation turn. The guard must be held until the turn's last
    /// observable effect is durable/visible.
    pub(crate) fn enter(&self) -> WriterGuard<'_> {
        self.live.fetch_add(1, Ordering::AcqRel);
        WriterGuard(self)
    }

    /// Turns currently in flight (entered but not yet released).
    pub(crate) fn in_flight(&self) -> u32 {
        self.live.load(Ordering::Acquire).min(u32::MAX as usize) as u32
    }

    /// Completed turns since process start. Read AFTER the live bracket (and
    /// after the epoch) so the read order matches the release order.
    pub(crate) fn turns(&self) -> u64 {
        self.turns.load(Ordering::Acquire)
    }
}

impl Drop for WriterGuard<'_> {
    fn drop(&mut self) {
        self.0.turns.fetch_add(1, Ordering::AcqRel);
        self.0.live.fetch_sub(1, Ordering::AcqRel);
    }
}

impl ActiveUploads {
    pub(crate) fn enter_owned(self: &std::sync::Arc<Self>) -> OwnedActiveUploadGuard {
        self.0.fetch_add(1, Ordering::AcqRel);
        OwnedActiveUploadGuard(self.clone())
    }
    pub(crate) fn enter(&self) -> ActiveUploadGuard<'_> {
        self.0.fetch_add(1, Ordering::AcqRel);
        ActiveUploadGuard(&self.0)
    }
    pub(crate) fn get(&self) -> u32 {
        self.0.load(Ordering::Acquire).min(u32::MAX as usize) as u32
    }
}

impl Drop for ActiveUploadGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) struct Gc {
    enabled: bool,
    sweep_enabled: bool,
    managed: bool,
    grace: Duration,
    grace_override: Mutex<Option<Duration>>,
    epoch: Arc<Epoch>,
    /// In-flight blob publish/damage writer bracket, shared with the blob
    /// store: capture/freeze/sweep refuse while a turn is in flight, and the
    /// completed-turn barrier captured per plan refuses a freeze over any
    /// pending change that completed during collection.
    writers: Arc<Writers>,
    plans: Mutex<BTreeMap<[u8; 16], Plan>>,
    /// Durable sidecar root outside `blobs/`, created only when GC is on.
    root: Option<PathBuf>,
    /// Per-plan scratch cap, shrinkable by tests.
    scratch_cap: u64,
    /// Seal inventory enumeration chunk bound (records), shrinkable by tests.
    mem_records: usize,
    /// Shared aggregate budget across all live seal builds (M05): worker
    /// slots, scratch, descriptors and enumeration RAM, reserved before any
    /// blocking build and held by its closure past HTTP cancellation.
    inventory: Arc<InventoryBudget>,
    /// Plans with one live build. The blocking stage outlives a cancelled
    /// handler, so the slot releases from the build lease, not the request.
    building: Arc<Mutex<HashSet<[u8; 16]>>>,
    /// Unique store incarnation, generated at construction and never reused.
    incarnation: String,
}

impl Gc {
    /// Open the GC engine. `enabled` exposes the plan/estimate routes and
    /// requires a sidecar root; plans are never restored from it, and orphan
    /// sidecars from a previous incarnation are pruned at startup — a restart
    /// invalidates every plan, so no executable plan can ever be restored.
    /// `sweep_enabled` is required for the sweep transition and is meaningless
    /// without `managed`. A current v1 directory sets `managed=false`, so it
    /// is never sweepable; the server additionally refuses to start with
    /// managed/sweep flags (audit 3 MUST 1). The managed pair exists for the
    /// disposable in-memory model exercised by unit tests only.
    pub(crate) fn open(
        enabled: bool,
        sweep_enabled: bool,
        managed: bool,
        epoch: Arc<Epoch>,
        writers: Arc<Writers>,
        root: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        let root = match (enabled, root) {
            (true, Some(root)) => {
                std::fs::create_dir_all(&root).context("cannot create gc sidecar root")?;
                sync_dir(&root)?;
                prune_orphans(&root)?;
                Some(root)
            }
            (true, None) => anyhow::bail!("gc enabled without a sidecar root"),
            (false, _) => None,
        };
        Ok(Self {
            enabled,
            sweep_enabled,
            managed,
            grace: GRACE,
            grace_override: Mutex::new(None),
            epoch,
            writers,
            plans: Mutex::new(BTreeMap::new()),
            root,
            scratch_cap: MAX_PLAN_SCRATCH,
            mem_records: DEFAULT_MEM_RECORDS,
            inventory: Arc::new(InventoryBudget::new(InventoryLimits {
                workers: MAX_CONCURRENT_BUILDS,
                // Each build reserves its plan's whole scratch cap, the
                // bound its own spills and manifest already respect.
                scratch_bytes: MAX_CONCURRENT_BUILDS as u64 * MAX_PLAN_SCRATCH,
                fds: MAX_CONCURRENT_BUILDS * FD_PER_BUILD,
                mem_bytes: MAX_CONCURRENT_BUILDS as u64
                    * inventory_mem_per_build(DEFAULT_MEM_RECORDS),
            })),
            building: Arc::new(Mutex::new(HashSet::new())),
            incarnation: format!("{}-{}", std::process::id(), random_hex()),
        })
    }

    fn plan_dir(&self, id: &[u8; 16]) -> Result<PathBuf, GcFault> {
        self.root
            .as_ref()
            .map(|r| r.join(hex::encode(id)))
            .ok_or(GcFault::Internal("gc disabled while plans exist"))
    }

    /// Resolves the durable sidecar directory for a plan about to be sealed.
    pub(crate) fn seal_plan_dir(&self, plan_hex: &str) -> Result<PathBuf, GcFault> {
        let key = parse_plan_id(plan_hex)?;
        let plans = self.plans.lock().unwrap();
        let plan = plans.get(&key).ok_or(GcFault::UnknownPlan)?;
        if plan.state != State::Collecting {
            return Err(GcFault::SealConflict);
        }
        self.plan_dir(&key)
    }

    /// Per-plan scratch cap (shrinkable by tests).
    pub(crate) fn scratch_cap(&self) -> u64 {
        self.scratch_cap
    }

    /// Seal inventory enumeration chunk bound in records (shrinkable by tests).
    pub(crate) fn mem_records(&self) -> usize {
        self.mem_records
    }

    /// Aggregate budget admission for one seal build (storage gate M05).
    ///
    /// Acquired by the HTTP seal handler after the preflight and before any
    /// blocking work. Grants one worker slot plus worst-case reservations for
    /// the build's scratch (the plan's whole cap — the bound `build_seal`
    /// already enforces on its runs and manifest), descriptors
    /// ([`FD_PER_BUILD`]) and enumeration RAM ([`inventory_mem_per_build`]),
    /// and claims the plan's one live-build slot. Refusals are typed and
    /// touch nothing: `Busy` while this plan already has a live build or all
    /// worker slots are taken, `Quota` when the aggregate caps leave not
    /// enough headroom for the reservation.
    ///
    /// The returned lease MUST move into the blocking closure, so the
    /// reservation outlives a cancelled HTTP handler and releases exactly
    /// once when the closure completes or is dropped by an abort.
    pub(crate) fn begin_inventory_build(&self, plan_hex: &str) -> Result<BuildLease, GcFault> {
        let key = parse_plan_id(plan_hex)?;
        {
            let mut building = self.building.lock().unwrap();
            if !building.insert(key) {
                // One live build per plan: a racing duplicate (lost-ack
                // retry while the first build runs) is retriable-busy, not a
                // second concurrent enumeration of the same scratch dir.
                return Err(GcFault::Busy);
            }
        }
        let want = Reservation {
            workers: 1,
            scratch: self.scratch_cap,
            fds: FD_PER_BUILD,
            mem: inventory_mem_per_build(self.mem_records),
        };
        match self.inventory.try_begin(&want) {
            Ok(mut lease) => {
                let building = Arc::clone(&self.building);
                lease.on_release(Box::new(move || {
                    building.lock().unwrap().remove(&key);
                }));
                Ok(lease)
            }
            Err(fault) => {
                self.building.lock().unwrap().remove(&key);
                Err(match fault {
                    BudgetFault::Busy => GcFault::Busy,
                    BudgetFault::Quota => GcFault::Quota,
                })
            }
        }
    }

    /// Expire overdue plans and evict terminal plans past the keep horizon,
    /// removing their durable sidecars. Called before admission decisions so
    /// expiry always frees capacity even if nobody ever read the status.
    /// Stale plans are terminal like expired and done plans: a stale plan
    /// can never seal, sweep or collect again, so keeping it would leak its
    /// sidecar and wedge the bounded table forever.
    fn prune_locked(&self, plans: &mut BTreeMap<[u8; 16], Plan>) {
        let now = wall_now();
        for p in plans.values_mut() {
            if matches!(p.state, State::Collecting | State::Ready)
                && let Some(exp) = p.expires_at
                && now > exp
            {
                p.state = State::Expired;
            }
        }
        let horizon = now.saturating_sub(EVICT_KEEP.as_secs());
        let dead: Vec<[u8; 16]> = plans
            .iter()
            .filter(|(_, p)| matches!(p.state, State::Expired | State::Done | State::Stale))
            .filter(|(_, p)| p.expires_at.is_none_or(|e| e < horizon))
            .map(|(k, _)| *k)
            .collect();
        for k in dead {
            plans.remove(&k);
            self.remove_plan_dir(&k);
        }
    }

    fn remove_plan_dir(&self, id: &[u8; 16]) {
        if let Some(dir) = self.plan_dir(id).ok()
            && let Err(e) = std::fs::remove_dir_all(&dir)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            diagnostic!("cannot remove gc plan sidecar: {}", e.kind());
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled
    }

    pub(crate) fn sweep_capable(&self) -> bool {
        self.enabled && self.sweep_enabled && self.managed
    }

    pub(crate) fn set_grace(&self, grace: Duration) {
        *self.grace_override.lock().unwrap() = Some(grace);
    }

    fn effective_grace(&self) -> Duration {
        self.grace_override.lock().unwrap().unwrap_or(self.grace)
    }

    fn status_of(&self, plan: &Plan) -> PlanStatus {
        let (candidate_ids, candidate_bytes, marked, digest) = match &plan.sealed {
            Some(s) => (
                s.candidate_ids,
                s.candidate_bytes,
                s.marked_ids,
                Some(hex::encode(s.manifest_digest)),
            ),
            None => (0, 0, plan.ids, None),
        };
        let (sweepable, reason) = if self.managed && self.sweep_enabled {
            (true, "managed".to_owned())
        } else if self.managed {
            (false, "plan_only".to_owned())
        } else {
            (false, "legacy_v1".to_owned())
        };
        PlanStatus {
            plan: hex::encode(plan.id),
            state: plan.state,
            head: plan.head,
            epoch: plan.epoch,
            marked_ids: marked,
            candidate_ids,
            candidate_bytes,
            sweepable,
            reason,
            not_before: plan.not_before_wall,
            expires_at: plan.expires_at,
            manifest_digest: digest,
            reclaimed: plan.reclaimed,
        }
    }

    /// Strong status ETag over the stored canonical status bytes: plan ID,
    /// incarnation, epoch, policy revision, actual state, seal digest, manifest
    /// digest, grace deadline and expiry (nulls explicit). Any representation
    /// change — including state transitions — changes the ETag.
    fn status_etag(&self, plan: &Plan) -> String {
        let s = self.status_of(plan);
        let mut buf = Vec::with_capacity(160);
        buf.extend_from_slice(b"ssync/gc-status/1");
        buf.extend_from_slice(s.plan.as_bytes());
        buf.extend_from_slice(plan.incarnation.as_bytes());
        buf.extend_from_slice(&POLICY_REVISION.to_be_bytes());
        buf.extend_from_slice(s.state.name().as_bytes());
        buf.extend_from_slice(&s.head.to_be_bytes());
        buf.extend_from_slice(&s.epoch.to_be_bytes());
        buf.extend_from_slice(&s.marked_ids.to_be_bytes());
        buf.extend_from_slice(&s.candidate_ids.to_be_bytes());
        buf.extend_from_slice(&s.candidate_bytes.to_be_bytes());
        buf.push(u8::from(s.sweepable));
        buf.extend_from_slice(s.reason.as_bytes());
        match s.manifest_digest {
            Some(d) => {
                buf.push(1);
                buf.extend_from_slice(d.as_bytes());
            }
            None => buf.push(0),
        }
        match s.not_before {
            Some(v) => {
                buf.push(1);
                buf.extend_from_slice(&v.to_be_bytes());
            }
            None => buf.push(0),
        }
        match s.expires_at {
            Some(v) => {
                buf.push(1);
                buf.extend_from_slice(&v.to_be_bytes());
            }
            None => buf.push(0),
        }
        blake3::hash(&buf).to_hex().to_string()
    }

    pub(crate) fn create_plan(
        &self,
        req: CreatePlan,
        checked: CheckedSnapshot,
    ) -> Result<CreateOutcome, GcFault> {
        if !self.enabled {
            return Err(GcFault::Disabled);
        }
        validate_lower_hex32(&req.request_id, "request_id must be 32 lowercase hex")?;
        validate_lower_hex64(&req.vault_etag, "vault_etag must be 64 lowercase hex")?;
        let fingerprint = *blake3::hash(
            format!(
                "{}|{}|{}|{}",
                req.request_id,
                req.head,
                req.vault_etag,
                req.coverage.name()
            )
            .as_bytes(),
        )
        .as_bytes();
        let mut plans = self.plans.lock().unwrap();
        // Expire overdue plans and evict terminal ones before admission so
        // capacity is reclaimed even if nobody ever read the status.
        self.prune_locked(&mut plans);
        // Idempotent reuse first, exactly as the contract requires: a retry
        // with the same request ID and body returns the same plan even after
        // the head has advanced.
        for plan in plans.values() {
            if plan.request_id == req.request_id {
                if plan.body_fingerprint == fingerprint {
                    return Ok(CreateOutcome::Reused(self.status_of(plan)));
                }
                return Err(GcFault::RequestConflict);
            }
        }
        // A fresh plan must match the checked snapshot, read from the
        // committed store, while the epoch still agrees. An intervening commit
        // invalidates the snapshot here, before any plan can exist.
        //
        // Coherent capture (storage gate M04): the epoch is read BEFORE the
        // writer bracket, in that order. A publish/damage turn enters the
        // bracket before it bumps the epoch, so an epoch the decision can see
        // implies a bracket the decision can also see — a turn mid-flight
        // between its bump and its namespace effect is refused here instead
        // of being silently covered by an unchanged epoch at both capture and
        // freeze. A turn that already settled before this read is part of the
        // inventory about to be captured and is counted in the barrier below.
        if checked.epoch != self.epoch.get() {
            return Err(GcFault::SnapshotStale);
        }
        if self.writers.in_flight() != 0 {
            return Err(GcFault::SnapshotStale);
        }
        if req.head != checked.head {
            return Err(GcFault::HeadMismatch(checked.head));
        }
        if req.vault_etag != checked.vault_etag {
            return Err(GcFault::StaleCas);
        }
        // One open plan per vault: refuse rather than queue unboundedly.
        if plans.values().any(|p| p.state.open()) {
            return Err(GcFault::Busy);
        }
        // Bounded plan table: eagerly evict terminal plans (oldest expiry
        // first) when the bound is reached; only genuinely open plans make
        // creation wait.
        while plans.len() >= MAX_PLANS {
            let victim = plans
                .iter()
                .filter(|(_, p)| matches!(p.state, State::Expired | State::Done | State::Stale))
                .min_by_key(|(_, p)| p.expires_at)
                .map(|(k, _)| *k);
            match victim {
                Some(k) => {
                    plans.remove(&k);
                    self.remove_plan_dir(&k);
                }
                None => return Err(GcFault::Busy),
            }
        }
        let mut id = [0u8; 16];
        id.copy_from_slice(&blake3::hash(&fingerprint).as_bytes()[..16]);
        // Durable sidecar directory: any stale directory from an evicted
        // same-ID plan is removed first, then fresh pages/ is created.
        let dir = self.plan_dir(&id)?;
        if dir.exists() {
            fs::remove_dir_all(&dir).map_err(|_| GcFault::Internal("cannot reset plan sidecar"))?;
        }
        fs::create_dir_all(dir.join("pages"))
            .map_err(|_| GcFault::Internal("cannot create plan sidecar"))?;
        if sync_dir(&dir).is_err() || sync_dir(dir.join("pages").as_path()).is_err() {
            return Err(GcFault::Internal("cannot persist plan sidecar"));
        }
        let plan = Plan {
            id,
            request_id: req.request_id,
            body_fingerprint: fingerprint,
            head: checked.head,
            vault_etag: checked.vault_etag,
            coverage: req.coverage,
            epoch: checked.epoch,
            turns: self.writers.turns(),
            incarnation: self.incarnation.clone(),
            state: State::Collecting,
            ids: 0,
            page_bytes: 0,
            page_digests: Vec::new(),
            last_id: None,
            marks_pages: 0,
            sealed: None,
            seal_time: None,
            not_before_wall: None,
            expires_at: Some(wall_now() + COLLECT_EXPIRY.as_secs()),
            sweep_request_id: None,
            sweep_etag: None,
            prefix: checked.prefix,
            reclaimed: None,
        };
        let status = self.status_of(&plan);
        plans.insert(id, plan);
        Ok(CreateOutcome::Created(status))
    }

    /// Upload one immutable page of the retained union. Pages are consecutive,
    /// zero-based and strictly increasing lexicographically across pages. The
    /// page is written to a durable sidecar before the plan totals change, so
    /// an identical retry of an already-recorded page succeeds without change
    /// and an interrupted page never becomes part of the union.
    pub(crate) fn upload_mark(&self, id: &str, page: u64, ids: Vec<Id>) -> Result<bool, GcFault> {
        self.upload_mark_with_fence(id, page, ids, fs::File::sync_all)
    }

    fn upload_mark_with_fence(
        &self,
        id: &str,
        page: u64,
        ids: Vec<Id>,
        fence: impl FnOnce(&fs::File) -> io::Result<()>,
    ) -> Result<bool, GcFault> {
        if ids.is_empty() || ids.len() > MAX_MARK_IDS {
            return Err(GcFault::InvalidFormat("mark page size out of range"));
        }
        if !ids.windows(2).all(|w| w[0] < w[1]) {
            return Err(GcFault::InvalidFormat(
                "mark page must be strictly increasing",
            ));
        }
        if page >= MAX_PAGES {
            return Err(GcFault::Quota);
        }
        let key = parse_plan_id(id)?;
        let contents = ids.as_flattened();
        let submitted = *blake3::hash(contents).as_bytes();
        let mut plans = self.plans.lock().unwrap();
        self.prune_locked(&mut plans);
        let plan = plans.get_mut(&key).ok_or(GcFault::UnknownPlan)?;
        if plan.state == State::Expired {
            // Expired plans answer the contract's expired fault on every
            // mutation route; their recorded marks can never be sealed.
            return Err(GcFault::Expired);
        }
        if plan.state != State::Collecting {
            return Err(GcFault::PageConflict);
        }
        if page < plan.marks_pages {
            // Immutable page: identical retry succeeds without change, any
            // other bytes conflict.
            if plan.page_digests[page as usize] == submitted {
                return Ok(false);
            }
            return Err(GcFault::PageConflict);
        }
        if page > plan.marks_pages {
            return Err(GcFault::PageConflict);
        }
        if let Some(last) = plan.last_id
            && last >= ids[0]
        {
            return Err(GcFault::PageConflict);
        }
        let bytes = (ids.len() * 32) as u64;
        let new_total = plan.page_bytes.saturating_add(bytes);
        if new_total > self.scratch_cap {
            return Err(GcFault::Quota);
        }
        let dir = self.plan_dir(&key)?;
        let path = dir.join("pages").join(page.to_string());
        let file = match fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
        {
            Ok(mut file) => {
                if file.write_all(contents).is_err() {
                    let _ = fs::remove_file(&path);
                    return Err(GcFault::Internal("cannot persist mark page"));
                }
                file
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                // An interrupted write can leave a complete but unfenced page.
                // Compare the whole page, then fence the same file before adoption.
                let mut existing = Vec::with_capacity(contents.len() + 1);
                match fs::OpenOptions::new().read(true).write(true).open(&path) {
                    Ok(file)
                        if (&file)
                            .take(contents.len() as u64 + 1)
                            .read_to_end(&mut existing)
                            .is_ok()
                            && existing == contents =>
                    {
                        file
                    }
                    _ => {
                        let _ = fs::remove_file(&path);
                        return Err(GcFault::PageConflict);
                    }
                }
            }
            Err(_) => return Err(GcFault::Internal("cannot create mark page")),
        };
        if fence(&file).is_err() {
            let _ = fs::remove_file(&path);
            return Err(GcFault::Internal("cannot persist mark page"));
        }
        if sync_dir(dir.join("pages").as_path()).is_err() {
            return Err(GcFault::Internal("cannot persist mark page"));
        }
        // The page is durable; only now do the totals change.
        plan.page_digests.push(submitted);
        plan.marks_pages += 1;
        plan.ids = plan
            .ids
            .checked_add(ids.len() as u64)
            .ok_or(GcFault::Internal("mark id count overflow"))?;
        plan.page_bytes = new_total;
        plan.last_id = Some(*ids.last().expect("non-empty checked above"));
        Ok(true)
    }

    /// Locked seal preflight: validate plan identity, state, totals and mark
    /// digest *before* any inventory scan, and require the snapshot to still
    /// be coherent. The blocking scan/merge stage runs afterwards, then the
    /// plan is frozen by `commit_seal`.
    pub(crate) fn verify_seal(
        &self,
        id: &str,
        pages: u64,
        count: u64,
        digest: [u8; 32],
        checked: &CheckedSnapshot,
    ) -> Result<SealStage, GcFault> {
        let key = parse_plan_id(id)?;
        let mut plans = self.plans.lock().unwrap();
        let plan = plans.get_mut(&key).ok_or(GcFault::UnknownPlan)?;
        if plan.state == State::Ready {
            // Exact seal retry is idempotent and returns the stored status.
            let sealed = plan
                .sealed
                .as_ref()
                .ok_or(GcFault::Internal("ready plan without report"))?;
            if sealed.marked_ids == count
                && plan.marks_pages == pages
                && sealed.mark_digest == digest
            {
                let status = self.status_of(plan);
                let etag = self.status_etag(plan);
                return Ok(SealStage::Replayed(status, etag));
            }
            return Err(GcFault::SealConflict);
        }
        if plan.state != State::Collecting {
            return Err(match plan.state {
                State::Expired => GcFault::Expired,
                State::Done | State::Stale => GcFault::SealConflict,
                State::Collecting | State::Ready => unreachable!(),
            });
        }
        // Pre-scan coherence: the snapshot must still match the plan capture.
        if checked.epoch != plan.epoch
            || checked.head != plan.head
            || checked.vault_etag != plan.vault_etag
        {
            plan.state = State::Stale;
            return Err(GcFault::Stale);
        }
        // Deterministic pending-change barriers (storage gate M04), read
        // after the epoch: a publish/damage turn still in flight would move
        // the namespace the scan is about to walk, so the seal is refused for
        // now (Busy, retriable once the store is quiet, plan untouched) —
        // this is the capture+scan bracket, not a terminal verdict. A
        // completed turn since the capture, however, means the store moved
        // under the plan: the plan is terminal-stale exactly like a moved
        // snapshot.
        if self.writers.in_flight() != 0 {
            return Err(GcFault::Busy);
        }
        if self.writers.turns() != plan.turns {
            plan.state = State::Stale;
            return Err(GcFault::Stale);
        }
        if pages != plan.marks_pages || count != plan.ids {
            return Err(GcFault::Incomplete);
        }
        // The mark digest itself is verified by the blocking stage against
        // the durable pages, before any manifest is built.
        Ok(SealStage::Ready(SealIntent {
            plan: hex::encode(plan.id),
            pages,
            ids: count,
            mark_digest: digest,
            page_bytes: plan.page_bytes,
        }))
    }

    /// Post-scan commit: revalidate the snapshot coherence (the scan may have
    /// taken time), durably publish the manifest built by the blocking stage,
    /// and freeze the plan. A snapshot change during the scan yields `stale`,
    /// not a silently rebased report.
    pub(crate) fn commit_seal(
        &self,
        intent: &SealIntent,
        build: SealBuild,
        checked: &CheckedSnapshot,
    ) -> Result<(PlanStatus, String), GcFault> {
        let key = parse_plan_id(&intent.plan)?;
        let mut plans = self.plans.lock().unwrap();
        let plan = plans.get_mut(&key).ok_or(GcFault::UnknownPlan)?;
        if plan.state != State::Collecting {
            let _ = fs::remove_file(&build.tmp);
            return Err(GcFault::SealConflict);
        }
        if intent.pages != plan.marks_pages || intent.ids != plan.ids {
            // A mark page arrived while the inventory was being scanned; the
            // operator must re-seal against the new totals.
            let _ = fs::remove_file(&build.tmp);
            return Err(GcFault::Incomplete);
        }
        // Post-scan coherence: epoch unchanged since the checked snapshot and
        // still equal to the plan capture; head and header likewise.
        if checked.epoch != self.epoch.get() || checked.epoch != plan.epoch {
            plan.state = State::Stale;
            let _ = fs::remove_file(&build.tmp);
            return Err(GcFault::Stale);
        }
        if checked.head != plan.head || checked.vault_etag != plan.vault_etag {
            plan.state = State::Stale;
            let _ = fs::remove_file(&build.tmp);
            return Err(GcFault::Stale);
        }
        // Freeze barriers (storage gate M04), read after the epoch in the
        // documented order: a publish/damage turn in flight at the freeze has
        // an epoch that still matches (its bump may precede the capture or
        // not have happened yet) while its namespace effect is still pending
        // — the inventory the scan walked is not the store being frozen, so
        // the plan is terminal-stale. A completed turn since the capture is
        // the same verdict deterministically, even without epoch motion.
        if self.writers.in_flight() != 0 || self.writers.turns() != plan.turns {
            plan.state = State::Stale;
            let _ = fs::remove_file(&build.tmp);
            return Err(GcFault::Stale);
        }
        let dir = self.plan_dir(&key)?;
        let manifest = dir.join("manifest");
        if fs::rename(&build.tmp, &manifest).is_err() || sync_dir(&dir).is_err() {
            let _ = fs::remove_file(&build.tmp);
            return Err(GcFault::Internal("cannot publish manifest"));
        }
        plan.sealed = Some(Sealed {
            candidate_ids: build.candidate_ids,
            candidate_bytes: build.candidate_bytes,
            manifest_digest: build.manifest_digest,
            marked_ids: intent.ids,
            mark_digest: intent.mark_digest,
        });
        plan.seal_time = Some(Instant::now());
        plan.not_before_wall = Some(wall_now() + self.effective_grace().as_secs());
        plan.expires_at = Some(wall_now() + SEAL_EXPIRY.as_secs());
        plan.state = State::Ready;
        let status = self.status_of(plan);
        let etag = self.status_etag(plan);
        Ok((status, etag))
    }

    pub(crate) fn status(&self, id: &str) -> Result<(PlanStatus, String), GcFault> {
        let key = parse_plan_id(id)?;
        let mut plans = self.plans.lock().unwrap();
        let plan = plans.get_mut(&key).ok_or(GcFault::UnknownPlan)?;
        if let Some(exp) = plan.expires_at
            && wall_now() > exp
            && plan.state != State::Done
        {
            plan.state = State::Expired;
        }
        Ok((self.status_of(plan), self.status_etag(plan)))
    }

    pub(crate) fn candidates(
        &self,
        id: &str,
        after: Option<Id>,
        limit: usize,
    ) -> Result<CandidatePage, GcFault> {
        let key = parse_plan_id(id)?;
        let dir = {
            let plans = self.plans.lock().unwrap();
            let plan = plans.get(&key).ok_or(GcFault::UnknownPlan)?;
            if plan.sealed.is_none() {
                return Err(GcFault::Incomplete);
            }
            self.plan_dir(&key)?
        };
        // The manifest lives on disk as 40-byte records (id || length); the
        // union itself never returns to memory in bulk.
        read_manifest_page(&dir.join("manifest"), after, limit)
            .map_err(|_| GcFault::Internal("corrupt manifest"))
    }

    /// Validate and (in the managed model) commit the sweep transition. For a
    /// v1/plan-only deployment this always refuses; no published blob is ever
    /// removed here.
    #[cfg(test)]
    pub(crate) fn sweep(
        &self,
        id: &str,
        if_match_etag: &str,
        manifest_digest: &str,
        request_id: &str,
        active_uploads: u32,
    ) -> Result<SweepReceipt, GcFault> {
        if !self.enabled {
            return Err(GcFault::Disabled);
        }
        // A plan-only deployment refuses even with perfect marks.
        if !(self.sweep_enabled && self.managed) {
            return Err(GcFault::SweepDisabled);
        }
        validate_lower_hex32(request_id, "request_id must be 32 lowercase hex")?;
        let key = parse_plan_id(id)?;
        let mut plans = self.plans.lock().unwrap();
        let plan = plans.get_mut(&key).ok_or(GcFault::UnknownPlan)?;
        // Idempotent receipt for a repeated committed request, with the
        // original CAS, before any stale checks.
        if let Some(prev) = &plan.sweep_request_id {
            if prev == request_id && plan.sweep_etag.as_deref() == Some(if_match_etag) {
                return Ok(SweepReceipt {
                    status: self.status_of(plan),
                    etag: self.status_etag(plan),
                });
            }
            return Err(GcFault::RequestConflict);
        }
        let etag = self.status_etag(plan);
        if etag != if_match_etag {
            return Err(GcFault::StaleCas);
        }
        if plan.state != State::Ready {
            return Err(match plan.state {
                State::Collecting => GcFault::Incomplete,
                State::Expired => GcFault::Expired,
                State::Stale | State::Done => GcFault::Stale,
                State::Ready => unreachable!(),
            });
        }
        let sealed = plan
            .sealed
            .as_ref()
            .ok_or(GcFault::Internal("ready plan without report"))?;
        if hex::encode(sealed.manifest_digest) != manifest_digest {
            return Err(GcFault::Stale);
        }
        // Managed certification requires declared reservations coverage and a
        // captured canonical prefix (never available until audit MUST 4's
        // canonical-frame digest exists).
        if plan.coverage != Coverage::HistoryAndReservations || plan.prefix.is_none() {
            return Err(GcFault::UnsafeCoverage);
        }
        // Active upload protection: refuse while any mutation body is live.
        if active_uploads != 0 {
            return Err(GcFault::Stale);
        }
        // Epoch must be unchanged since the plan snapshot.
        if plan.epoch != self.epoch.get() {
            return Err(GcFault::Stale);
        }
        // In-flight writer bracket, read after the epoch: a publish/damage
        // turn mid-flight means the namespace can still move, and a
        // completed turn since the capture means it already did (this also
        // catches any future mutation path that completes a turn without
        // moving the epoch). Transient refusals like the epoch check: the
        // plan stays ready, the sweep is simply not authorized now.
        if self.writers.in_flight() != 0 || self.writers.turns() != plan.turns {
            return Err(GcFault::Stale);
        }
        // Monotonic grace after a complete verified seal.
        let seal_time = plan
            .seal_time
            .ok_or(GcFault::Internal("ready plan without seal time"))?;
        if seal_time.elapsed() < self.effective_grace() {
            return Err(GcFault::GracePending);
        }
        plan.sweep_request_id = Some(request_id.to_owned());
        plan.sweep_etag = Some(if_match_etag.to_owned());
        plan.state = State::Done;
        // The transition is a single durable sidecar change in visibility
        // for the fixed manifest plus this receipt. No unlink is performed.
        Ok(SweepReceipt {
            status: self.status_of(plan),
            etag: self.status_etag(plan),
        })
    }

    /// Validate all sweep preconditions and return either an idempotent replay
    /// receipt or the verified candidate manifest path for physical execution.
    pub(crate) fn authorize_physical_sweep(
        &self,
        id: &str,
        if_match_etag: &str,
        manifest_digest: &str,
        request_id: &str,
        active_uploads: u32,
    ) -> Result<PhysicalSweepStage, GcFault> {
        if !self.enabled {
            return Err(GcFault::Disabled);
        }
        if !(self.sweep_enabled && self.managed) {
            return Err(GcFault::SweepDisabled);
        }
        validate_lower_hex32(request_id, "request_id must be 32 lowercase hex")?;
        let key = parse_plan_id(id)?;
        let mut plans = self.plans.lock().unwrap();
        let plan = plans.get_mut(&key).ok_or(GcFault::UnknownPlan)?;
        if let Some(prev) = &plan.sweep_request_id {
            if prev == request_id && plan.sweep_etag.as_deref() == Some(if_match_etag) {
                return Ok(PhysicalSweepStage::Replay(SweepReceipt {
                    status: self.status_of(plan),
                    etag: self.status_etag(plan),
                }));
            }
            return Err(GcFault::RequestConflict);
        }
        let etag = self.status_etag(plan);
        if etag != if_match_etag {
            return Err(GcFault::StaleCas);
        }
        if plan.state != State::Ready {
            return Err(match plan.state {
                State::Collecting => GcFault::Incomplete,
                State::Expired => GcFault::Expired,
                State::Stale | State::Done => GcFault::Stale,
                State::Ready => unreachable!(),
            });
        }
        let sealed = plan
            .sealed
            .as_ref()
            .ok_or(GcFault::Internal("ready plan without report"))?;
        if hex::encode(sealed.manifest_digest) != manifest_digest {
            return Err(GcFault::Stale);
        }
        if plan.coverage != Coverage::HistoryAndReservations || plan.prefix.is_none() {
            return Err(GcFault::UnsafeCoverage);
        }
        if active_uploads != 0 {
            return Err(GcFault::Stale);
        }
        if plan.epoch != self.epoch.get() {
            return Err(GcFault::Stale);
        }
        if self.writers.in_flight() != 0 || self.writers.turns() != plan.turns {
            return Err(GcFault::Stale);
        }
        let seal_time = plan
            .seal_time
            .ok_or(GcFault::Internal("ready plan without seal time"))?;
        if seal_time.elapsed() < self.effective_grace() {
            return Err(GcFault::GracePending);
        }
        let manifest_path = self.plan_dir(&key)?.join("manifest");
        Ok(PhysicalSweepStage::Execute(manifest_path))
    }

    pub(crate) fn commit_physical_sweep(
        &self,
        id: &str,
        if_match_etag: &str,
        request_id: &str,
        reclaimed: (u64, u64),
    ) -> Result<SweepReceipt, GcFault> {
        let key = parse_plan_id(id)?;
        let mut plans = self.plans.lock().unwrap();
        let plan = plans.get_mut(&key).ok_or(GcFault::UnknownPlan)?;
        plan.sweep_request_id = Some(request_id.to_owned());
        plan.sweep_etag = Some(if_match_etag.to_owned());
        plan.reclaimed = Some(reclaimed);
        plan.state = State::Done;
        Ok(SweepReceipt {
            status: self.status_of(plan),
            etag: self.status_etag(plan),
        })
    }
}

const SWEEP_MARKER_FILE: &str = "sweep_v2";
const SWEEP_MARKER_HEADER: &str = "ssync-gc-sweep 2";

pub(crate) fn write_upgraded_sweep_marker(
    data_root: &Path,
    head: u64,
    prefix: &[u8; 32],
) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let gc_dir = data_root.join("gc");
    fs::create_dir_all(&gc_dir).context("cannot create gc directory")?;
    fs::set_permissions(&gc_dir, fs::Permissions::from_mode(0o700))?;
    let body = format!(
        "{SWEEP_MARKER_HEADER}\nhead {head}\nprefix {}\n",
        hex::encode(prefix)
    );
    let checksum = blake3::hash(body.as_bytes()).to_hex();
    let full = format!("{body}checksum {checksum}\n");
    let tmp = gc_dir.join(".sweep_v2.tmp");
    {
        let mut f = fs::File::create(&tmp)?;
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
        f.write_all(full.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp, gc_dir.join(SWEEP_MARKER_FILE))?;
    sync_dir(&gc_dir)?;
    sync_dir(data_root)?;
    Ok(())
}

pub(crate) fn has_upgraded_sweep_marker(data_root: &Path) -> anyhow::Result<bool> {
    let path = data_root.join("gc").join(SWEEP_MARKER_FILE);
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let text = std::str::from_utf8(&bytes).context("corrupt gc sweep marker encoding")?;
    let (body, footer) = text
        .rsplit_once("checksum ")
        .context("missing gc sweep marker checksum")?;
    let digest = footer
        .strip_suffix('\n')
        .context("invalid gc sweep marker footer")?;
    anyhow::ensure!(
        digest.len() == 64 && blake3::hash(body.as_bytes()).to_hex().as_str() == digest,
        "gc sweep marker checksum mismatch"
    );
    let mut lines = body.lines();
    anyhow::ensure!(
        lines.next() == Some(SWEEP_MARKER_HEADER),
        "unsupported gc sweep marker header"
    );
    Ok(true)
}

/// Blocking seal stage: verify the declared mark digest against the durable
/// pages (exact pages, count, digest, eof, strict ordering), enumerate the
/// canonical inventory as a bounded ordered source (descriptor-pinned
/// no-follow traversal with mount validation; spills sorted runs under the
/// plan scratch when the in-memory bound would be exceeded, with the
/// enumeration scratch counted against the plan cap) and merge it with the
/// mark stream into a durable manifest of 40-byte records (id || length).
/// Marks are streamed — the union never returns to memory in bulk — and
/// quota violations remove the scratch and refuse the work instead of
/// truncating. Runs without the plan lock; the result is committed atomically
/// by `commit_seal`.
pub(crate) fn build_seal(
    plan_dir: &Path,
    blobs_root: &Path,
    intent: &SealIntent,
    scratch_cap: u64,
    mem_records: usize,
) -> Result<SealBuild, GcFault> {
    let page_dir = plan_dir.join("pages");
    // 1. Verify pages, count and digest exactly as declared.
    {
        let mut marks = blake3::Hasher::new();
        let mut counted = 0u64;
        let mut prev: Option<Id> = None;
        for page in 0..intent.pages {
            let bytes = fs::read(page_dir.join(page.to_string()))
                .map_err(|_| GcFault::Internal("missing mark page"))?;
            if bytes.is_empty() || !bytes.len().is_multiple_of(32) || bytes.len() > MAX_PAGE_BYTES {
                return Err(GcFault::Internal("corrupt mark page"));
            }
            let (chunks, rest) = bytes.as_chunks::<32>();
            if !rest.is_empty() {
                return Err(GcFault::Internal("corrupt mark page"));
            }
            for id in chunks {
                if let Some(p) = prev
                    && p >= *id
                {
                    return Err(GcFault::Internal("mark ordering broken"));
                }
                prev = Some(*id);
                marks.update(id);
                counted = counted
                    .checked_add(1)
                    .ok_or(GcFault::Internal("mark count overflow"))?;
            }
        }
        if counted != intent.ids || *marks.finalize().as_bytes() != intent.mark_digest {
            return Err(GcFault::Incomplete);
        }
    }
    // 2. Bounded ordered inventory: the enumeration is a strict validator
    //    (any non-canonical, damaged or unsafe namespace entry refuses) and
    //    its spill scratch counts against the plan cap, so a cap that cannot
    //    hold the inventory refuses the work before any manifest byte.
    let inventory_dir = plan_dir.join("inventory");
    let _ = fs::remove_dir_all(&inventory_dir); // stale from an interrupted build
    let mut inventory = InventorySource::enumerate(
        blobs_root,
        &inventory_dir,
        mem_records,
        scratch_cap,
        intent.page_bytes,
    )?;
    // 3. Merge into the durable manifest under the scratch cap.
    let tmp = plan_dir.join(format!("manifest.tmp.{}", random_hex()));
    let file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&tmp)
        .map_err(|_| GcFault::Internal("cannot create manifest scratch"))?;
    let fail = |e: GcFault| -> GcFault {
        let _ = fs::remove_file(&tmp);
        e
    };
    let mut out = std::io::BufWriter::new(file);
    let mut stream = MarkStream::new(&page_dir, intent.pages);
    let mut next_mark = stream.next()?;
    let mut candidate_ids = 0u64;
    let mut candidate_bytes = 0u64;
    let mut written = 0u64;
    let mut manifest = blake3::Hasher::new();
    let mut record = Vec::with_capacity(40);
    while let Some((blob, len)) = inventory.next().map_err(fail)? {
        // Skip marks for IDs not present in the snapshot; a mark matching the
        // blob excludes it from the candidates.
        while let Some(m) = next_mark {
            if m < blob {
                next_mark = stream.next()?;
            } else {
                break;
            }
        }
        if next_mark == Some(blob) {
            next_mark = stream.next()?;
            continue;
        }
        record.clear();
        record.extend_from_slice(&blob);
        record.extend_from_slice(&len.to_be_bytes());
        if out.write_all(&record).is_err() {
            return Err(fail(GcFault::Internal("cannot write manifest")));
        }
        manifest.update(&blob);
        manifest.update(&len.to_be_bytes());
        candidate_ids = candidate_ids
            .checked_add(1)
            .ok_or_else(|| fail(GcFault::Internal("candidate count overflow")))?;
        candidate_bytes = candidate_bytes
            .checked_add(len)
            .ok_or_else(|| fail(GcFault::Internal("candidate bytes overflow")))?;
        written += 40;
        // Mark pages, live enumeration scratch and manifest bytes together
        // must stay inside the plan cap; the refusal removes its scratch.
        if !inventory.admits(written) {
            return Err(fail(GcFault::Quota));
        }
    }
    // Remaining marks reference IDs absent from the snapshot; they exclude
    // nothing and are skipped. EOF/completeness of the mark stream was
    // verified above.
    if out.flush().is_err() || out.get_ref().sync_all().is_err() {
        return Err(fail(GcFault::Internal("cannot persist manifest")));
    }
    Ok(SealBuild {
        tmp,
        candidate_ids,
        candidate_bytes,
        manifest_digest: *manifest.finalize().as_bytes(),
    })
}

/// Lazily streams mark IDs from the durable page sidecars in page order.
struct MarkStream {
    page_dir: PathBuf,
    page: u64,
    pages: u64,
    buf: Vec<u8>,
    pos: usize,
}

impl MarkStream {
    fn new(page_dir: &Path, pages: u64) -> Self {
        Self {
            page_dir: page_dir.to_path_buf(),
            page: 0,
            pages,
            buf: Vec::new(),
            pos: 0,
        }
    }

    fn next(&mut self) -> Result<Option<Id>, GcFault> {
        if self.pos + 32 > self.buf.len() {
            if self.page >= self.pages {
                return Ok(None);
            }
            self.buf = fs::read(self.page_dir.join(self.page.to_string()))
                .map_err(|_| GcFault::Internal("missing mark page"))?;
            self.page += 1;
            self.pos = 0;
            if self.buf.is_empty()
                || !self.buf.len().is_multiple_of(32)
                || self.buf.len() > MAX_PAGE_BYTES
            {
                return Err(GcFault::Internal("corrupt mark page"));
            }
        }
        let mut id = [0u8; 32];
        id.copy_from_slice(&self.buf[self.pos..self.pos + 32]);
        self.pos += 32;
        Ok(Some(id))
    }
}

/// Reads one bounded page of candidates from the durable manifest with a
/// binary search on the strictly increasing record IDs.
fn read_manifest_page(
    path: &Path,
    after: Option<Id>,
    limit: usize,
) -> std::io::Result<CandidatePage> {
    use std::os::unix::fs::FileExt;
    let file = fs::File::open(path)?;
    let len = file.metadata()?.len();
    if len % 40 != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "corrupt manifest",
        ));
    }
    let records = len / 40;
    let mut buf = [0u8; 40];
    let (mut lo, mut hi) = (0u64, records);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        file.read_exact_at(&mut buf, mid * 40)?;
        let id: Id = buf[..32].try_into().expect("32-byte slice");
        if after.is_none_or(|a| id > a) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    let count = limit.min((records - lo) as usize);
    let mut items = Vec::with_capacity(count);
    for i in 0..count as u64 {
        file.read_exact_at(&mut buf, (lo + i) * 40)?;
        let mut id = [0u8; 32];
        id.copy_from_slice(&buf[..32]);
        items.push((
            id,
            u64::from_be_bytes(buf[32..].try_into().expect("8-byte slice")),
        ));
    }
    let more = records > lo + count as u64;
    let next = more.then(|| items[count - 1].0);
    Ok(CandidatePage { items, next })
}

/// Plans never survive a restart: any plan-shaped directory left behind by a
/// previous incarnation is pruned at startup (bounded count). Non-plan
/// entries are never touched and nothing is ever read back.
fn prune_orphans(root: &Path) -> anyhow::Result<()> {
    let mut pruned = 0usize;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if pruned >= ORPHAN_PRUNE_MAX {
            break;
        }
        let ft = entry.file_type()?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let plan_shaped = name.len() == 32
            && name
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
        if plan_shaped && ft.is_dir() {
            fs::remove_dir_all(entry.path())
                .with_context(|| format!("cannot prune orphan plan sidecar {name}"))?;
            pruned += 1;
        }
    }
    sync_dir(root)?;
    Ok(())
}

fn validate_lower_hex32(s: &str, msg: &'static str) -> Result<(), GcFault> {
    if s.len() == 32
        && s.bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    {
        Ok(())
    } else {
        Err(GcFault::InvalidFormat(msg))
    }
}

fn validate_lower_hex64(s: &str, msg: &'static str) -> Result<(), GcFault> {
    if s.len() == 64
        && s.bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    {
        Ok(())
    } else {
        Err(GcFault::InvalidFormat(msg))
    }
}

/// Worst-case unshared RAM of one seal build (storage gate M05): the
/// enumeration chunk in records, one durable mark page streamed for the
/// merge, and one read plus one write stream buffer. This is what a build
/// reserves against the aggregate budget, so workers × this bound caps the
/// process's inventory RAM regardless of how builds interleave.
fn inventory_mem_per_build(mem_records: usize) -> u64 {
    (mem_records * 40 + MAX_PAGE_BYTES + 2 * STREAM_BUF) as u64
}

fn parse_plan_id(id: &str) -> Result<[u8; 16], GcFault> {
    if id.len() != 32
        || !id
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    {
        return Err(GcFault::UnknownPlan);
    }
    let mut out = [0u8; 16];
    hex::decode_to_slice(id, &mut out).map_err(|_| GcFault::UnknownPlan)?;
    Ok(out)
}

fn wall_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn random_hex() -> String {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).expect("CSPRNG");
    hex::encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gc_budget::UsageSnapshot;
    use crate::gc_inventory::collect_inventory;
    use std::sync::atomic::AtomicBool;

    fn gc(managed: bool, sweep: bool) -> (Arc<Epoch>, Gc) {
        let root = tempfile::tempdir().unwrap();
        // Leak the root so the sidecars outlive the Gc (tests drop their Gc
        // deliberately when exercising restart behaviour).
        let root = root.keep();
        let epoch = Arc::new(Epoch::default());
        (
            epoch.clone(),
            Gc::open(
                true,
                sweep,
                managed,
                epoch,
                Arc::new(Writers::default()),
                Some(root.join("gc")),
            )
            .unwrap(),
        )
    }

    fn checked(g: &Gc, head: u64, etag: &str) -> CheckedSnapshot {
        CheckedSnapshot {
            head,
            vault_etag: etag.to_owned(),
            epoch: g.epoch.get(),
            prefix: None,
        }
    }

    fn create(g: &Gc, coverage: Coverage) -> String {
        create_with_id(g, "ab", coverage)
    }

    fn create_with_id(g: &Gc, id_hex: &str, coverage: Coverage) -> String {
        let checked = checked(g, 70, &"cd".repeat(32));
        let r = g
            .create_plan(
                CreatePlan {
                    request_id: id_hex.repeat(16),
                    head: 70,
                    vault_etag: "cd".repeat(32),
                    coverage,
                },
                checked,
            )
            .unwrap();
        match r {
            CreateOutcome::Created(s) | CreateOutcome::Reused(s) => s.plan,
        }
    }

    /// Materialises a synthetic candidate inventory into a canonical blobs
    /// root and runs the real blocking seal stage against the plan's durable
    /// sidecars (same-module access to the plan directory).
    fn seal_collecting(
        g: &Gc,
        plan: &str,
        pages: u64,
        inventory: Vec<(Id, u64)>,
    ) -> (PlanStatus, String) {
        let blobs = tempfile::tempdir().unwrap();
        for (id, len) in &inventory {
            let name = hex::encode(id);
            let leaf = blobs.path().join(&name[..2]).join(&name[2..4]);
            fs::create_dir_all(&leaf).unwrap();
            fs::write(leaf.join(name), vec![0u8; *len as usize]).unwrap();
        }
        let key = parse_plan_id(plan).unwrap();
        let dir = g.plan_dir(&key).unwrap();
        // Compute the declared totals from the durable pages themselves.
        let (ids, digest) = {
            let plans = g.plans.lock().unwrap();
            let p = plans.get(&key).unwrap();
            let mut hasher = blake3::Hasher::new();
            let mut count = 0u64;
            for page in 0..p.marks_pages {
                let bytes = fs::read(dir.join("pages").join(page.to_string())).unwrap();
                count += bytes.len() as u64 / 32;
                hasher.update(&bytes);
            }
            (count, *hasher.finalize().as_bytes())
        };
        let snap = checked(g, 70, &"cd".repeat(32));
        match g.verify_seal(plan, pages, ids, digest, &snap).unwrap() {
            SealStage::Ready(intent) => {
                let build = build_seal(
                    &dir,
                    blobs.path(),
                    &intent,
                    g.scratch_cap(),
                    g.mem_records(),
                )
                .unwrap();
                let snap2 = checked(g, 70, &"cd".repeat(32));
                g.commit_seal(&intent, build, &snap2).unwrap()
            }
            SealStage::Replayed(s, e) => (s, e),
        }
    }

    /// Runs the real blocking stage with an empty inventory against the
    /// plan's durable sidecars.
    fn build_simple(g: &Gc, intent: &SealIntent) -> SealBuild {
        let blobs = tempfile::tempdir().unwrap();
        let key = parse_plan_id(&intent.plan).unwrap();
        let dir = g.plan_dir(&key).unwrap();
        build_seal(&dir, blobs.path(), intent, g.scratch_cap(), g.mem_records()).unwrap()
    }

    /// Digest of an empty mark stream (zero pages, zero ids).
    fn empty_digest() -> [u8; 32] {
        *blake3::hash(&[][..]).as_bytes()
    }

    // ---- In-flight writer bracket (storage gate M04): the epoch alone
    // cannot fence a blob publish/damage turn between its bump and its
    // namespace effect, so capture and freeze decide on the bracket too.
    // These engine tests drive the barrier deterministically on one thread;
    // the real install/damage interleavings are forced in blobs.rs.

    #[test]
    fn capture_refuses_an_in_flight_writer_and_records_the_turn_barrier() {
        let (_e, g) = gc(true, true);
        // A writer turn in flight at the capture decision is refused even
        // though the epoch it will bump has not moved yet.
        let in_flight = g.writers.enter();
        assert!(matches!(
            g.create_plan(
                CreatePlan {
                    request_id: "ab".repeat(16),
                    head: 70,
                    vault_etag: "cd".repeat(32),
                    coverage: Coverage::CurrentOnly,
                },
                checked(&g, 70, &"cd".repeat(32)),
            ),
            Err(GcFault::SnapshotStale)
        ));
        drop(in_flight);
        // Dropping the guard completed that writer turn.
        assert_eq!(g.writers.turns(), 1);
        // Quiescent capture records the completed-turn barrier.
        let plan = create(&g, Coverage::CurrentOnly);
        assert_eq!(g.writers.turns(), 1);
        // Another completed writer turn after capture — with NO epoch motion
        // — is the deterministic pending-change barrier: preflight refuses
        // the seal even though every snapshot value still matches.
        drop(g.writers.enter());
        assert_eq!(g.writers.turns(), 2);
        assert!(matches!(
            g.verify_seal(
                &plan,
                0,
                0,
                empty_digest(),
                &checked(&g, 70, &"cd".repeat(32))
            ),
            Err(GcFault::Stale)
        ));
        let (s, _) = g.status(&plan).unwrap();
        assert_eq!(s.state, State::Stale, "turn drift terminalizes the plan");
    }

    #[test]
    fn freeze_refuses_a_writer_in_flight_even_when_the_epoch_still_matches() {
        let (_e, g) = gc(true, true);
        let plan = create(&g, Coverage::CurrentOnly);
        let snap = checked(&g, 70, &"cd".repeat(32));
        let intent = match g.verify_seal(&plan, 0, 0, empty_digest(), &snap).unwrap() {
            SealStage::Ready(intent) => intent,
            SealStage::Replayed(..) => unreachable!("collecting plan"),
        };
        let build = build_simple(&g, &intent);
        // The gate-7 hole: a writer enters after capture, before the freeze,
        // and has not bumped the epoch yet. Epoch, head and header all still
        // match at both ends; the bracket is what refuses the freeze.
        let in_flight = g.writers.enter();
        let err = g.commit_seal(&intent, build, &snap).unwrap_err();
        assert!(matches!(err, GcFault::Stale));
        let (s, _) = g.status(&plan).unwrap();
        assert_eq!(
            s.state,
            State::Stale,
            "in-flight writer at freeze terminalizes"
        );
        drop(in_flight);
    }

    #[test]
    fn seal_preflight_is_busy_while_a_writer_is_in_flight_and_retriable() {
        let (_e, g) = gc(true, true);
        let plan = create(&g, Coverage::CurrentOnly);
        // In-flight writer at preflight: transient Busy, the plan is left
        // Collecting so the seal is retried after the store is quiet.
        let in_flight = g.writers.enter();
        assert!(matches!(
            g.verify_seal(
                &plan,
                0,
                0,
                empty_digest(),
                &checked(&g, 70, &"cd".repeat(32))
            ),
            Err(GcFault::Busy)
        ));
        let (s, _) = g.status(&plan).unwrap();
        assert_eq!(
            s.state,
            State::Collecting,
            "busy preflight never terminalizes"
        );
        // The turn completing (the guard drops) is a pending change that
        // moved under the plan: the retried seal refuses terminal-stale —
        // deterministic, without any epoch motion — so the client recaptures.
        drop(in_flight);
        assert!(matches!(
            g.verify_seal(
                &plan,
                0,
                0,
                empty_digest(),
                &checked(&g, 70, &"cd".repeat(32))
            ),
            Err(GcFault::Stale)
        ));
        // A plan captured after quiescence seals cleanly.
        let plan2 = create_with_id(&g, "ef", Coverage::CurrentOnly);
        assert!(matches!(
            g.verify_seal(
                &plan2,
                0,
                0,
                empty_digest(),
                &checked(&g, 70, &"cd".repeat(32))
            ),
            Ok(SealStage::Ready(_))
        ));
    }

    #[test]
    fn sweep_refuses_an_in_flight_writer_or_completed_turn_drift() {
        let (_e, mut g) = gc(true, true);
        g.grace = Duration::ZERO;
        let plan = create(&g, Coverage::HistoryAndReservations);
        {
            let key = parse_plan_id(&plan).unwrap();
            let mut plans = g.plans.lock().unwrap();
            plans.get_mut(&key).unwrap().prefix = Some([9u8; 32]);
        }
        let (_, etag) = seal_collecting(&g, &plan, 0, vec![([4u8; 32], 3)]);
        let manifest = {
            let (s, _) = g.status(&plan).unwrap();
            s.manifest_digest.unwrap()
        };
        // A publish/damage turn mid-flight at the sweep: the namespace can
        // still move, so the sweep is not authorized now.
        let in_flight = g.writers.enter();
        assert!(matches!(
            g.sweep(&plan, &etag, &manifest, &"c".repeat(32), 0),
            Err(GcFault::Stale)
        ));
        drop(in_flight);
        // A completed turn since the capture (here: without epoch motion)
        // refuses the sweep just the same.
        drop(g.writers.enter());
        assert!(matches!(
            g.sweep(&plan, &etag, &manifest, &"d".repeat(32), 0),
            Err(GcFault::Stale)
        ));
        // Both are transient refusals like the epoch check: never a commit.
        let (s, _) = g.status(&plan).unwrap();
        assert_eq!(s.state, State::Ready, "writer refusals never commit");
    }

    /// M05: enumeration spill counts against the plan scratch cap, so a
    /// cap that cannot hold the inventory refuses the seal instead of
    /// enumerating unbounded into memory and bounding only the manifest.
    /// (Red at base: the inventory was materialised into memory before any
    /// quota check, so this seal succeeded with zero scratch headroom.)
    #[test]
    fn enumeration_spill_counts_against_the_scratch_cap() {
        let (_e, mut g) = gc(true, true);
        g.scratch_cap = 1600; // exactly the 50 mark page bytes; no headroom
        g.mem_records = 8; // force the enumeration to spill sorted runs
        let plan = create(&g, Coverage::CurrentOnly);
        let ids: Vec<Id> = (0u8..50).map(|i| [i; 32]).collect();
        g.upload_mark(&plan, 0, ids.clone()).unwrap();
        let blobs = tempfile::tempdir().unwrap();
        for id in &ids {
            let name = hex::encode(id);
            let leaf = blobs.path().join(&name[..2]).join(&name[2..4]);
            fs::create_dir_all(&leaf).unwrap();
            fs::write(leaf.join(name), vec![0u8; 8]).unwrap();
        }
        let key = parse_plan_id(&plan).unwrap();
        let dir = g.plan_dir(&key).unwrap();
        let intent = SealIntent {
            plan: plan.clone(),
            pages: 1,
            ids: 50,
            mark_digest: {
                let mut h = blake3::Hasher::new();
                for id in &ids {
                    h.update(id);
                }
                *h.finalize().as_bytes()
            },
            page_bytes: 1600,
        };
        // The enumeration alone cannot fit the remaining scratch: refuse
        // the work and leave no scratch behind.
        let err =
            build_seal(&dir, blobs.path(), &intent, g.scratch_cap, g.mem_records).unwrap_err();
        assert!(matches!(err, GcFault::Quota));
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                let name = e.file_name();
                let n = name.to_string_lossy();
                n.starts_with("manifest") || n == "inventory"
            })
            .collect();
        assert!(leftovers.is_empty(), "quota refusal removes its scratch");
        // With a larger cap the identical seal succeeds.
        g.scratch_cap = 10_000;
        let build = build_seal(&dir, blobs.path(), &intent, g.scratch_cap, g.mem_records).unwrap();
        assert_eq!(build.candidate_ids, 0, "every blob was marked");
    }

    #[test]
    fn legacy_vault_is_never_sweepable_and_sweep_refuses() {
        let (_e, g) = gc(false, true);
        let plan = create(&g, Coverage::CurrentOnly);
        let (status, _) = g.status(&plan).unwrap();
        assert!(!status.sweepable);
        assert_eq!(status.reason, "legacy_v1");
        let err = g.sweep(&plan, "x", "y", &"1".repeat(32), 0).unwrap_err();
        assert!(err.to_string().contains("sweep_disabled"));
    }

    #[test]
    fn plan_only_refuses_sweep_even_with_perfect_marks() {
        let (_e, g) = gc(true, false);
        let plan = create(&g, Coverage::CurrentOnly);
        let (status, _) = g.status(&plan).unwrap();
        assert!(!status.sweepable);
        assert_eq!(status.reason, "plan_only");
        assert!(g.sweep(&plan, "x", "y", &"1".repeat(32), 0).is_err());
    }

    #[test]
    fn create_is_idempotent_and_reuses_after_head_advances() {
        let (_e, g) = gc(false, false);
        let a = create(&g, Coverage::CurrentOnly);
        // Same request id + same body returns the same plan even when the
        // caller reports an advanced head (the audit 3 retry defect).
        let advanced = checked(&g, 71, &"cd".repeat(32));
        let r = g
            .create_plan(
                CreatePlan {
                    request_id: "ab".repeat(16),
                    head: 70,
                    vault_etag: "cd".repeat(32),
                    coverage: Coverage::CurrentOnly,
                },
                advanced,
            )
            .unwrap();
        match r {
            CreateOutcome::Reused(s) => assert_eq!(s.plan, a),
            _ => panic!("expected reuse"),
        }
        // Conflicting reuse is rejected.
        let conflict = g.create_plan(
            CreatePlan {
                request_id: "ab".repeat(16),
                head: 71,
                vault_etag: "cd".repeat(32),
                coverage: Coverage::CurrentOnly,
            },
            checked(&g, 71, &"cd".repeat(32)),
        );
        assert!(matches!(conflict, Err(GcFault::RequestConflict)));
        // A genuinely new plan must match the checked snapshot: head and
        // header mismatch are refused with the contract codes.
        let head_err = g.create_plan(
            CreatePlan {
                request_id: "ef".repeat(16),
                head: 71,
                vault_etag: "cd".repeat(32),
                coverage: Coverage::CurrentOnly,
            },
            checked(&g, 70, &"cd".repeat(32)),
        );
        assert!(matches!(head_err, Err(GcFault::HeadMismatch(70))));
        let etag_err = g.create_plan(
            CreatePlan {
                request_id: "ef".repeat(16),
                head: 70,
                vault_etag: "ee".repeat(32),
                coverage: Coverage::CurrentOnly,
            },
            checked(&g, 70, &"cd".repeat(32)),
        );
        assert!(matches!(etag_err, Err(GcFault::StaleCas)));
    }

    #[test]
    fn fresh_plan_refused_when_epoch_moves_between_read_and_create() {
        let (e, g) = gc(false, false);
        let stale = checked(&g, 70, &"cd".repeat(32));
        e.bump();
        let err = g
            .create_plan(
                CreatePlan {
                    request_id: "ab".repeat(16),
                    head: 70,
                    vault_etag: "cd".repeat(32),
                    coverage: Coverage::CurrentOnly,
                },
                stale,
            )
            .unwrap_err();
        assert!(matches!(err, GcFault::SnapshotStale));
        // No plan was left behind by the refused create: a fresh create with
        // a coherent snapshot still succeeds.
        let outcome = g.create_plan(
            CreatePlan {
                request_id: "cd".repeat(16),
                head: 70,
                vault_etag: "cd".repeat(32),
                coverage: Coverage::CurrentOnly,
            },
            checked(&g, 70, &"cd".repeat(32)),
        );
        assert!(matches!(outcome, Ok(CreateOutcome::Created(_))));
    }

    #[test]
    fn multi_run_seal_preserves_boundary_candidates() {
        let (_e, mut g) = gc(false, false);
        g.mem_records = 2000;
        let plan = create(&g, Coverage::CurrentOnly);
        let inventory: Vec<(Id, u64)> = (0u32..9000)
            .map(|n| {
                let mut id = [0u8; 32];
                id[28..].copy_from_slice(&n.to_be_bytes());
                (id, u64::from(n % 31 + 1))
            })
            .collect();
        let retained: Vec<Id> = inventory.iter().step_by(7).map(|r| r.0).collect();
        g.upload_mark(&plan, 0, retained).unwrap();
        let expected: Vec<_> = inventory
            .iter()
            .enumerate()
            .filter(|(n, _)| n % 7 != 0)
            .map(|(_, record)| *record)
            .collect();
        let (status, _) = seal_collecting(&g, &plan, 1, inventory);
        assert_eq!(status.candidate_ids, expected.len() as u64);
        assert_eq!(
            status.candidate_bytes,
            expected.iter().map(|r| r.1).sum::<u64>()
        );
        let mut cursor = None;
        let mut actual = Vec::new();
        loop {
            let page = g.candidates(&plan, cursor, 256).unwrap();
            actual.extend(page.items);
            cursor = page.next;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(actual, expected);
    }

    #[test]
    fn marks_seal_and_candidates_follow_the_contract() {
        let (_e, g) = gc(false, false);
        let plan = create(&g, Coverage::CurrentOnly);
        let retained: Vec<Id> = (0u8..3).map(|i| [i; 32]).collect();
        g.upload_mark(&plan, 0, retained.clone()).unwrap();
        // A conflicting/skipped page is rejected.
        assert!(matches!(
            g.upload_mark(&plan, 0, vec![[9u8; 32]]),
            Err(GcFault::PageConflict)
        ));
        assert!(matches!(
            g.upload_mark(&plan, 2, vec![[200u8; 32]]),
            Err(GcFault::PageConflict)
        ));
        // Inventory has 5 blobs; 3 retained => 2 candidates.
        let inventory: Vec<(Id, u64)> = (0u8..5).map(|i| ([i; 32], 10)).collect();
        let (status, etag) = seal_collecting(&g, &plan, 1, inventory);
        assert_eq!(status.candidate_ids, 2);
        assert_eq!(status.candidate_bytes, 20);
        assert_eq!(status.state, State::Ready);
        // After freezing, no further marks.
        assert!(matches!(
            g.upload_mark(&plan, 1, vec![[200u8; 32]]),
            Err(GcFault::PageConflict)
        ));
        // Candidates paginate from the frozen report.
        let page = g.candidates(&plan, None, 1).unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.next, Some(page.items[0].0));
        let page2 = g.candidates(&plan, page.next, 1).unwrap();
        assert_eq!(page2.items.len(), 1);
        assert_eq!(page2.next, None);
        // The ETag covers the actual representation.
        let (_, etag2) = g.status(&plan).unwrap();
        assert_eq!(etag, etag2);
    }

    #[test]
    fn mark_retries_distinguish_identical_from_conflicting() {
        let (_e, g) = gc(false, false);
        let plan = create(&g, Coverage::CurrentOnly);
        g.upload_mark(&plan, 0, vec![[1u8; 32], [2u8; 32]]).unwrap();
        // Exact retry of page 0 succeeds without changing anything.
        let created = g.upload_mark(&plan, 0, vec![[1u8; 32], [2u8; 32]]).unwrap();
        assert!(!created);
        let (_, etag_before) = g.status(&plan).unwrap();
        // Different bytes for the same page conflict.
        assert!(matches!(
            g.upload_mark(&plan, 0, vec![[1u8; 32], [3u8; 32]]),
            Err(GcFault::PageConflict)
        ));
        // Within-page ordering is enforced.
        assert!(matches!(
            g.upload_mark(&plan, 1, vec![[5u8; 32], [1u8; 32]]),
            Err(GcFault::InvalidFormat(_))
        ));
        // Cross-page ordering is enforced.
        assert!(matches!(
            g.upload_mark(&plan, 1, vec![[1u8; 32]]),
            Err(GcFault::PageConflict)
        ));
        let (_, etag_after) = g.status(&plan).unwrap();
        assert_eq!(etag_before, etag_after);
    }

    #[test]
    fn seal_retry_is_idempotent_and_conflicts_differ() {
        let (_e, g) = gc(false, false);
        let plan = create(&g, Coverage::CurrentOnly);
        // Declared totals must match the recorded marks before any scan.
        assert!(matches!(
            g.verify_seal(
                &plan,
                1,
                0,
                *blake3::hash(&[]).as_bytes(),
                &checked(&g, 70, &"cd".repeat(32))
            ),
            Err(GcFault::Incomplete)
        ));
        g.upload_mark(&plan, 0, vec![[7u8; 32]]).unwrap();
        let inventory = vec![([9u8; 32], 4)];
        let (status, etag) = seal_collecting(&g, &plan, 1, inventory);
        // Exact retry: same declared totals and digest replays the report.
        let digest = {
            let mut h = blake3::Hasher::new();
            h.update(&[7u8; 32]);
            *h.finalize().as_bytes()
        };
        let checked_now = checked(&g, 70, &"cd".repeat(32));
        match g.verify_seal(&plan, 1, 1, digest, &checked_now).unwrap() {
            SealStage::Replayed(s, e) => {
                assert_eq!(s.manifest_digest, status.manifest_digest);
                assert_eq!(e, etag);
            }
            SealStage::Ready(_) => panic!("expected replay"),
        }
        // Different declared seal on a frozen plan conflicts.
        assert!(matches!(
            g.verify_seal(&plan, 1, 2, digest, &checked_now),
            Err(GcFault::SealConflict)
        ));
    }

    #[test]
    fn seal_yields_stale_when_snapshot_moves() {
        let (e, g) = gc(false, false);
        let plan = create(&g, Coverage::CurrentOnly);
        g.upload_mark(&plan, 0, vec![[7u8; 32]]).unwrap();
        // An append commits after the plan snapshot: pre-scan coherence fails.
        e.bump();
        let digest = *blake3::hash(&[7u8; 32]).as_bytes();
        let err = g
            .verify_seal(&plan, 1, 1, digest, &checked(&g, 70, &"cd".repeat(32)))
            .unwrap_err();
        assert!(matches!(err, GcFault::Stale));
        let (status, _) = g.status(&plan).unwrap();
        assert_eq!(status.state, State::Stale);
    }

    #[test]
    fn seal_yields_stale_when_head_moves_during_scan() {
        let (e, g) = gc(false, false);
        let plan = create(&g, Coverage::CurrentOnly);
        g.upload_mark(&plan, 0, vec![[7u8; 32]]).unwrap();
        let digest = *blake3::hash(&[7u8; 32]).as_bytes();
        let checked_pre = checked(&g, 70, &"cd".repeat(32));
        let intent = match g.verify_seal(&plan, 1, 1, digest, &checked_pre).unwrap() {
            SealStage::Ready(i) => i,
            _ => panic!(),
        };
        // The append commits while the inventory is being scanned; the
        // post-scan re-read sees the new epoch.
        e.bump();
        let checked_post = checked(&g, 71, &"cd".repeat(32));
        let build = build_simple(&g, &intent);
        let err = g.commit_seal(&intent, build, &checked_post).unwrap_err();
        assert!(matches!(err, GcFault::Stale));
        let (status, _) = g.status(&plan).unwrap();
        assert_eq!(status.state, State::Stale);
        assert_eq!(status.head, 70, "report must not silently rebase");
    }

    #[test]
    fn inventory_rejects_symlinked_root() {
        let dir = tempfile::tempdir().unwrap();
        let actual = dir.path().join("actual");
        fs::create_dir(&actual).unwrap();
        let root = dir.path().join("blobs");
        std::os::unix::fs::symlink(&actual, &root).unwrap();
        assert!(collect_inventory(&root).is_err());
        assert!(actual.is_dir());
    }

    /// The inventory is a strict validator over the canonical namespace: any
    /// non-canonical, damaged or unsafe entry refuses the whole inventory
    /// instead of producing a clean-looking partial result.
    #[test]
    fn inventory_scan_validates_canonical_layout() {
        let dir = tempfile::tempdir().unwrap();
        let blobs_root = dir.path().join("blobs");
        let put = |id: Id, len: usize| {
            let name = hex::encode(id);
            let leaf = blobs_root.join(&name[..2]).join(&name[2..4]);
            fs::create_dir_all(&leaf).unwrap();
            fs::write(leaf.join(name), vec![0u8; len]).unwrap();
        };
        // Empty tree is a valid empty inventory.
        assert!(collect_inventory(&blobs_root).unwrap().is_empty());
        put([0u8; 32], 5);
        let mut nested = [0u8; 32];
        nested[2] = 0xff;
        nested[3] = 0xee;
        put(nested, 9);
        put([1u8; 32], 1);
        let inv = collect_inventory(&blobs_root).unwrap();
        assert_eq!(inv.len(), 3);
        assert!(inv.windows(2).all(|w| w[0].0 < w[1].0));
        assert_eq!(inv[0].1, 5);
        let canonical: Vec<Id> = inv.iter().map(|(id, _)| *id).collect();
        let a = [0u8; 32];
        let name = hex::encode(a);
        assert!(
            blobs_root
                .join(&name[..2])
                .join(&name[2..4])
                .join(&name)
                .exists()
        );
        assert_eq!(canonical[0], a);

        // Misplaced blob refuses the inventory.
        let bad_leaf = blobs_root.join("aa").join("bb");
        fs::create_dir_all(&bad_leaf).unwrap();
        fs::write(bad_leaf.join(hex::encode([2u8; 32])), b"xyz").unwrap();
        assert!(collect_inventory(&blobs_root).is_err());
        fs::remove_file(bad_leaf.join(hex::encode([2u8; 32]))).unwrap();

        // Unknown entry name refuses (including .bad damage marks).
        fs::write(bad_leaf.join("not-a-blob"), b"").unwrap();
        assert!(collect_inventory(&blobs_root).is_err());
        fs::remove_file(bad_leaf.join("not-a-blob")).unwrap();
        fs::write(
            bad_leaf.join(format!("{}.bad", hex::encode([3u8; 32]))),
            b"",
        )
        .unwrap();
        assert!(collect_inventory(&blobs_root).is_err());
        fs::remove_file(bad_leaf.join(format!("{}.bad", hex::encode([3u8; 32])))).unwrap();

        // A symlink refuses without following it.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(blobs_root.join("00/00"), bad_leaf.join("link")).unwrap();
            assert!(collect_inventory(&blobs_root).is_err());
            fs::remove_file(bad_leaf.join("link")).unwrap();
        }

        // A nested directory where a file belongs refuses.
        fs::create_dir_all(bad_leaf.join(hex::encode([4u8; 32]))).unwrap();
        assert!(collect_inventory(&blobs_root).is_err());
        fs::remove_dir(bad_leaf.join(hex::encode([4u8; 32]))).unwrap();

        // Zero-length blob refuses.
        let leaf0000 = blobs_root.join("00").join("00");
        fs::write(leaf0000.join(hex::encode([5u8; 32])), b"").unwrap();
        assert!(collect_inventory(&blobs_root).is_err());
        fs::remove_file(leaf0000.join(hex::encode([5u8; 32]))).unwrap();

        // Non-hex shard refuses.
        fs::create_dir_all(blobs_root.join("zz")).unwrap();
        assert!(collect_inventory(&blobs_root).is_err());
        fs::remove_dir(blobs_root.join("zz")).unwrap();
        assert!(collect_inventory(&blobs_root).is_ok());
    }

    #[test]
    fn sweep_gating_in_disposable_managed_model() {
        let (_e, g) = gc(true, true);
        let plan = create(&g, Coverage::HistoryAndReservations);
        let inventory = vec![([0u8; 32], 5)];
        let (status, etag) = seal_collecting(&g, &plan, 0, inventory);
        assert!(status.sweepable);
        let manifest = status.manifest_digest.clone().unwrap();
        // Wrong CAS: stale CAS, not a sweep.
        let err = g
            .sweep(&plan, "wrong", &manifest, &"1".repeat(32), 0)
            .unwrap_err();
        assert!(matches!(err, GcFault::StaleCas));
        // Wrong manifest digest: stale.
        let err = g
            .sweep(&plan, &etag, &"0".repeat(64), &"3".repeat(32), 0)
            .unwrap_err();
        assert!(matches!(err, GcFault::Stale));
        // Without a captured prefix nothing beyond coverage can authorize a
        // sweep, however perfect the marks (managed_certification_requires_*
        // tests cover the coverage gate; the receipt test covers the later
        // active-upload/epoch/grace gates with a prefix injected).
        let err = g
            .sweep(&plan, &etag, &manifest, &"4".repeat(32), 0)
            .unwrap_err();
        assert!(matches!(err, GcFault::UnsafeCoverage));
        let (status_after, _) = g.status(&plan).unwrap();
        assert_eq!(status_after.state, State::Ready, "refusals never commit");
    }

    #[test]
    fn managed_certification_requires_reservations_coverage() {
        let g = gc(true, true).1;
        let plan = create(&g, Coverage::CurrentOnly);
        let (_, etag) = seal_collecting(&g, &plan, 0, Vec::new());
        let (s, _) = g.status(&plan).unwrap();
        let err = g
            .sweep(
                &plan,
                &etag,
                &s.manifest_digest.unwrap(),
                &"2".repeat(32),
                0,
            )
            .unwrap_err();
        assert!(matches!(err, GcFault::UnsafeCoverage));
    }

    #[test]
    fn managed_certification_requires_captured_prefix() {
        let g = gc(true, true).1;
        // History-and-reservations without a captured canonical prefix is
        // unsafe: the prefix needs the canonical-frame digest (audit 3
        // MUST 4), so this release cannot certify any plan.
        let plan = create(&g, Coverage::HistoryAndReservations);
        let (_, etag) = seal_collecting(&g, &plan, 0, Vec::new());
        let (s, _) = g.status(&plan).unwrap();
        let err = g
            .sweep(
                &plan,
                &etag,
                &s.manifest_digest.unwrap(),
                &"6".repeat(32),
                0,
            )
            .unwrap_err();
        assert!(matches!(err, GcFault::UnsafeCoverage));
    }

    #[test]
    fn committed_sweep_receipt_replays_with_original_cas() {
        let (e, mut g) = gc(true, true);
        g.grace = Duration::from_secs(60);
        let plan = create(&g, Coverage::HistoryAndReservations);
        // Tests inject the canonical prefix, which production cannot capture
        // until the canonical-frame digest exists.
        {
            let key = parse_plan_id(&plan).unwrap();
            let mut plans = g.plans.lock().unwrap();
            plans.get_mut(&key).unwrap().prefix = Some([9u8; 32]);
        }
        let (_, etag) = seal_collecting(&g, &plan, 0, vec![([4u8; 32], 3)]);
        let (s, _) = g.status(&plan).unwrap();
        let manifest = s.manifest_digest.clone().unwrap();
        // Active uploads refuse while any mutation body is live.
        let err = g
            .sweep(&plan, &etag, &manifest, &"a".repeat(32), 1)
            .unwrap_err();
        assert!(matches!(err, GcFault::Stale));
        // Grace not yet elapsed.
        let err = g
            .sweep(&plan, &etag, &manifest, &"b".repeat(32), 0)
            .unwrap_err();
        assert!(matches!(err, GcFault::GracePending));
        // Commit once the grace has passed.
        g.grace = Duration::ZERO;
        let receipt = g
            .sweep(&plan, &etag, &manifest, &"7".repeat(32), 0)
            .unwrap();
        assert_eq!(receipt.status.state, State::Done);
        // Receipt replay with the same request and the original CAS happens
        // before stale checks: even a moved epoch and active uploads do not
        // block the stored receipt.
        e.bump();
        let replay = g
            .sweep(&plan, &etag, &manifest, &"7".repeat(32), 1)
            .unwrap();
        assert_eq!(replay.status.state, State::Done);
        // A different request against the committed sweep conflicts.
        let err = g
            .sweep(&plan, &etag, &manifest, &"8".repeat(32), 0)
            .unwrap_err();
        assert!(matches!(err, GcFault::RequestConflict));
    }

    #[test]
    fn status_etag_tracks_representation_changes() {
        let (_e, g) = gc(false, false);
        let plan = create(&g, Coverage::CurrentOnly);
        let (_, collecting_etag) = g.status(&plan).unwrap();
        let inventory = vec![([1u8; 32], 3)];
        let (_, ready_etag) = seal_collecting(&g, &plan, 0, inventory);
        assert_ne!(collecting_etag, ready_etag, "state change must change ETag");
    }

    #[test]
    fn unknown_plan_is_a_404_fault_not_a_400() {
        let (_e, g) = gc(false, false);
        let unknown = {
            let digest = *blake3::hash(b"missing").as_bytes();
            hex::encode(&digest[..16])
        };
        assert!(matches!(g.status(&unknown), Err(GcFault::UnknownPlan)));
        assert!(matches!(
            g.candidates(&unknown, None, 256),
            Err(GcFault::UnknownPlan)
        ));
        assert!(matches!(
            g.upload_mark(&unknown, 0, vec![[1u8; 32]]),
            Err(GcFault::UnknownPlan)
        ));
    }

    #[test]
    fn restart_prunes_orphan_sidecars_and_never_restores_plans() {
        let root = tempfile::tempdir().unwrap();
        let epoch = Arc::new(Epoch::default());
        let g = Gc::open(
            true,
            false,
            false,
            epoch.clone(),
            Arc::new(Writers::default()),
            Some(root.path().to_path_buf()),
        )
        .unwrap();
        let plan = create(&g, Coverage::CurrentOnly);
        g.upload_mark(&plan, 0, vec![[2u8; 32]]).unwrap();
        let key = parse_plan_id(&plan).unwrap();
        let dir = g.plan_dir(&key).unwrap();
        assert!(
            dir.join("pages").join("0").exists(),
            "page sidecar is durable"
        );
        // Reopen the same root: plans are never restored from sidecars, and
        // the orphan directory is pruned at startup.
        drop(g);
        let g2 = Gc::open(
            true,
            false,
            false,
            epoch.clone(),
            Arc::new(Writers::default()),
            Some(root.path().to_path_buf()),
        )
        .unwrap();
        assert!(!dir.exists(), "orphan sidecar pruned at restart");
        assert!(matches!(g2.status(&plan), Err(GcFault::UnknownPlan)));
    }

    #[test]
    fn full_mark_page_uses_one_file_fence_and_never_counts_a_failed_write() {
        let (_e, g) = gc(true, true);
        let plan = create(&g, Coverage::CurrentOnly);
        let ids: Vec<_> = (0..MAX_MARK_IDS)
            .map(|n| {
                let mut id = [0; 32];
                id[..4].copy_from_slice(&(n as u32).to_be_bytes());
                id
            })
            .collect();
        assert!(matches!(
            g.upload_mark_with_fence(&plan, 0, ids.clone(), |file| {
                assert_eq!(file.metadata().unwrap().len(), MAX_PAGE_BYTES as u64);
                Err(io::Error::other("mark page fence failed"))
            }),
            Err(GcFault::Internal("cannot persist mark page"))
        ));
        assert_eq!(g.status(&plan).unwrap().0.marked_ids, 0);

        let mut fences = 0;
        assert!(
            g.upload_mark_with_fence(&plan, 0, ids.clone(), |file| {
                fences += 1;
                assert_eq!(file.metadata().unwrap().len(), MAX_PAGE_BYTES as u64);
                file.sync_all()
            })
            .unwrap()
        );
        assert_eq!(fences, 1);
        assert_eq!(g.status(&plan).unwrap().0.marked_ids, MAX_MARK_IDS as u64);
        assert!(
            !g.upload_mark_with_fence(&plan, 0, ids, |_| {
                panic!("committed identical retry must not fence again")
            })
            .unwrap()
        );
    }

    #[test]
    fn interrupted_page_is_adopted_only_if_identical() {
        let (_e, g) = gc(true, true);
        let plan = create(&g, Coverage::CurrentOnly);
        let key = parse_plan_id(&plan).unwrap();
        let page0 = g.plan_dir(&key).unwrap().join("pages").join("0");
        // A crash left a complete page behind (identical content): the retry
        // adopts it and the totals advance.
        fs::write(&page0, [3u8; 32]).unwrap();
        assert!(matches!(
            g.upload_mark_with_fence(&plan, 0, vec![[3u8; 32]], |_| {
                Err(io::Error::other("adoption fence failed"))
            }),
            Err(GcFault::Internal("cannot persist mark page"))
        ));
        assert_eq!(g.status(&plan).unwrap().0.marked_ids, 0);
        fs::write(&page0, [3u8; 32]).unwrap();
        assert!(g.upload_mark(&plan, 0, vec![[3u8; 32]]).unwrap());
        let (status, _) = g.status(&plan).unwrap();
        assert_eq!(status.marked_ids, 1);
        // A torn page (content differs from the submission) is removed and
        // reported as a conflict; it never becomes part of the union.
        let page1 = g.plan_dir(&key).unwrap().join("pages").join("1");
        fs::write(&page1, [4u8; 32]).unwrap();
        assert!(matches!(
            g.upload_mark(&plan, 1, vec![[5u8; 32]]),
            Err(GcFault::PageConflict)
        ));
        assert!(!page1.exists(), "torn page dropped");
        // The correct retry now succeeds.
        assert!(g.upload_mark(&plan, 1, vec![[4u8; 32]]).unwrap());
    }

    #[test]
    fn mark_and_manifest_quota_refuse_without_truncation() {
        let (_e, mut g) = gc(true, true);
        g.scratch_cap = 64; // two pages of one ID each, no manifest room
        let plan = create(&g, Coverage::CurrentOnly);
        g.upload_mark(&plan, 0, vec![[1u8; 32]]).unwrap();
        g.upload_mark(&plan, 1, vec![[2u8; 32]]).unwrap();
        // A third page would exceed the plan scratch cap.
        assert!(matches!(
            g.upload_mark(&plan, 2, vec![[3u8; 32]]),
            Err(GcFault::Quota)
        ));
        // Sealing two marked blobs plus candidates needs manifest room: the
        // empty-inventory manifest (0 bytes) fits even at cap 64... instead
        // mark a blob and let a candidate record trip the manifest cap.
        let blobs = tempfile::tempdir().unwrap();
        let name = hex::encode([9u8; 32]);
        let leaf = blobs.path().join(&name[..2]).join(&name[2..4]);
        fs::create_dir_all(&leaf).unwrap();
        fs::write(leaf.join(name), b"x").unwrap();
        let key = parse_plan_id(&plan).unwrap();
        let dir = g.plan_dir(&key).unwrap();
        let intent = SealIntent {
            plan: plan.clone(),
            pages: 2,
            ids: 2,
            mark_digest: {
                let mut h = blake3::Hasher::new();
                h.update(&[1u8; 32]);
                h.update(&[2u8; 32]);
                *h.finalize().as_bytes()
            },
            page_bytes: 64,
        };
        // The single 40-byte candidate record plus 64 page bytes breaks the
        // 64-byte cap: refuse the work and leave no scratch behind.
        let err =
            build_seal(&dir, blobs.path(), &intent, g.scratch_cap, g.mem_records).unwrap_err();
        assert!(matches!(err, GcFault::Quota));
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("manifest"))
            .collect();
        assert!(leftovers.is_empty(), "quota refusal removes its scratch");
    }

    /// M05: through-expiry status semantics. A plan that expires during
    /// collection answers the contract's `expired` fault on every mutation
    /// route while staying queryable, and a create retry with the same
    /// request id replays the same (now expired) plan rather than opening a
    /// fresh one — a lost create acknowledgment is never a definitive
    /// refusal, even through expiry.
    #[test]
    fn expired_plan_answers_expired_on_mutations_and_replays_on_create_retry() {
        // The managed pair (unit-test-only model) lets the sweep route run
        // its plan checks; on a shipped v1 store every sweep is refused
        // `sweep_disabled` before any plan check, which its own test covers.
        let (_e, g) = gc(true, true);
        let plan = create(&g, Coverage::CurrentOnly);
        let ids = vec![[1u8; 32]];
        assert!(g.upload_mark(&plan, 0, ids.clone()).unwrap());
        // Force the wall clock past the advertised expiry.
        {
            let key = parse_plan_id(&plan).unwrap();
            let mut plans = g.plans.lock().unwrap();
            plans.get_mut(&key).unwrap().expires_at = Some(wall_now() - 1);
        }
        let (s, _) = g.status(&plan).unwrap();
        assert_eq!(s.state, State::Expired);
        // Marks on the expired plan answer `expired`, not a page conflict.
        let err = g.upload_mark(&plan, 1, vec![[2u8; 32]]).unwrap_err();
        assert!(matches!(err, GcFault::Expired));
        // The recorded marks can never be sealed: the seal is expired too.
        let checked = checked(&g, 70, &"cd".repeat(32));
        let mut h = blake3::Hasher::new();
        h.update(&[1u8; 32]);
        let err = g
            .verify_seal(&plan, 1, 1, *h.finalize().as_bytes(), &checked)
            .unwrap_err();
        assert!(matches!(err, GcFault::Expired));
        // And the sweep route refuses the expired plan the same way.
        let (_, etag) = g.status(&plan).unwrap();
        let err = g
            .sweep(&plan, &etag, &"0".repeat(64), &"b1".repeat(16), 0)
            .unwrap_err();
        assert!(matches!(err, GcFault::Expired));
        // The create retry replays the same expired plan id and body.
        let outcome = g
            .create_plan(
                CreatePlan {
                    request_id: "ab".repeat(16),
                    head: 70,
                    vault_etag: "cd".repeat(32),
                    coverage: Coverage::CurrentOnly,
                },
                checked,
            )
            .unwrap();
        let CreateOutcome::Reused(s2) = outcome else {
            panic!("retry must reuse")
        };
        assert_eq!(s2.plan, plan);
        assert_eq!(s2.state, State::Expired);
    }

    /// M05: stale cleanup. A plan whose snapshot was invalidated mid-flight
    /// is terminal — it can never seal, sweep or collect again — so it must
    /// free capacity like the other terminal states: eviction at the keep
    /// horizon, sidecar removed, slot available to fresh plans. (Red at
    /// base: stale plans were never evicted and their sidecars leaked.)
    #[test]
    fn stale_plans_are_terminal_and_are_evicted_with_their_sidecars() {
        let (epoch, g) = gc(true, true);
        let plan = create(&g, Coverage::CurrentOnly);
        // The store moves while the operator is collecting; the preflight
        // goes stale and freezes the plan terminal-stale.
        epoch.bump();
        let checked = checked(&g, 70, &"cd".repeat(32));
        let err = g.verify_seal(&plan, 0, 0, [0u8; 32], &checked).unwrap_err();
        assert!(matches!(err, GcFault::Stale));
        let (s, _) = g.status(&plan).unwrap();
        assert_eq!(s.state, State::Stale);
        // Terminal for marks.
        let err = g.upload_mark(&plan, 0, vec![[3u8; 32]]).unwrap_err();
        assert!(matches!(err, GcFault::PageConflict));
        // Past the keep horizon, the next admission-time prune reclaims the
        // plan and its durable sidecar instead of leaking both.
        let dir = g.plan_dir(&parse_plan_id(&plan).unwrap()).unwrap();
        assert!(dir.join("pages").is_dir(), "sidecar durable while fresh");
        {
            let key = parse_plan_id(&plan).unwrap();
            let mut plans = g.plans.lock().unwrap();
            plans.get_mut(&key).unwrap().expires_at = Some(wall_now() - EVICT_KEEP.as_secs() - 1);
        }
        let other = create_with_id(&g, "cd", Coverage::CurrentOnly);
        assert_ne!(other, plan);
        assert!(matches!(g.status(&plan), Err(GcFault::UnknownPlan)));
        assert!(!dir.exists(), "stale sidecar pruned at eviction");
    }

    /// M05: concurrent seals and late marks. Two in-flight builds of the
    /// same plan commit exactly once — the racing commit is refused and its
    /// scratch removed — and a mark page arriving during the scan forces the
    /// commit to refuse incomplete, keeping the plan collecting so the
    /// operator re-seals against the new totals (lost-ack retry path).
    #[test]
    fn concurrent_seals_commit_exactly_once_and_late_marks_force_reseal() {
        let (_e, g) = gc(true, true);
        let plan = create(&g, Coverage::CurrentOnly);
        let ids = vec![[1u8; 32]];
        g.upload_mark(&plan, 0, ids.clone()).unwrap();
        let checked1 = checked(&g, 70, &"cd".repeat(32));
        let mut h = blake3::Hasher::new();
        h.update(&[1u8; 32]);
        let digest = *h.finalize().as_bytes();
        // Both operators pass the preflight before either commits.
        let intent = match g.verify_seal(&plan, 1, 1, digest, &checked1).unwrap() {
            SealStage::Ready(intent) => intent,
            _ => panic!("fresh plan must proceed"),
        };
        match g.verify_seal(&plan, 1, 1, digest, &checked1).unwrap() {
            SealStage::Ready(_) => {}
            _ => panic!("second preflight must proceed"),
        }
        let dir = g.seal_plan_dir(&plan).unwrap();
        let build1 = build_simple(&g, &intent);
        let build2 = build_simple(&g, &intent);
        let (s1, etag1) = g.commit_seal(&intent, build1, &checked1).unwrap();
        assert_eq!(s1.state, State::Ready);
        // The racing commit is refused and cleans its scratch.
        let err = g.commit_seal(&intent, build2, &checked1).unwrap_err();
        assert!(matches!(err, GcFault::SealConflict));
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("manifest.tmp"))
            .collect();
        assert!(leftovers.is_empty(), "racing commit removes its scratch");
        // The winner's representation is stable; the exact retry replays it.
        let (s2, etag2) = g.status(&plan).unwrap();
        assert_eq!(s2.manifest_digest, s1.manifest_digest);
        assert_eq!(etag2, etag1);
        match g.verify_seal(&plan, 1, 1, digest, &checked1).unwrap() {
            SealStage::Replayed(status, etag) => {
                assert_eq!(etag, etag1);
                assert_eq!(status.state, State::Ready);
            }
            _ => panic!("exact seal retry must replay"),
        }

        // Late marks: a page arriving during the scan makes the commit
        // refuse incomplete; the plan stays collecting and a re-seal with
        // the new totals succeeds.
        let (_e2, g2) = gc(true, false);
        let plan = create(&g2, Coverage::CurrentOnly);
        g2.upload_mark(&plan, 0, vec![[1u8; 32]]).unwrap();
        let checked2 = checked(&g2, 70, &"cd".repeat(32));
        let intent = match g2.verify_seal(&plan, 1, 1, digest, &checked2).unwrap() {
            SealStage::Ready(intent) => intent,
            _ => panic!("fresh plan must proceed"),
        };
        g2.upload_mark(&plan, 1, vec![[2u8; 32]]).unwrap();
        let build = build_simple(&g2, &intent);
        let err = g2.commit_seal(&intent, build, &checked2).unwrap_err();
        assert!(matches!(err, GcFault::Incomplete));
        let (s, _) = g2.status(&plan).unwrap();
        assert_eq!(s.state, State::Collecting);
        assert!(s.manifest_digest.is_none(), "no partial report published");
        let mut h = blake3::Hasher::new();
        h.update(&[1u8; 32]);
        h.update(&[2u8; 32]);
        let digest2 = *h.finalize().as_bytes();
        let intent2 = match g2.verify_seal(&plan, 2, 2, digest2, &checked2).unwrap() {
            SealStage::Ready(intent) => intent,
            _ => panic!("re-seal against new totals must proceed"),
        };
        let build2 = build_simple(&g2, &intent2);
        let (s3, _) = g2.commit_seal(&intent2, build2, &checked2).unwrap();
        assert_eq!(s3.state, State::Ready);
        assert_eq!(s3.marked_ids, 2);
    }

    /// Verifies a build's manifest byte-exactly against a store of `blobs`
    /// concentrated-leaf blobs of `blob_len` bytes: strictly ascending
    /// concentrated ids with their lengths, and a digest over the exact
    /// written bytes. This is what proves spills and multipass merges really
    /// produced the full inventory under the budget.
    fn check_concentrated_manifest(build: &SealBuild, bytes: &[u8], blobs: u32, blob_len: u64) {
        assert_eq!(build.candidate_ids, u64::from(blobs));
        assert_eq!(build.candidate_bytes, u64::from(blobs) * blob_len);
        assert_eq!(bytes.len(), 40 * blobs as usize);
        assert_eq!(*blake3::hash(bytes).as_bytes(), build.manifest_digest);
        for (n, rec) in bytes.as_chunks::<40>().0.iter().enumerate() {
            let mut expected_id = [0u8; 32];
            expected_id[28..].copy_from_slice(&(n as u32).to_be_bytes());
            assert_eq!(&rec[..32], &expected_id, "strictly ordered ids");
            assert_eq!(&rec[32..], &blob_len.to_be_bytes());
        }
    }

    #[test]
    fn completed_build_cleanup_and_postflight_failure_release_scratch() {
        let (_e, g) = gc(true, true);
        let plan = create(&g, Coverage::CurrentOnly);
        let snap = checked(&g, 70, &"cd".repeat(32));
        let intent = match g.verify_seal(&plan, 0, 0, empty_digest(), &snap).unwrap() {
            SealStage::Ready(intent) => intent,
            _ => panic!("expected build"),
        };
        let lease = g.begin_inventory_build(&plan).unwrap();
        let build = build_simple(&g, &intent);
        let tmp = build.tmp.clone();
        assert!(tmp.exists());
        assert!(matches!(g.begin_inventory_build(&plan), Err(GcFault::Busy)));
        // Dropping the completed result models cancellation during postflight.
        drop(build);
        assert!(!tmp.exists());
        drop(lease);
        assert_eq!(g.inventory.usage(), UsageSnapshot::default());

        let lease = g.begin_inventory_build(&plan).unwrap();
        let build = build_simple(&g, &intent);
        let tmp = build.tmp.clone();
        let stale = checked(&g, 71, &"cd".repeat(32));
        assert!(matches!(
            g.commit_seal(&intent, build, &stale),
            Err(GcFault::Stale)
        ));
        assert!(!tmp.exists());
        drop(lease);
        assert_eq!(g.inventory.usage(), UsageSnapshot::default());
    }

    /// M05: one live build per plan. A duplicate admission (a lost-ack retry
    /// while the first build is still running) is retriable-busy, and the
    /// slot frees exactly once when the lease drops. The lease — not the
    /// HTTP request — owns the slot, because the blocking stage outlives a
    /// cancelled handler.
    #[test]
    fn same_plan_duplicate_build_is_busy_until_the_lease_releases() {
        let (_e, g) = gc(true, true);
        let plan = create(&g, Coverage::CurrentOnly);
        // A second plan identity (admission parses and guards the id; the
        // HTTP preflight's plan-state validation is covered elsewhere, and
        // the one-open-plan admission rule makes a second collecting plan
        // unreachable through the API — exactly why the same-plan duplicate
        // is the racing shape in production).
        let other = "ff".repeat(16);
        let lease = g.begin_inventory_build(&plan).unwrap();
        // Same plan: Busy. A different plan still admits against another
        // worker slot, then frees exactly its own reservation.
        assert!(matches!(g.begin_inventory_build(&plan), Err(GcFault::Busy)));
        let other_lease = g.begin_inventory_build(&other).unwrap();
        assert_eq!(g.inventory.usage().workers, 2);
        drop(other_lease);
        assert_eq!(g.inventory.usage().workers, 1);
        drop(lease);
        assert_eq!(g.inventory.usage(), UsageSnapshot::default());
        // The freed plan slot is reusable immediately.
        let rebind = g.begin_inventory_build(&plan).unwrap();
        assert_eq!(g.inventory.usage().workers, 1);
        drop(rebind);
        assert_eq!(g.inventory.usage(), UsageSnapshot::default());
    }

    /// M05: the aggregate inventory budget bounds concurrent seal builds.
    /// Five real HTTP-shaped admissions (preflight → budget → blocking
    /// `build_seal` in a `storage_job` closure) race for two worker slots on
    /// a disposable concentrated-leaf store; every admitted build spills
    /// 4096 records into runs and merges them under the per-plan
    /// cap, so the aggregate worker/scratch/FD/RAM reservations are
    /// exercised for real. Contention: pending admissions are typed-refused
    /// while the budget is exactly saturated. Cancellation: the handler's
    /// `AbortOnDropHandle` is dropped while its closure runs gate-blocked —
    /// the lease must stay held by the running work, the build must still
    /// complete byte-exactly, and its slot must free only at completion.
    /// Release: freed slots feed pending admissions, and after all five
    /// builds resolve the budget is exactly empty again. A sampler measures
    /// the on-disk concentrated-leaf scratch peak of simultaneous builds and
    /// asserts it never leaves the aggregate cap.
    #[tokio::test]
    async fn concurrent_inventory_budget_is_bounded() {
        const BLOBS: u32 = 4096;
        const BLOB_LEN: u64 = 8;
        const WORKERS: usize = 2;
        const ATTEMPTS: usize = 5;

        // Disposable store: every id lands in shard 00/leaf 00, so one
        // 2000-record chunks force multiple runs and buffer-boundary refills.
        let data = tempfile::tempdir().unwrap();
        let blobs_root = data.path().join("blobs");
        fs::create_dir_all(&blobs_root).unwrap();
        for n in (0..BLOBS).rev() {
            let mut id = [0u8; 32];
            id[28..].copy_from_slice(&n.to_be_bytes());
            let name = hex::encode(id);
            let leaf = blobs_root.join(&name[..2]).join(&name[2..4]);
            fs::create_dir_all(&leaf).unwrap();
            fs::write(leaf.join(&name), vec![0u8; BLOB_LEN as usize]).unwrap();
        }

        let (_e, mut g) = gc(true, true);
        // The enumeration (40·BLOBS bytes of runs) and the manifest both
        // live under the cap, peaking near twice the inventory size during
        // the final merge; the budget admits exactly WORKERS of those.
        g.scratch_cap = 512 * 1024;
        g.mem_records = 2000;
        let cap = g.scratch_cap;
        let per_build_mem = inventory_mem_per_build(g.mem_records);
        g.inventory = Arc::new(InventoryBudget::new(InventoryLimits {
            workers: WORKERS,
            scratch_bytes: WORKERS as u64 * cap,
            fds: WORKERS * FD_PER_BUILD,
            mem_bytes: WORKERS as u64 * per_build_mem,
        }));
        let g = Arc::new(g);
        let mem_records = g.mem_records();

        // Two buildable plan identities: one real collecting plan, and one
        // synthetic plan id with its own sidecar dir (the HTTP preflight's
        // state validation is covered by the other seal tests; this seam is
        // budget admission + build). Three of the five racers target the
        // first plan, so contention bites both on the per-plan guard and on
        // the aggregate worker cap, and the two admitted builds (different
        // plans) really enumerate simultaneously for the peak sampler.
        let first = create_with_id(&g, "ab", Coverage::CurrentOnly);
        let second = "ff".repeat(16);
        let second_dir = g.plan_dir(&parse_plan_id(&second).unwrap()).unwrap();
        fs::create_dir_all(&second_dir).unwrap();
        let plans: Vec<String> = (0..ATTEMPTS)
            .map(|i| {
                if i % 2 == 0 {
                    first.clone()
                } else {
                    second.clone()
                }
            })
            .collect();
        let plan_dirs: Vec<PathBuf> = plans
            .iter()
            .map(|p| {
                let dir = g.plan_dir(&parse_plan_id(p).unwrap()).unwrap();
                if p == &second {
                    fs::create_dir_all(&dir).unwrap();
                }
                dir
            })
            .collect();
        let intents: Vec<SealIntent> = plans
            .iter()
            .map(|p| SealIntent {
                plan: p.clone(),
                pages: 0,
                ids: 0,
                mark_digest: empty_digest(),
                page_bytes: 0,
            })
            .collect();

        let (started_tx, mut started_rx) = tokio::sync::mpsc::channel(8);
        let (results_tx, mut results_rx) = tokio::sync::mpsc::channel(8);
        let (handles_tx, mut handles_rx) = tokio::sync::mpsc::channel(8);
        let gates: Vec<Arc<AtomicBool>> = (0..ATTEMPTS)
            .map(|_| Arc::new(AtomicBool::new(false)))
            .collect();
        let refusals: Vec<Arc<AtomicUsize>> = (0..ATTEMPTS)
            .map(|_| Arc::new(AtomicUsize::new(0)))
            .collect();

        // A bounded liveness wait: polls until a deterministic condition
        // holds, failing by assertion if it never does.
        async fn wait_until(what: &'static str, cond: impl Fn() -> bool) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !cond() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "condition not reached in time: {what}"
                );
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
        }

        // Samples the on-disk scratch of every live build (spilled runs and
        // manifest temporaries) while builds run. Distinct dirs only: three
        // racers share the first plan's sidecar.
        let stop = Arc::new(AtomicBool::new(false));
        let sampler = {
            let (dirs, stop) = (
                {
                    let mut dirs = plan_dirs.clone();
                    dirs.sort();
                    dirs.dedup();
                    dirs
                },
                Arc::clone(&stop),
            );
            tokio::task::spawn_blocking(move || {
                let mut peak = 0u64;
                while !stop.load(Ordering::SeqCst) {
                    let mut total = 0u64;
                    for dir in &dirs {
                        if let Ok(entries) = fs::read_dir(dir.join("inventory")) {
                            for e in entries.flatten() {
                                total += e.metadata().map(|m| m.len()).unwrap_or(0);
                            }
                        }
                        if let Ok(entries) = fs::read_dir(dir) {
                            for e in entries.flatten() {
                                if e.file_name().to_string_lossy().starts_with("manifest.tmp.") {
                                    total += e.metadata().map(|m| m.len()).unwrap_or(0);
                                }
                            }
                        }
                    }
                    peak = peak.max(total);
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                peak
            })
        };

        // Five HTTP-shaped seal handlers racing for the budget.
        let mut tasks = Vec::new();
        for i in 0..ATTEMPTS {
            let (g, plan, plan_dir, intent, gate, refusal, started, results, handles) = (
                Arc::clone(&g),
                plans[i].clone(),
                plan_dirs[i].clone(),
                intents[i].clone(),
                Arc::clone(&gates[i]),
                Arc::clone(&refusals[i]),
                started_tx.clone(),
                results_tx.clone(),
                handles_tx.clone(),
            );
            let blobs_root = blobs_root.clone();
            let index = i;
            tasks.push(tokio::spawn(async move {
                // Exactly the seal handler's admission loop: typed,
                // retriable refusals under real contention, then one lease
                // moving into one blocking closure.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                let lease = loop {
                    match g.begin_inventory_build(&plan) {
                        Ok(lease) => break lease,
                        Err(GcFault::Busy) | Err(GcFault::Quota) => {
                            refusal.fetch_add(1, Ordering::SeqCst);
                            assert!(
                                std::time::Instant::now() < deadline,
                                "admission never succeeded for {plan}"
                            );
                            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                        }
                        Err(e) => panic!("unexpected budget-independent refusal: {e}"),
                    }
                };
                let handle = crate::storage_job(move || {
                    let _lease = lease; // held for the whole build, past cancellation
                    started.blocking_send(index).ok();
                    let gate_deadline =
                        std::time::Instant::now() + std::time::Duration::from_secs(60);
                    while !gate.load(Ordering::SeqCst) {
                        assert!(
                            std::time::Instant::now() < gate_deadline,
                            "gate never opened for {plan}"
                        );
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    let outcome = build_seal(&plan_dir, &blobs_root, &intent, cap, mem_records)
                        .map(|build| {
                            // Read the manifest for the byte-exact check
                            // and remove the tmp inside the closure, so
                            // no stale scratch outlives the build and the
                            // sampler only ever sees live scratch (the
                            // plan guard keeps any later build of this
                            // plan from overlapping the file).
                            let bytes = fs::read(&build.tmp).expect("manifest readable");
                            fs::remove_file(&build.tmp).expect("manifest removable");
                            (build, bytes)
                        });
                    results.blocking_send((index, outcome)).ok();
                });
                handles.send((i, handle)).await.ok();
            }));
        }

        // Two builds fit: both closures run (gate-blocked) and the budget is
        // exactly saturated by their reservations. They are necessarily on
        // different plans: the per-plan guard refuses a same-plan duplicate
        // while the first build is live.
        let mut started = Vec::new();
        for _ in 0..WORKERS {
            started.push(started_rx.recv().await.expect("two builds must start"));
        }
        wait_until("budget saturated by two live builds", || {
            g.inventory.usage().workers == WORKERS
        })
        .await;
        let saturated = UsageSnapshot {
            workers: WORKERS,
            scratch: WORKERS as u64 * cap,
            fds: WORKERS * FD_PER_BUILD,
            mem: WORKERS as u64 * per_build_mem,
        };
        assert_eq!(g.inventory.usage(), saturated);

        // Real contention: while the gates stay shut no build can finish, so
        // nothing can release; every pending admission is typed-refused.
        let started_set: HashSet<usize> = started.iter().copied().collect();
        wait_until("every pending admission was refused", || {
            (0..ATTEMPTS)
                .filter(|i| !started_set.contains(i))
                .all(|i| refusals[i].load(Ordering::SeqCst) > 0)
        })
        .await;

        // HTTP cancellation: the handler's handle is dropped while its
        // closure runs gate-blocked. A running blocking closure cannot be
        // aborted, so the lease must stay held by the work itself — neither
        // stranded (unaccounted) nor prematurely freed.
        let cancelled_index = started[0];
        let cancelled_plan = plans[cancelled_index].clone();
        let mut kept_handles = Vec::new();
        let mut handles_seen = 0usize;
        loop {
            let (i, handle) = handles_rx.recv().await.expect("admitted handlers report");
            handles_seen += 1;
            if i == cancelled_index {
                drop(handle);
                break;
            }
            kept_handles.push(handle);
        }
        for _ in 0..20 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            assert_eq!(
                g.inventory.usage(),
                saturated,
                "cancelled handler's lease must stay held by its closure"
            );
        }

        // The cancelled request's build still completes byte-exactly.
        gates[cancelled_index].store(true, Ordering::SeqCst);
        let (done, outcome) = results_rx.recv().await.expect("detached build completes");
        assert_eq!(done, cancelled_index);
        let (build, manifest) = outcome.expect("build succeeds despite cancellation");
        check_concentrated_manifest(&build, &manifest, BLOBS, BLOB_LEN);
        let manifest_digest = build.manifest_digest;
        drop(build);
        // Release happens exactly at closure completion.
        wait_until("cancelled build's lease released at completion", || {
            g.inventory.usage().workers == WORKERS - 1
        })
        .await;

        // The second admitted build resolves the same way; its freed slot
        // feeds the next pending admission, which re-saturates the budget.
        let other_index = started[1];
        gates[other_index].store(true, Ordering::SeqCst);
        let (done, outcome) = results_rx.recv().await.expect("second build completes");
        assert_eq!(done, other_index);
        let (build, manifest) = outcome.expect("second build succeeds");
        check_concentrated_manifest(&build, &manifest, BLOBS, BLOB_LEN);
        assert_eq!(build.manifest_digest, manifest_digest, "same store state");
        drop(build);
        let third = started_rx
            .recv()
            .await
            .expect("a freed slot admits pending work");
        assert!(!started_set.contains(&third), "a pending plan was admitted");
        wait_until("budget re-saturated after release", || {
            g.inventory.usage() == saturated
        })
        .await;

        // Drain everything: the remaining plans flow through the two slots.
        for gate in &gates {
            gate.store(true, Ordering::SeqCst);
        }
        for _ in WORKERS..ATTEMPTS {
            let (_, outcome) = results_rx.recv().await.expect("drained build");
            let (build, manifest) = outcome.expect("drained build succeeds");
            check_concentrated_manifest(&build, &manifest, BLOBS, BLOB_LEN);
            assert_eq!(build.manifest_digest, manifest_digest, "same store state");
            drop(build);
        }
        // Every racer eventually reported its handle; dropping the rest is
        // safe, their closures are already complete.
        while handles_seen < ATTEMPTS {
            let (_, handle) = handles_rx.recv().await.expect("all handlers report");
            handles_seen += 1;
            kept_handles.push(handle);
        }
        drop(kept_handles);
        for task in tasks {
            task.await.expect("handler task completes");
        }

        // Final release: exactly empty, and a fresh admission still works.
        wait_until("budget exactly empty after all builds", || {
            g.inventory.usage() == UsageSnapshot::default()
        })
        .await;
        assert_eq!(g.inventory.usage(), UsageSnapshot::default());
        let fresh = g.begin_inventory_build(&cancelled_plan).unwrap();
        assert_eq!(g.inventory.usage().workers, 1);
        drop(fresh);
        assert_eq!(g.inventory.usage(), UsageSnapshot::default());

        // Stop the sampler: its measured concentrated-leaf peak of both
        // simultaneous builds never left the aggregate cap.
        stop.store(true, Ordering::SeqCst);
        let sampled_peak = sampler.await.expect("sampler completes");
        assert!(
            sampled_peak <= WORKERS as u64 * cap,
            "sampled aggregate scratch peak {sampled_peak} exceeded the aggregate cap"
        );

        // Every plan's enumeration scratch and manifest temporary were
        // removed by its build.
        for dir in &plan_dirs {
            assert!(!dir.join("inventory").exists(), "no scratch left behind");
            let leftovers: Vec<_> = fs::read_dir(dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().starts_with("manifest.tmp"))
                .collect();
            assert!(leftovers.is_empty(), "no manifest temporary left behind");
        }
        // And the refusals were real, not incidental.
        let total_refusals: usize = refusals.iter().map(|r| r.load(Ordering::SeqCst)).sum();
        assert!(
            total_refusals >= ATTEMPTS - WORKERS,
            "contention must have produced typed refusals"
        );
    }

    /// M05: corrupt sidecars. A bit-rotten mark page refuses the seal as an
    /// internal fault before anything is published, leaves the plan
    /// collecting (never a wrong state transition), and removes its scratch.
    #[test]
    fn corrupt_mark_page_refuses_without_publishing_or_state_change() {
        let (_e, g) = gc(true, false);
        let plan = create(&g, Coverage::CurrentOnly);
        let ids = vec![[1u8; 32], [2u8; 32]];
        g.upload_mark(&plan, 0, ids.clone()).unwrap();
        let key = parse_plan_id(&plan).unwrap();
        let page = g.plan_dir(&key).unwrap().join("pages").join("0");
        let mut bytes = fs::read(&page).unwrap();
        bytes.truncate(bytes.len() - 1); // 63 bytes: not a multiple of 32
        fs::write(&page, &bytes).unwrap();
        let checked = checked(&g, 70, &"cd".repeat(32));
        let mut h = blake3::Hasher::new();
        for id in &ids {
            h.update(id);
        }
        let digest = *h.finalize().as_bytes();
        let intent = match g.verify_seal(&plan, 1, 2, digest, &checked).unwrap() {
            SealStage::Ready(intent) => intent,
            _ => panic!("fresh plan must proceed"),
        };
        // Preflight checks totals only; the blocking stage verifies the
        // durable page bytes against the declared digest.
        let dir = g.seal_plan_dir(&plan).unwrap();
        let err = build_seal(
            &dir,
            dir.as_path(),
            &intent,
            g.scratch_cap(),
            g.mem_records(),
        )
        .unwrap_err();
        assert!(matches!(err, GcFault::Internal(m) if m == "corrupt mark page"));
        assert!(!dir.join("manifest").exists(), "nothing published");
        let (s, _) = g.status(&plan).unwrap();
        assert_eq!(s.state, State::Collecting, "no wrong state transition");
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                let name = e.file_name();
                let n = name.to_string_lossy();
                n.starts_with("manifest.tmp") || n == "inventory"
            })
            .collect();
        assert!(leftovers.is_empty(), "refusal removes its scratch");
    }

    #[test]
    fn plan_table_is_bounded_and_expired_plans_free_their_slot() {
        let (_e, g) = gc(true, true);
        // Fill the table with terminal (expired) plans.
        let mut ids = Vec::new();
        for i in 0..MAX_PLANS + 2 {
            let plan = create_with_id(&g, &format!("{:02x}", i), Coverage::CurrentOnly);
            let key = parse_plan_id(&plan).unwrap();
            ids.push(plan);
            let mut plans = g.plans.lock().unwrap();
            plans.get_mut(&key).unwrap().expires_at = Some(wall_now() - 100 + i as u64);
        }
        // The bound never makes a valid plan wait: expired plans are evicted
        // (with their sidecars) and the creation succeeds.
        let extra = create_with_id(&g, "ff", Coverage::CurrentOnly);
        let key = parse_plan_id(&extra).unwrap();
        let plans = g.plans.lock().unwrap();
        assert!(plans.contains_key(&key));
        assert!(plans.len() <= MAX_PLANS, "table stays bounded");
        // The oldest plans were evicted; the newest expired plan survives as
        // a terminal state and its sidecar is gone only after the horizon.
        drop(plans);
        let (status, _) = g.status(&ids[ids.len() - 1]).unwrap();
        assert_eq!(status.state, State::Expired);
    }

    #[test]
    fn candidates_are_served_from_the_durable_manifest() {
        let (_e, g) = gc(true, true);
        let plan = create(&g, Coverage::HistoryAndReservations);
        let mut marks = Vec::new();
        // Two pages so the mark stream crosses page files.
        let a = [1u8; 32];
        let b = [2u8; 32];
        g.upload_mark(&plan, 0, vec![a]).unwrap();
        g.upload_mark(&plan, 1, vec![b]).unwrap();
        marks.push((a, 1));
        marks.push((b, 1));
        // Candidates 3, 4 and 5 (ids 1 and 2 are marked).
        let inventory = vec![
            ([1u8; 32], 10),
            ([2u8; 32], 20),
            ([3u8; 32], 30),
            ([4u8; 32], 40),
            ([5u8; 32], 50),
        ];
        let (_, etag) = seal_collecting(&g, &plan, 2, inventory);
        let (status, _) = g.status(&plan).unwrap();
        assert_eq!(status.candidate_ids, 3);
        let key = parse_plan_id(&plan).unwrap();
        let manifest = g.plan_dir(&key).unwrap().join("manifest");
        assert_eq!(fs::metadata(&manifest).unwrap().len(), 3 * 40);
        // Paginate the disk manifest.
        let page = g.candidates(&plan, None, 2).unwrap();
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.items[0].0, [3u8; 32]);
        assert_eq!(page.items[0].1, 30);
        let page2 = g.candidates(&plan, page.next, 10).unwrap();
        assert_eq!(page2.items.len(), 1);
        assert_eq!(page2.items[0].0, [5u8; 32]);
        assert_eq!(page2.next, None);
        // A cursor before the first candidate yields all of them.
        let page3 = g.candidates(&plan, Some([2u8; 32]), 10).unwrap();
        assert_eq!(page3.items.len(), 3);
        let _ = etag;
    }

    #[test]
    fn corrupt_manifest_is_an_internal_fault() {
        let (_e, g) = gc(true, true);
        let plan = create(&g, Coverage::CurrentOnly);
        let (_, _) = seal_collecting(&g, &plan, 0, vec![([1u8; 32], 5)]);
        let key = parse_plan_id(&plan).unwrap();
        let manifest = g.plan_dir(&key).unwrap().join("manifest");
        // Truncate one record: reads must fail loudly, not silently shrink.
        let len = fs::metadata(&manifest).unwrap().len();
        fs::write(&manifest, vec![0u8; (len - 1) as usize]).unwrap();
        assert!(matches!(
            g.candidates(&plan, None, 10),
            Err(GcFault::Internal("corrupt manifest"))
        ));
    }

    /// S03: one synthetic interleaving of the disposable managed model —
    /// reservations coverage, an unmarked orphan upload, overwrite history
    /// simulated by epoch generations, idempotent page reuse, one-open-plan
    /// admission, ABA sweep refusals, and restart invalidation — checked
    /// against a generation-tagged oracle. No real deletion happens anywhere:
    /// the sweep transition only records a receipt, and the inventory is
    /// synthetic.
    #[test]
    fn managed_model_interleaving_generation_oracle() {
        let (epoch, g) = gc(true, true);
        let mut generation = epoch.get(); // oracle tag of the store history

        // Generation 0: open a reservations-coverage plan and capture its
        // certified prefix (injectable only in this synthetic model).
        let plan = create(&g, Coverage::HistoryAndReservations);
        {
            let key = parse_plan_id(&plan).unwrap();
            let mut plans = g.plans.lock().unwrap();
            plans.get_mut(&key).unwrap().prefix = Some([7u8; 32]);
        }
        let (b1, b2, orphan) = ([1u8; 32], [2u8; 32], [9u8; 32]);
        // Marks: missing/reuse interleaving. The identical retry of page 0
        // is reuse without change; different bytes under the same page
        // number conflict; the next page must continue lexicographically.
        assert!(g.upload_mark(&plan, 0, vec![b1, b2]).unwrap());
        assert!(!g.upload_mark(&plan, 0, vec![b1, b2]).unwrap());
        let conflict = g.upload_mark(&plan, 0, vec![b1, orphan]).unwrap_err();
        assert!(matches!(conflict, GcFault::PageConflict));
        let conflict = g.upload_mark(&plan, 1, vec![[0u8; 32]]).unwrap_err();
        assert!(matches!(conflict, GcFault::PageConflict));
        assert!(g.upload_mark(&plan, 1, vec![[3u8; 32]]).unwrap());

        // Seal on the plan's own generation. The retained union is the mark
        // pages; the manifest candidates are the inventory entries NOT in
        // that union, so the unmarked orphan upload is the candidate and the
        // marked (retained) blobs never appear.
        let (status, etag) = seal_collecting(&g, &plan, 2, vec![(b1, 4), (b2, 5), (orphan, 6)]);
        assert_eq!(status.state, State::Ready);
        assert_eq!(status.marked_ids, 3);
        assert_eq!(status.candidate_ids, 1);
        let manifest = status.manifest_digest.clone().unwrap();
        let page = g.candidates(&plan, None, 10).unwrap();
        assert_eq!(page.items, vec![(orphan, 6)]);

        // Overwrite history moves the store (generation +1): a create whose
        // snapshot was read before the move is refused before any plan row
        // can exist.
        let stale_snapshot = checked(&g, 71, &"cd".repeat(32));
        epoch.bump();
        generation += 1;
        let err = g
            .create_plan(
                CreatePlan {
                    request_id: "bb".repeat(16),
                    head: 71,
                    vault_etag: "cd".repeat(32),
                    coverage: Coverage::HistoryAndReservations,
                },
                stale_snapshot,
            )
            .unwrap_err();
        assert!(matches!(err, GcFault::SnapshotStale));

        // The ready plan refuses to sweep while the store is one generation
        // ahead of the plan snapshot: the epoch ABA is a stale refusal even
        // with a byte-exact manifest digest and a certified prefix. A
        // different request id never changes that verdict, and no receipt
        // is recorded for either attempt.
        for request in ["10", "11"] {
            let err = g
                .sweep(&plan, &etag, &manifest, &request.repeat(16), 0)
                .unwrap_err();
            assert!(matches!(err, GcFault::Stale), "epoch ABA must refuse");
        }

        // One open plan per vault: while the previous generation's plan is
        // still Ready, a coherent create is refused as busy — capacity is
        // not freed by a plan the store has moved past.
        let coherent = checked(&g, 71, &"cd".repeat(32));
        let err = g
            .create_plan(
                CreatePlan {
                    request_id: "cc".repeat(16),
                    head: 71,
                    vault_etag: "cd".repeat(32),
                    coverage: Coverage::HistoryAndReservations,
                },
                coherent,
            )
            .unwrap_err();
        assert!(matches!(err, GcFault::Busy));

        // Restart invalidation: plans are never restored from sidecars and
        // orphan sidecars are pruned at open. The store incarnation changes,
        // so every previous plan id becomes unknown and the one-open-plan
        // slot is freed only by losing the plan entirely.
        let old_dir = g.plan_dir(&parse_plan_id(&plan).unwrap()).unwrap();
        assert!(old_dir.join("manifest").exists(), "sealed sidecar durable");
        drop(g);
        let g2 = Gc::open(
            true,
            true,
            true,
            epoch.clone(),
            Arc::new(Writers::default()),
            Some(old_dir.parent().unwrap().to_path_buf()),
        )
        .unwrap();
        assert!(!old_dir.exists(), "orphan sidecars pruned at restart");
        assert!(matches!(g2.status(&plan), Err(GcFault::UnknownPlan)));
        // The restart is a new incarnation: a receipt committed before it
        // could never be replayed across incarnations.
        assert!(!g2.incarnation.is_empty());
        let _ = generation; // oracle tag tracked across the interleaving

        // A plan-only deployment (the shipped reality) refuses the sweep
        // transition for every generation, however perfect the marks.
        let (_e3, g3) = gc(true, false);
        let plan3 = create(&g3, Coverage::HistoryAndReservations);
        let (_, etag3) = seal_collecting(&g3, &plan3, 0, vec![(b1, 1)]);
        let (s3, _) = g3.status(&plan3).unwrap();
        let err = g3
            .sweep(
                &plan3,
                &etag3,
                &s3.manifest_digest.unwrap(),
                &"12".repeat(16),
                0,
            )
            .unwrap_err();
        assert!(matches!(err, GcFault::SweepDisabled));
    }

    /// S03: pins, restore, grace and durable receipts/ABA joined into the
    /// generation-tagged synthetic oracle. Pins and restores are synthetic
    /// operator-side sets — the report engine only ever sees marks and the
    /// synthetic inventory, and the sweep transition still never removes
    /// anything on this release. The oracle checks the boundary semantics a
    /// managed implementation must keep: reports are frozen per-plan
    /// snapshots (pins are sweep-time policy, not report-time filtering),
    /// grace is measured from the durable seal with expiry strictly beyond
    /// it, restored content stays a candidate (reports are never deletion
    /// lists), receipts replay within one incarnation through later
    /// mutations and active uploads, and restart invalidates every plan and
    /// receipt.
    #[test]
    fn managed_model_pins_restore_grace_and_receipts_oracle() {
        let (epoch, mut g) = gc(true, true);
        let mut generation = epoch.get();
        g.grace = Duration::from_secs(60); // shrinkable in the synthetic model

        let (pinned, restored, orphan, retained) = ([5u8; 32], [6u8; 32], [7u8; 32], [8u8; 32]);

        // Generation 0: the operator pins `pinned` and marks only
        // `retained`. The report engine sees marks, not pins: an unmarked
        // pinned blob is a candidate in the frozen report — pin enforcement
        // is sweep-time policy, and v1 refuses sweeps.
        let plan = create_with_id(&g, "a1", Coverage::HistoryAndReservations);
        {
            let key = parse_plan_id(&plan).unwrap();
            let mut plans = g.plans.lock().unwrap();
            plans.get_mut(&key).unwrap().prefix = Some([7u8; 32]);
        }
        g.upload_mark(&plan, 0, vec![retained]).unwrap();
        let inventory = vec![(pinned, 1), (restored, 2), (orphan, 3), (retained, 4)];
        let (status, etag) = seal_collecting(&g, &plan, 1, inventory.clone());
        assert_eq!(status.candidate_ids, 3);
        let manifest = status.manifest_digest.clone().unwrap();
        let page = g.candidates(&plan, None, 10).unwrap();
        assert_eq!(page.items, vec![(pinned, 1), (restored, 2), (orphan, 3)]);

        // The report is a frozen snapshot: re-reading it and its ETag is
        // stable, and nothing the operator does afterwards changes the
        // already-sealed manifest.
        let page2 = g.candidates(&plan, None, 10).unwrap();
        assert_eq!(page2.items, page.items);
        let (s2, etag2) = g.status(&plan).unwrap();
        assert_eq!(etag, etag2);
        assert_eq!(s2.manifest_digest.as_deref(), Some(manifest.as_str()));

        // Grace is measured from the durable seal, not the sweep attempt,
        // and expiry stays strictly beyond grace: the plan is eligible
        // before it can ever expire.
        let not_before = s2.not_before.unwrap();
        let expires_at = s2.expires_at.unwrap();
        assert!(
            expires_at > not_before,
            "expiry strictly beyond the grace window"
        );
        assert_eq!(
            expires_at - not_before,
            SEAL_EXPIRY.as_secs() - g.grace.as_secs(),
            "sealed expiry is the contract window past grace"
        );
        assert!(SEAL_EXPIRY > GRACE, "default expiry outlives default grace");
        let err = g
            .sweep(&plan, &etag, &manifest, &"21".repeat(16), 0)
            .unwrap_err();
        assert!(matches!(err, GcFault::GracePending));

        // Restore as a store mutation: generation +1. The restore moves the
        // store — the ready plan can never sweep across it (epoch ABA),
        // yet its frozen report stays queryable and the restored blob is
        // untouched: the report was never a deletion list.
        epoch.bump();
        generation += 1;
        let err = g
            .sweep(&plan, &etag, &manifest, &"22".repeat(16), 0)
            .unwrap_err();
        assert!(matches!(err, GcFault::Stale));
        let page3 = g.candidates(&plan, None, 10).unwrap();
        assert_eq!(page3.items, page.items, "report survives the restore");

        // The ABA-blocked plan is abandoned and expires; expired plans free
        // the open-plan slot, so the next generation can open its own plan.
        {
            let key = parse_plan_id(&plan).unwrap();
            let mut plans = g.plans.lock().unwrap();
            plans.get_mut(&key).unwrap().expires_at = Some(wall_now() - 1);
        }
        let (s4, _) = g.status(&plan).unwrap();
        assert_eq!(s4.state, State::Expired);

        // Next generation: a fresh plan inventories the same content (the
        // restored blob is present again) and marks do not leak across
        // plans — with no marks at all, every blob is a candidate, pins
        // included. The report remains advisory on every generation.
        let plan2 = create_with_id(&g, "a2", Coverage::HistoryAndReservations);
        {
            let key = parse_plan_id(&plan2).unwrap();
            let mut plans = g.plans.lock().unwrap();
            plans.get_mut(&key).unwrap().prefix = Some([7u8; 32]);
        }
        let (status2, etag3) = seal_collecting(&g, &plan2, 0, inventory);
        assert_eq!(status2.candidate_ids, 4);
        let manifest2 = status2.manifest_digest.clone().unwrap();
        let page4 = g.candidates(&plan2, None, 10).unwrap();
        assert_eq!(
            page4.items,
            vec![(pinned, 1), (restored, 2), (orphan, 3), (retained, 4)]
        );

        // Grace elapsed (shrink to zero): commit the sweep. Nothing is
        // removed anywhere — the transition only records a receipt and the
        // manifest and candidates remain readable.
        g.grace = Duration::ZERO;
        let receipt = g
            .sweep(&plan2, &etag3, &manifest2, &"23".repeat(16), 0)
            .unwrap();
        assert_eq!(receipt.status.state, State::Done);
        let page5 = g.candidates(&plan2, None, 10).unwrap();
        assert_eq!(page5.items.len(), 4, "the sweep transition removes nothing");

        // Durable receipts/ABA: the receipt replays through later store
        // mutations (generation +1 again) and active uploads with the
        // original CAS; a different request id against the committed
        // receipt conflicts without invalidating it.
        epoch.bump();
        generation += 1;
        let replay = g
            .sweep(&plan2, &etag3, &manifest2, &"23".repeat(16), 3)
            .unwrap();
        assert_eq!(replay.etag, receipt.etag);
        assert_eq!(replay.status.state, State::Done);
        let err = g
            .sweep(&plan2, &etag3, &manifest2, &"24".repeat(16), 0)
            .unwrap_err();
        assert!(matches!(err, GcFault::RequestConflict));
        let (s5, _) = g.status(&plan2).unwrap();
        assert_eq!(s5.state, State::Done, "conflicts never invalidate receipts");

        // Restart: plans and receipts never survive an incarnation change
        // (explicit contract), and orphan sidecars are pruned at open.
        let old_dir = g.plan_dir(&parse_plan_id(&plan2).unwrap()).unwrap();
        assert!(old_dir.join("manifest").exists(), "sealed sidecar durable");
        drop(g);
        let g2 = Gc::open(
            true,
            true,
            true,
            epoch.clone(),
            Arc::new(Writers::default()),
            Some(old_dir.parent().unwrap().to_path_buf()),
        )
        .unwrap();
        assert!(!old_dir.exists(), "orphan sidecars pruned at restart");
        assert!(matches!(g2.status(&plan2), Err(GcFault::UnknownPlan)));
        assert!(matches!(g2.status(&plan), Err(GcFault::UnknownPlan)));
        let _ = generation;
    }
}
