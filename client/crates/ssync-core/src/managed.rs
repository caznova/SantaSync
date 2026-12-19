//! Client surface for an opt-in managed store (wire contract §11): staging
//! one immutable value under a reservation, its exact confirmation, the
//! two-step sweep (the look-only sealed preview, then the separate
//! confirmation that reclaims through the sweep route), and the encrypted
//! pending journal that reconciles an interrupted flow across a restart.
//! Everything here is built on the tested `ssync-net` managed methods; a
//! legacy v1 server (the bare unknown-route `not_found`) is a typed
//! `Unsupported` outcome, never an error that leaks into the sync vault
//! paths, which this module never touches.

use super::*;
use ssync_net::MAX_MANAGED_CONTENT;

/// The encrypted pending-request journal next to which nothing else lives.
const PENDING_DB: &str = "pending.db";
/// Key-derivation domain for the pending journal (see `pending_key`).
const PENDING_KEY_DOMAIN: &str = "ssync/managed-pending/v1";
/// One reconcile pass settles at most this many pending rows; the rest wait
/// for the next call, like one sweep manifest or receipt.
const RECONCILE_BATCH: usize = ssync_net::MAX_MANAGED_SWEEP_ENTRIES;
/// DDL of the pending-sweep table. The journal of the first managed release
/// predates sweep confirmations, so this is always applied idempotently to
/// every open, authenticated journal.
const SWEEP_DDL: &str = "CREATE TABLE IF NOT EXISTS sweep(\n         manifest TEXT PRIMARY KEY, request TEXT NOT NULL,\n         created_s INTEGER NOT NULL\n     ) WITHOUT ROWID;";

/// One value this client staged under a reservation, with the exact identity
/// a confirmation must repeat. `target` is the lowercase hex BLAKE3 of the
/// exact bytes; the reservation id is the server-derived 64-hex id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedValue {
    pub reservation_id: String,
    pub target: String,
    pub length: u64,
    /// The reservation generation this outcome was observed at.
    pub generation: u64,
}

/// One pending managed request persisted in the encrypted store: the identity
/// a restart reconciles against the server's own durable state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedPending {
    pub reservation_id: String,
    pub target: String,
    pub length: u64,
    pub generation: u64,
    /// The last locally acknowledged reservation state: `reserved` or `staged`.
    pub state: String,
    /// Wall-clock seconds when the flow started (display data).
    pub created_s: i64,
}

/// The look-only sweep preview (§11): sealing writes nothing outside
/// `sweeps/` and reclaims nothing, so the sealed manifest is exactly what a
/// sweep *would* act on, never what it did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagedPreview {
    /// A legacy v1 server: the managed surface is refused (the bare
    /// unknown-route `not_found`), and nothing was sent but the seal.
    Unsupported,
    /// The sealed manifest, entries ascending by id, bounded by the client
    /// manifest cap. An entry here is a reservation the server considers
    /// abandoned, old enough and never retained.
    Done(ssync_net::ManagedSweepManifest),
}

/// The outcome of staging one value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagedStageOutcome {
    /// A legacy v1 server: the reserve was refused before anything existed.
    Unsupported,
    /// Reserved and staged durably; the value waits for its exact
    /// confirmation and remains reclaimable until then.
    Staged(ManagedValue),
    /// The value is already permanently retained under this content id: a
    /// reservation holding it was admitted before (a lost reply from an
    /// earlier life of this flow). Nothing was staged again.
    Retained(ManagedValue),
}

/// The outcome of an exact confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagedConfirm {
    /// A legacy v1 server refuses the whole surface; the pending identity
    /// stays for a later session.
    Unsupported,
    /// The reservation is definitively absent (the typed
    /// `unknown_reservation` answer): it never existed or was reclaimed.
    /// The pending identity is settled.
    Gone,
    /// The reservation is still empty (`reserved`): its staging never
    /// landed, so there is nothing to confirm. The pending identity is
    /// updated and may be cancelled or re-staged from the source.
    Incomplete,
    /// The durable admission outcome, verified against the exact pending
    /// identity. Replaying the same confirmation after a lost reply answers
    /// the same value: the outcome is a durable server fact.
    Confirmed(ManagedValue),
}

/// One pending sweep execution persisted in the encrypted journal: the
/// sealed manifest this client decided to reclaim and the exactly-once
/// request id every attempt must repeat, this session or after a restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedSweepPending {
    pub manifest: String,
    pub request_id: String,
    /// Wall-clock seconds when the execution was first attempted (display
    /// data).
    pub created_s: i64,
}

/// The outcome of one sweep confirmation: the reclaim of one sealed
/// manifest. Deliberately separate from [`ManagedConfirm`] — the reservation
/// admission — because §11 makes them different routes with different
/// identities: a confirmation admits one staged value, a sweep confirmation
/// reclaims a whole sealed manifest exactly once per request id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagedSweepOutcome {
    /// A legacy v1 server refuses the whole surface; the pending identity
    /// stays for a later session.
    Unsupported,
    /// Definite typed absence (`unknown_sweep`): nothing is sealed under
    /// this id — it never was, or the seal was retired. The pending identity
    /// is settled.
    Absent,
    /// The seal was retired unexecuted (`sweep_drift`: a bound reservation
    /// moved since the seal, or `sweep_expired`: the seal passed its
    /// lifetime). The pending identity is settled; seal a fresh one.
    Retired,
    /// A sealed reservation is still inside its lease or grace
    /// (`grace_pending`); the manifest stays sealed. The pending identity
    /// stays; repeat the confirmation once it fully elapses.
    GracePending,
    /// The manifest was already reclaimed under a different request id
    /// (`sweep_conflict`): this journal lost the original identity (a
    /// rotated token reset it, or another client executed the same seal).
    /// The reclaim itself is a durable server fact and nothing is undone;
    /// the pending identity is settled, but no receipt replays for this
    /// client.
    Executed,
    /// The reclaim executed: the receipt of exactly this manifest and this
    /// journal's request id. A retry after a lost reply replays the same
    /// committed receipt; the pending identity is settled.
    Done(ssync_net::ManagedSweepReceipt),
}

/// What one pending request settled to during reconciliation. Every outcome
/// that changes anything is derived from a definite server answer; an
/// unusable one leaves the row untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedReconciled {
    /// The staged value is durable server-side and waits for its exact
    /// confirmation (this also upgrades a row whose stage reply was lost).
    Resumable,
    /// The admission outcome is durable; the pending row is settled.
    Admitted,
    /// The reservation is still empty: its staging never landed and the
    /// source bytes died with the old process. The row is dropped; the
    /// reservation stays for the server's sealed sweep unless re-staged.
    Interrupted,
    /// The reservation is definitively absent; the row is dropped.
    Gone,
    /// The server refuses the whole managed surface (a legacy v1 answer);
    /// the row cannot be settled here and stays.
    Unsupported,
    /// No usable answer this time; the row stays for the next call.
    Unresolved,
}

/// One settled pending request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedReconciliation {
    pub pending: ManagedPending,
    pub outcome: ManagedReconciled,
}

fn stopped(cancel: &CancelToken) -> Result<()> {
    if cancel.is_cancelled() {
        Err(SsyncError::Cancelled)
    } else {
        Ok(())
    }
}

fn check_hex64(id: &str, what: &str) -> Result<()> {
    let ok = id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if ok {
        Ok(())
    } else {
        Err(SsyncError::InvalidArgument(format!(
            "{what} is not 64 lowercase hex"
        )))
    }
}

fn check_reservation_id(id: &str) -> Result<()> {
    check_hex64(id, "reservation id")
}

fn check_manifest_id(id: &str) -> Result<()> {
    check_hex64(id, "sweep manifest id")
}

fn check_value_identity(target: &str, length: u64) -> Result<()> {
    check_reservation_id(target)?;
    if length == 0 || length > MAX_MANAGED_CONTENT as u64 {
        return Err(SsyncError::InvalidArgument(
            "managed value length is outside 1..=16777216".into(),
        ));
    }
    Ok(())
}

fn pending_row(
    reservation_id: &str,
    target: &str,
    length: u64,
    generation: u64,
    state: &str,
) -> ManagedPending {
    ManagedPending {
        reservation_id: reservation_id.to_owned(),
        target: target.to_owned(),
        length,
        generation,
        state: state.to_owned(),
        created_s: unix_now(),
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

/// The pending journal is keyed from the endpoint credential alone: the key
/// is never stored, so the rows stay opaque at rest and a rotated token
/// simply resets the journal (pending identity is advisory; the server's
/// reservation state is the authority).
fn pending_key(token: &str) -> LocalKey {
    let derived = Zeroizing::new(blake3::derive_key(PENDING_KEY_DOMAIN, token.as_bytes()));
    LocalKey::from_bytes(&derived)
}

/// Open the encrypted pending journal, creating or resetting it as needed.
fn open_pending(path: &Path, key: &LocalKey) -> Result<Connection> {
    let fresh = |db: &Connection| -> Result<bool> {
        Ok(db.query_row("SELECT count(*)=0 FROM sqlite_schema", [], |r| r.get(0))?)
    };
    let init = |db: &Connection, key: &LocalKey| -> Result<()> {
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v BLOB NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS pending(
                 rid TEXT PRIMARY KEY, target TEXT NOT NULL, length INTEGER NOT NULL,
                 generation INTEGER NOT NULL,
                 state TEXT NOT NULL CHECK(state IN ('reserved','staged')),
                 created_s INTEGER NOT NULL
             ) WITHOUT ROWID;",
        )?;
        db.execute_batch(SWEEP_DDL)?;
        db.execute(
            "INSERT OR REPLACE INTO meta(k,v) VALUES('key',?1)",
            params![blake3::hash(key.as_bytes()).as_bytes().to_vec()],
        )?;
        Ok(())
    };
    let db = match super::open_encrypted(
        path,
        key,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )? {
        Some(db) => db,
        // It exists but does not authenticate with this credential: a
        // rotated token (or a damaged store). The journal holds retry
        // identity only, so it resets instead of refusing.
        None => {
            for suffix in super::SIDE_FILES {
                let _ = fs::remove_file(super::side_path(path, suffix));
            }
            let _ = fs::remove_file(path);
            super::open_encrypted(
                path,
                key,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
            )?
            .ok_or_else(|| index::corrupt("pending store failed authentication"))?
        }
    };
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    // A tiny journal: one fsynced rollback-journal commit per row change, no
    // side files beyond the journal, temp state never on disk.
    db.execute_batch(
        "PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA temp_store=MEMORY;",
    )?;
    let check: Option<Vec<u8>> = match fresh(&db)? {
        true => {
            init(&db, key)?;
            None
        }
        false => db
            .query_row("SELECT v FROM meta WHERE k='key'", [], |r| r.get(0))
            .optional()?,
    };
    if check.as_deref() != Some(blake3::hash(key.as_bytes()).as_bytes()) {
        // Built with another credential (a rotated token) or damaged. The
        // journal holds retry identity only, so it resets instead of refusing.
        db.close().map_err(|(_, e)| e)?;
        for suffix in super::SIDE_FILES {
            let _ = fs::remove_file(super::side_path(path, suffix));
        }
        let _ = fs::remove_file(path);
        let db = super::open_encrypted(
            path,
            key,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        )?
        .ok_or_else(|| index::corrupt("pending store failed authentication"))?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute_batch(
            "PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA temp_store=MEMORY;",
        )?;
        init(&db, key)?;
        return Ok(db);
    }
    // A journal from an earlier release may predate the sweep table.
    db.execute_batch(SWEEP_DDL)?;
    Ok(db)
}

/// A managed store session: one endpoint, one encrypted pending journal.
/// It shares no state with the sync [`Vault`] and never touches its store.
pub struct ManagedVault {
    remote: Arc<dyn Remote>,
    /// Injected remotes are called once, as elsewhere in the core: tests
    /// script every outcome, so no transport retry masks a lost reply.
    injected: bool,
    shutdown: CancelToken,
    db: Mutex<Connection>,
}

impl ManagedVault {
    /// Bind a managed endpoint and open (or create) its pending journal in
    /// `data_dir`. Opening never touches the network. The journal key is
    /// derived from `token`; a store journal built with another token resets.
    pub fn open(data_dir: String, url: String, token: String) -> Result<Self> {
        let token = Zeroizing::new(token);
        let (remote, _) = endpoint(&None, url, &token, false)?;
        Self::open_inner(data_dir, &token, remote, false)
    }
    /// Test/ffi hook: the same journal discipline over an injected remote.
    /// The remote is called exactly once per attempt, without retries.
    pub fn open_with_remote(
        data_dir: String,
        token: String,
        remote: Box<dyn Remote>,
    ) -> Result<Self> {
        let token = Zeroizing::new(token);
        Self::open_inner(data_dir, &token, Arc::from(remote), true)
    }
    fn open_inner(
        data_dir: String,
        token: &Zeroizing<String>,
        remote: Arc<dyn Remote>,
        injected: bool,
    ) -> Result<Self> {
        let data = directory(data_dir)?;
        let key = pending_key(token.as_str());
        let db = open_pending(&data.join(PENDING_DB), &key)?;
        Ok(Self {
            remote,
            injected,
            shutdown: CancelToken::new(),
            db: Mutex::new(db),
        })
    }

    /// Permanently stop this handle, including calls made without a caller token.
    /// Fence journal access so a retired response cannot publish after shutdown.
    pub fn shutdown(&self) {
        self.shutdown.cancel();
        drop(self.db.lock());
    }

    /// The sealed sweep preview. Sealing reclaims nothing and writes nothing
    /// outside the server's `sweeps/` bookkeeping, so this is safe to call to
    /// look; a `sweep_conflict` (a live sealed manifest governs a different
    /// eligible set) is surfaced as a typed `Conflict` error.
    pub fn preview(&self) -> Result<ManagedPreview> {
        self.preview_cancellable(&CancelToken::new())
    }
    pub fn preview_cancellable(&self, cancel: &CancelToken) -> Result<ManagedPreview> {
        match self.attempt(cancel, |r| r.managed_seal_sweep())? {
            Ok(m) => Ok(ManagedPreview::Done(m)),
            Err(RemoteError::NotFound) => Ok(ManagedPreview::Unsupported),
            Err(e) => Err(e.into()),
        }
    }

    /// Stage one immutable value: reserve a slot for its exact bytes, journal
    /// the pending identity, put the bytes and journal the durable outcome.
    /// Every lost reply is retried with identical request bytes; a reserve or
    /// stage that landed before its reply was lost replays and never duplicates
    /// state. A staging that survives stays reclaimable until an exact
    /// `confirm` admits it; `cancel` forgets it locally without sending.
    pub fn stage(
        &self,
        source: &dyn ByteSource,
        cancel: &CancelToken,
    ) -> Result<ManagedStageOutcome> {
        stopped(cancel)?;
        let length = source.len()?;
        if length == 0 || length > MAX_MANAGED_CONTENT as u64 {
            return Err(SsyncError::InvalidArgument(format!(
                "managed value is {length} bytes; a reservation stages 1 to {MAX_MANAGED_CONTENT}"
            )));
        }
        let bytes = read_value(source, length, cancel)?;
        let target = hex::encode(blake3::hash(&bytes).as_bytes());
        let summary = match self.attempt(cancel, |r| r.managed_reserve(&target, length))? {
            Ok(s) => s,
            Err(RemoteError::NotFound) => return Ok(ManagedStageOutcome::Unsupported),
            Err(e) => return Err(e.into()),
        };
        if summary.target != target || summary.length != length {
            return Err(SsyncError::Protocol(
                "reserve reply does not match the reserved identity".into(),
            ));
        }
        let rid = summary.id.clone();
        let mut row = pending_row(&rid, &target, length, summary.generation, &summary.state);
        // An admitted reservation answering this content id is a durable
        // fact (the lost-reply replay of an earlier identical flow).
        if summary.state == "admitted" {
            self.db_drop(&rid)?;
            return Ok(ManagedStageOutcome::Retained(ManagedValue {
                reservation_id: rid,
                target,
                length,
                generation: summary.generation,
            }));
        }
        self.db_put(&row)?;
        if summary.state == "staged" {
            // Content-addressed staging is already durable under this
            // reservation; send nothing more.
            return Ok(ManagedStageOutcome::Staged(ManagedValue {
                reservation_id: rid,
                target,
                length,
                generation: summary.generation,
            }));
        }
        let mut generation = summary.generation;
        for _ in 0..2 {
            match self.attempt(cancel, |r| r.managed_stage(&rid, generation, &bytes))? {
                Ok(s) => {
                    row = pending_row(&rid, &target, length, s.generation, "staged");
                    self.db_put(&row)?;
                    return Ok(ManagedStageOutcome::Staged(ManagedValue {
                        reservation_id: rid,
                        target,
                        length,
                        generation: s.generation,
                    }));
                }
                Err(RemoteError::NotFound) => return Ok(ManagedStageOutcome::Unsupported),
                Err(RemoteError::Conflict(code)) if code == "generation_stale" => {
                    let s = match self.attempt(cancel, |r| r.managed_reservation(&rid))? {
                        Ok(s) => s,
                        Err(RemoteError::NotFound) => return Ok(ManagedStageOutcome::Unsupported),
                        Err(e) => return Err(e.into()),
                    };
                    if s.target != target || s.length != length {
                        return Err(SsyncError::Protocol(
                            "reservation does not match the reserved identity".into(),
                        ));
                    }
                    match s.state.as_str() {
                        "reserved" => {
                            generation = s.generation;
                            row.generation = generation;
                            row.state = "reserved".to_owned();
                            self.db_put(&row)?;
                        }
                        "staged" => {
                            row = pending_row(&rid, &target, length, s.generation, "staged");
                            self.db_put(&row)?;
                            return Ok(ManagedStageOutcome::Staged(ManagedValue {
                                reservation_id: rid,
                                target,
                                length,
                                generation: s.generation,
                            }));
                        }
                        "admitted" => {
                            self.db_drop(&rid)?;
                            return Ok(ManagedStageOutcome::Retained(ManagedValue {
                                reservation_id: rid,
                                target,
                                length,
                                generation: s.generation,
                            }));
                        }
                        _ => return Err(SsyncError::Protocol("invalid reservation state".into())),
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(SsyncError::Protocol(
            "reservation kept moving under a concurrent producer".into(),
        ))
    }

    /// The exact confirmation: admit the staged value of one pending request,
    /// bound to the identity the caller repeats. The served reservation and
    /// the admission outcome must both match the pending identity exactly;
    /// anything else is a protocol error, never an admission. A lost admit
    /// reply is retried with identical bytes and the recorded outcome replays.
    pub fn confirm(
        &self,
        reservation_id: &str,
        target: &str,
        length: u64,
        cancel: &CancelToken,
    ) -> Result<ManagedConfirm> {
        stopped(cancel)?;
        check_reservation_id(reservation_id)?;
        check_value_identity(target, length)?;
        let row = self.db_get(reservation_id)?.ok_or(SsyncError::NotFound)?;
        if row.target != target || row.length != length {
            return Err(SsyncError::InvalidArgument(
                "confirmation does not match the pending request".into(),
            ));
        }
        let summary = match self.attempt(cancel, |r| r.managed_reservation(reservation_id))? {
            Ok(s) => s,
            Err(RemoteError::Absent(_)) => {
                self.db_drop(reservation_id)?;
                return Ok(ManagedConfirm::Gone);
            }
            Err(RemoteError::NotFound) => return Ok(ManagedConfirm::Unsupported),
            Err(e) => return Err(e.into()),
        };
        if summary.target != target || summary.length != length {
            return Err(SsyncError::Protocol(
                "reservation does not match the pending identity".into(),
            ));
        }
        match summary.state.as_str() {
            "reserved" => {
                self.db_put(&pending_row(
                    reservation_id,
                    target,
                    length,
                    summary.generation,
                    "reserved",
                ))?;
                Ok(ManagedConfirm::Incomplete)
            }
            // Already admitted: the durable fact answers the confirmation.
            "admitted" => {
                self.db_drop(reservation_id)?;
                Ok(ManagedConfirm::Confirmed(ManagedValue {
                    reservation_id: reservation_id.to_owned(),
                    target: target.to_owned(),
                    length,
                    generation: summary.generation,
                }))
            }
            "released" => {
                self.db_drop(reservation_id)?;
                Ok(ManagedConfirm::Gone)
            }
            "staged" => {
                self.admit_pending(cancel, reservation_id, target, length, summary.generation)
            }
            _ => Err(SsyncError::Protocol("invalid reservation state".into())),
        }
    }

    /// Admit at the observed generation, re-reading exactly once when a
    /// concurrent producer moved the reservation.
    fn admit_pending(
        &self,
        cancel: &CancelToken,
        reservation_id: &str,
        target: &str,
        length: u64,
        mut generation: u64,
    ) -> Result<ManagedConfirm> {
        for _ in 0..2 {
            match self.attempt(cancel, |r| r.managed_admit(reservation_id, generation))? {
                Ok(a) => {
                    // The recorded outcome names the reservation it promoted
                    // (checked on the wire); it must also be this identity.
                    if a.id != reservation_id || a.target != target || a.length != length {
                        return Err(SsyncError::Protocol(
                            "admission does not match the pending identity".into(),
                        ));
                    }
                    self.db_drop(reservation_id)?;
                    return Ok(ManagedConfirm::Confirmed(ManagedValue {
                        reservation_id: reservation_id.to_owned(),
                        target: target.to_owned(),
                        length,
                        generation: a.generation,
                    }));
                }
                Err(RemoteError::Absent(_)) => {
                    self.db_drop(reservation_id)?;
                    return Ok(ManagedConfirm::Gone);
                }
                Err(RemoteError::NotFound) => return Ok(ManagedConfirm::Unsupported),
                Err(RemoteError::Conflict(code))
                    if code == "generation_stale" || code == "wrong_state" =>
                {
                    let s = match self.attempt(cancel, |r| r.managed_reservation(reservation_id))? {
                        Ok(s) => s,
                        Err(RemoteError::Absent(_)) => {
                            self.db_drop(reservation_id)?;
                            return Ok(ManagedConfirm::Gone);
                        }
                        Err(RemoteError::NotFound) => return Ok(ManagedConfirm::Unsupported),
                        Err(e) => return Err(e.into()),
                    };
                    if s.target != target || s.length != length {
                        return Err(SsyncError::Protocol(
                            "reservation does not match the pending identity".into(),
                        ));
                    }
                    match s.state.as_str() {
                        "staged" => generation = s.generation,
                        "reserved" => {
                            self.db_put(&pending_row(
                                reservation_id,
                                target,
                                length,
                                s.generation,
                                "reserved",
                            ))?;
                            return Ok(ManagedConfirm::Incomplete);
                        }
                        "admitted" => {
                            self.db_drop(reservation_id)?;
                            return Ok(ManagedConfirm::Confirmed(ManagedValue {
                                reservation_id: reservation_id.to_owned(),
                                target: target.to_owned(),
                                length,
                                generation: s.generation,
                            }));
                        }
                        "released" => {
                            self.db_drop(reservation_id)?;
                            return Ok(ManagedConfirm::Gone);
                        }
                        _ => return Err(SsyncError::Protocol("invalid reservation state".into())),
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(SsyncError::Protocol(
            "reservation kept moving under a concurrent producer".into(),
        ))
    }

    /// Forget one pending request locally. **Nothing is sent**: §11 has no
    /// cancel route, and the value's only remaining fate is the server's own
    /// sealed sweep, which decides eligibility (lease, grace, age, never
    /// retained) by itself. If the value was in fact already admitted, it
    /// stays permanently retained and nothing is undone.
    pub fn cancel(&self, reservation_id: &str) -> Result<ManagedPending> {
        check_reservation_id(reservation_id)?;
        self.db_take(reservation_id)?.ok_or(SsyncError::NotFound)
    }

    /// The confirmed sweep: reclaim one sealed manifest exactly once. This
    /// is the second step of the two-step protocol and deliberately separate
    /// from [`ManagedVault::confirm`] — it never admits a reservation, it
    /// calls the sweep reclaim route with the journaled request id.
    ///
    /// The (manifest, request id) identity is written into the encrypted
    /// journal *before* the first request is sent, so a reply lost in any
    /// window — this session or after a restart — retries with the identical
    /// request id and the server replays the committed receipt instead of
    /// reclaiming anything twice. A cancelled token stops only the caller:
    /// the identity stays pending and a later call resumes the same request.
    /// Pending sweeps are never settled by [`ManagedVault::reconcile`];
    /// executing a sweep is always this explicit call.
    pub fn sweep_confirm(
        &self,
        manifest: &str,
        cancel: &CancelToken,
    ) -> Result<ManagedSweepOutcome> {
        stopped(cancel)?;
        check_manifest_id(manifest)?;
        // Reuse the journaled request id for this manifest, or mint and
        // journal a fresh one before anything is sent: the identity must
        // exist before the first byte leaves, so a lost reply replays
        // instead of re-executing under a second id.
        let pending = match self.sweep_get(manifest)? {
            Some(row) => row,
            None => {
                // §11 request ids are 64 lowercase hex: two independent
                // draws of the format crate's vetted 128-bit generator.
                let bytes = [ssync_format::random_id()?, ssync_format::random_id()?].concat();
                let row = ManagedSweepPending {
                    manifest: manifest.to_owned(),
                    request_id: hex::encode(bytes),
                    created_s: unix_now(),
                };
                self.sweep_put(&row)?;
                row
            }
        };
        match self.attempt(cancel, |r| r.managed_reclaim(manifest, &pending.request_id))? {
            Ok(receipt) => {
                // The wire layer already binds a receipt to the manifest and
                // request id it asked about; assert it again because this is
                // the exactly-once proof the journal keyed its row by.
                if receipt.manifest != manifest || receipt.request != pending.request_id {
                    return Err(SsyncError::Protocol(
                        "reclaim receipt does not match the pending request".into(),
                    ));
                }
                self.sweep_drop(manifest)?;
                Ok(ManagedSweepOutcome::Done(receipt))
            }
            Err(RemoteError::Absent(code)) if code == "unknown_sweep" => {
                self.sweep_drop(manifest)?;
                Ok(ManagedSweepOutcome::Absent)
            }
            Err(RemoteError::NotFound) => Ok(ManagedSweepOutcome::Unsupported),
            Err(RemoteError::Conflict(code)) => match code.as_str() {
                "sweep_drift" | "sweep_expired" => {
                    self.sweep_drop(manifest)?;
                    Ok(ManagedSweepOutcome::Retired)
                }
                "grace_pending" => Ok(ManagedSweepOutcome::GracePending),
                // Too many sealed manifests are retained on the server: a
                // definite refusal that changes nothing. The identity stays
                // pending for a later confirmation.
                "sweep_full" => Err(SsyncError::NoSpace),
                "sweep_conflict" => {
                    self.sweep_drop(manifest)?;
                    Ok(ManagedSweepOutcome::Executed)
                }
                _ => Err(SsyncError::Protocol(format!(
                    "unexpected sweep conflict: {code}"
                ))),
            },
            Err(e) => Err(e.into()),
        }
    }

    /// Forget one pending sweep execution locally. **Nothing is sent**: the
    /// sealed preview simply expires unused on the server, and cancelling a
    /// look must never turn it into a reclaim. If the sweep was in fact
    /// already executed, it stays executed and nothing is undone.
    pub fn sweep_cancel(&self, manifest: &str) -> Result<ManagedSweepPending> {
        check_manifest_id(manifest)?;
        self.sweep_take(manifest)?.ok_or(SsyncError::NotFound)
    }

    /// The pending sweep executions this journal still holds, oldest first.
    /// No network traffic.
    pub fn list_sweep_pending(&self) -> Result<Vec<ManagedSweepPending>> {
        self.sweep_list()
    }

    /// Settle every pending request against the server's durable state, one
    /// definite GET per row. Safe to repeat; only definite answers settle a
    /// row, and the next call retries what stayed. Settles at most
    /// `RECONCILE_BATCH` rows per call.
    pub fn reconcile(&self) -> Result<Vec<ManagedReconciliation>> {
        let rows = self.db_list(RECONCILE_BATCH)?;
        let cancel = CancelToken::new();
        let mut report = Vec::with_capacity(rows.len());
        for row in rows {
            let outcome = match self
                .attempt(&cancel, |r| r.managed_reservation(&row.reservation_id))?
            {
                Ok(s) => {
                    if s.target != row.target || s.length != row.length {
                        return Err(SsyncError::Protocol(
                            "pending request does not match the served reservation".into(),
                        ));
                    }
                    match s.state.as_str() {
                        "admitted" => {
                            self.db_drop(&row.reservation_id)?;
                            ManagedReconciled::Admitted
                        }
                        "staged" => {
                            self.db_put(&pending_row(
                                &row.reservation_id,
                                &row.target,
                                row.length,
                                s.generation,
                                "staged",
                            ))?;
                            ManagedReconciled::Resumable
                        }
                        "reserved" => {
                            self.db_drop(&row.reservation_id)?;
                            ManagedReconciled::Interrupted
                        }
                        "released" => {
                            self.db_drop(&row.reservation_id)?;
                            ManagedReconciled::Gone
                        }
                        _ => return Err(SsyncError::Protocol("invalid reservation state".into())),
                    }
                }
                Err(RemoteError::Absent(_)) => {
                    self.db_drop(&row.reservation_id)?;
                    ManagedReconciled::Gone
                }
                Err(RemoteError::NotFound) => ManagedReconciled::Unsupported,
                Err(RemoteError::Network(_)) => ManagedReconciled::Unresolved,
                Err(e) => return Err(e.into()),
            };
            report.push(ManagedReconciliation {
                pending: row,
                outcome,
            });
        }
        Ok(report)
    }

    /// The pending requests this journal still holds, oldest first. No
    /// network traffic.
    pub fn list_pending(&self) -> Result<Vec<ManagedPending>> {
        self.db_list(usize::MAX) // SQLite reads a negative LIMIT as unbounded
    }

    /// One classified remote call with the transport-retry discipline of the
    /// sync vault: Network-classified failures retry with identical request
    /// bytes (injected remotes never retry), and a cancelled token stops the
    /// loop. Every managed mutation replays identically, so this is exactly
    /// the lost-ack discipline of §11.
    fn attempt<T>(
        &self,
        cancel: &CancelToken,
        mut send: impl FnMut(&Arc<dyn Remote>) -> RemoteResult<T>,
    ) -> Result<RemoteResult<T>> {
        let stop = Arc::new(ssync_net::TransportInterrupt::new());
        cancel.register(&stop)?;
        self.shutdown.register(&stop)?;
        let remote = self
            .remote
            .disposable(stop)
            .unwrap_or_else(|| self.remote.clone());
        let mut retries = if self.injected { 0 } else { 3 };
        let mut delay = std::time::Duration::from_millis(100);
        loop {
            self.shutdown.check()?;
            stopped(cancel)?;
            let reply = send(&remote);
            self.shutdown.check()?;
            stopped(cancel)?;
            if retries == 0 || !matches!(reply, Err(RemoteError::Network(_))) {
                return Ok(reply);
            }
            retries -= 1;
            std::thread::sleep(delay);
            delay *= 2;
        }
    }

    fn db_lock(&self) -> Result<MutexGuard<'_, Connection>> {
        let guard = self.db.lock().expect("pending journal mutex poisoned");
        self.shutdown.check()?;
        Ok(guard)
    }
    fn db_put(&self, row: &ManagedPending) -> Result<()> {
        self.db_lock()?.execute(
            "INSERT OR REPLACE INTO pending(rid,target,length,generation,state,created_s)
             VALUES(?1,?2,?3,?4,?5,?6)",
            params![
                row.reservation_id,
                row.target,
                row.length,
                row.generation,
                row.state,
                row.created_s
            ],
        )?;
        Ok(())
    }
    fn db_get(&self, rid: &str) -> Result<Option<ManagedPending>> {
        self.db_lock()?
            .query_row(SQL_PENDING_ONE, params![rid], row_from)
            .optional()
            .map_err(Into::into)
    }
    fn db_take(&self, rid: &str) -> Result<Option<ManagedPending>> {
        let row = self.db_get(rid)?;
        if row.is_some() {
            self.db_drop(rid)?;
        }
        Ok(row)
    }
    fn db_drop(&self, rid: &str) -> Result<()> {
        self.db_lock()?
            .execute("DELETE FROM pending WHERE rid=?1", params![rid])?;
        Ok(())
    }
    fn db_list(&self, limit: usize) -> Result<Vec<ManagedPending>> {
        let db = self.db_lock()?;
        let mut stmt = db.prepare_cached(&format!("{SQL_PENDING_ALL} LIMIT ?1"))?;
        let rows = stmt
            .query_map(params![limit as i64], row_from)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn sweep_put(&self, row: &ManagedSweepPending) -> Result<()> {
        self.db_lock()?.execute(
            "INSERT OR REPLACE INTO sweep(manifest,request,created_s) VALUES(?1,?2,?3)",
            params![row.manifest, row.request_id, row.created_s],
        )?;
        Ok(())
    }
    fn sweep_get(&self, manifest: &str) -> Result<Option<ManagedSweepPending>> {
        self.db_lock()?
            .query_row(SQL_SWEEP_ONE, params![manifest], sweep_row_from)
            .optional()
            .map_err(Into::into)
    }
    fn sweep_take(&self, manifest: &str) -> Result<Option<ManagedSweepPending>> {
        let row = self.sweep_get(manifest)?;
        if row.is_some() {
            self.sweep_drop(manifest)?;
        }
        Ok(row)
    }
    fn sweep_drop(&self, manifest: &str) -> Result<()> {
        self.db_lock()?
            .execute("DELETE FROM sweep WHERE manifest=?1", params![manifest])?;
        Ok(())
    }
    fn sweep_list(&self) -> Result<Vec<ManagedSweepPending>> {
        let db = self.db_lock()?;
        let mut stmt = db.prepare_cached(SQL_SWEEP_ALL)?;
        let rows = stmt
            .query_map([], sweep_row_from)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

const SQL_PENDING_ONE: &str =
    "SELECT rid,target,length,generation,state,created_s FROM pending WHERE rid=?1";
const SQL_PENDING_ALL: &str =
    "SELECT rid,target,length,generation,state,created_s FROM pending ORDER BY created_s,rid";

const SQL_SWEEP_ONE: &str = "SELECT manifest,request,created_s FROM sweep WHERE manifest=?1";
const SQL_SWEEP_ALL: &str =
    "SELECT manifest,request,created_s FROM sweep ORDER BY created_s,manifest";

fn row_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<ManagedPending> {
    Ok(ManagedPending {
        reservation_id: r.get("rid")?,
        target: r.get("target")?,
        length: r.get("length")?,
        generation: r.get("generation")?,
        state: r.get("state")?,
        created_s: r.get("created_s")?,
    })
}

fn sweep_row_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<ManagedSweepPending> {
    Ok(ManagedSweepPending {
        manifest: r.get("manifest")?,
        request_id: r.get("request")?,
        created_s: r.get("created_s")?,
    })
}

/// Read exactly `length` bytes, tolerating nonempty short reads and refusing
/// a source that drifts (the same discipline as the sync upload path).
fn read_value(source: &dyn ByteSource, length: u64, cancel: &CancelToken) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while (bytes.len() as u64) < length {
        stopped(cancel)?;
        let want = (length - bytes.len() as u64) as u32;
        let part = source.read(bytes.len() as u64, want)?;
        if part.is_empty() || part.len() as u64 > length - bytes.len() as u64 {
            return Err(SsyncError::InvalidArgument(
                "managed source length changed".into(),
            ));
        }
        bytes.extend_from_slice(&part);
    }
    Ok(bytes)
}
