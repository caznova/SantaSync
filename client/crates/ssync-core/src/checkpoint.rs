//! Encrypted checkpoint publication, bootstrap and GC plan declaration.
//!
//! A checkpoint is a *hint* (storage roadmap): transport integrity never
//! becomes authority to skip replay. Publication recomputes the prefix chain
//! over every authenticated frame of the full log before any state leaves the
//! device; bootstrap installs the sealed state atomically into an empty
//! catalog and falls back to a clean full replay on the slightest
//! disagreement. Nothing here prunes records, history or GC roots, and no
//! code path in this module — or anywhere in the client — requests a sweep.
use super::*;
use ssync_format::{
    self as fmt,
    checkpoint::{self as ck, REDUCER_VERSION},
};
#[cfg(test)]
use ssync_format::checkpoint::CheckpointState;
use ssync_net::StorageFeatures;

/// Highest number of candidate entries kept verbatim for display. The count
/// and byte totals always cover the whole server report.
const DISPLAY_CANDIDATES: usize = 500;

/// The coverage every declaration uses: the current-only live set of the
/// catalog at the verified head.
const GC_COVERAGE: &str = "current-only";
/// One marks page: the wire maximum is also the bound that keeps the whole
/// declaration's memory use fixed — gather, freeze, resume and replay all
/// move exactly one page of ids at a time, whatever the catalog holds.
const GC_PAGE_IDS: usize = ssync_net::MAX_GC_MARK_IDS;
/// The encrypted declaration journal: a small SQLCipher database next to the
/// store in the vault data directory, holding the frozen declaration rows
/// and the head/request identity a lost reply or a restart must repeat
/// exactly. It survives `Vault::open`'s scratch sweep (no reserved prefix)
/// and goes away with the vault itself (`reset`, interrupted first unlock).
// Never open, migrate or remove the legacy unscoped `gc-declare.db`.
const GC_JOURNAL_PREFIX: &str = "gc-declare-scoped-";
/// Key-derivation domain for the declaration journal (see `open_gc_journal`).
const GC_JOURNAL_DOMAIN: &str = "ssync/gc-declare/scoped/v2";
/// Schema of the declaration journal, applied once at creation.
const GC_JOURNAL_DDL: &str =
    "CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v BLOB NOT NULL) WITHOUT ROWID;
     CREATE TABLE IF NOT EXISTS gc_decl(
         singleton INTEGER PRIMARY KEY CHECK(singleton=1),
         request TEXT NOT NULL, head INTEGER NOT NULL, vault_etag TEXT NOT NULL,
         pages INTEGER NOT NULL, ids INTEGER NOT NULL, digest TEXT NOT NULL,
         plan TEXT, sealed INTEGER NOT NULL DEFAULT 0, created_s INTEGER NOT NULL
     ) WITHOUT ROWID;
     CREATE TABLE IF NOT EXISTS gc_rows(idx INTEGER PRIMARY KEY, id BLOB NOT NULL);";

/// One frozen declaration: the identity every attempt must repeat (the same
/// request id and body, or the server answers `request_conflict`), the exact
/// live-id rows it covers, and how far the plan got. The rows are the only
/// record of what was declared: a resume sends their pages verbatim, so the
/// sealed plan carries exactly the set that was frozen, page split included.
#[derive(Debug, Clone, PartialEq, Eq)]
struct GcFrozen {
    request: String,
    head: u64,
    vault_etag: String,
    pages: u64,
    ids: u64,
    digest: String,
    plan: Option<String>,
    sealed: bool,
}

/// Result of a publication attempt. Every variant except the `Published`
/// payload leaves the server untouched or in possession of an equal-or-newer
/// publication; the client never blind-retries a PUT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishOutcome {
    /// The remote does not offer the checkpoint cache to this bearer.
    Unsupported,
    /// An empty vault has no state to publish.
    Empty,
    /// The local catalog is not at the verified log head; sync first.
    NotCurrent,
    /// A frame between 1 and the head failed authentication. The publisher
    /// refuses to derive a prefix over unverified history.
    Unverified,
    /// The local catalog is not the faithful replay of the verified prefix
    /// (reducer divergence). Nothing is sealed and the server is untouched;
    /// a full replay rebuilds the catalog before publishing can resume.
    Diverged,
    /// The encoded state does not fit the advertised maximum.
    TooLarge,
    /// The server now holds this exact publication.
    Published { seq: u64, etag: String },
    /// The server holds a newer publication from another author of this
    /// vault. Its author is not verified here — a consumer binds history
    /// independently — and replacing it would regress the slot.
    Superseded { seq: u64 },
    /// The publication reply was lost and the server serves neither our exact
    /// publication (bytes and every binding) nor a newer one. Left alone: no
    /// last-writer-wins retry.
    Unresolved,
}

/// Typed refusal of [`Vault::publish_checkpoint_typed`]. `Forbidden` is the
/// checkpoint `PUT`'s `403` (`forbidden` or `read_only`): this credential's
/// role may not write. Nothing was stored and the call is never retried.
/// Every other failure is the ordinary [`SsyncError`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CheckpointPublishError {
    #[error("checkpoint publication forbidden for this credential")]
    Forbidden,
    #[error(transparent)]
    Failed(#[from] SsyncError),
}

/// The checkpoint `PUT` answered `403`; only the typed surface keeps it apart.
struct PutForbidden;

/// What a GC plan inspection would declare, computed locally only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcLivePreview {
    /// Distinct blob ids the current catalog references.
    pub live_ids: u64,
    /// The catalog sequence the declaration would be taken at.
    pub cursor: u64,
}

/// Durable, local-only identity for one pending declaration. Opaque scope and
/// generation bind the normalized endpoint, bearer, header and configuration
/// incarnation. Pass the whole snapshot back for atomic compare-and-act; never
/// reconstruct it from a successful report (which has already settled).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcPendingSnapshot {
    pub scope: String,
    pub generation: String,
    pub manifest: String,
    pub request_id: String,
    pub head: u64,
}

/// Durable, local-only identity of a header-mismatched declaration inside the
/// current authenticated vault's scoped journal. Returned only by
/// [`Vault::gc_declare_mismatched`] when the journal authenticates with the
/// current vault/scope/generation, the stored declaration and live-id rows are
/// structurally intact, and `recorded_vault_etag != current_vault_etag`.
///
/// `fingerprint` is a vault-keyed BLAKE3 binding over the full inspected record
/// and current scope/generation/header; `confirmation` is a fresh, single-use,
/// session-bound nonce. Pass both back to [`Vault::gc_declare_recover_mismatched`]
/// in the same unlocked session to clear the mismatched record locally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcMismatchedRecord {
    pub scope: String,
    pub generation: String,
    pub manifest: String,
    pub request_id: String,
    pub head: u64,
    pub recorded_vault_etag: String,
    pub current_vault_etag: String,
    pub fingerprint: String,
    pub confirmation: String,
}

/// In-memory, session-bound single-use confirmation minted by
/// [`Vault::gc_declare_mismatched`]. Dropped automatically on lock, reset or
/// vault close, and invalidated by any session epoch advance (e.g. `configure`).
#[derive(Clone, PartialEq, Eq)]
pub(super) struct GcMismatchedConfirmation {
    epoch: u64,
    fingerprint: String,
    confirmation: String,
}

struct GcRecord {
    frozen: GcFrozen,
    created_s: i64,
}

struct GcContext {
    path: PathBuf,
    local: LocalKey,
    scope: String,
    generation: String,
    cursor: u64,
    vault_etag: String,
}

impl GcContext {
    fn snapshot(&self, frozen: &GcFrozen) -> GcPendingSnapshot {
        GcPendingSnapshot {
            scope: self.scope.clone(),
            generation: self.generation.clone(),
            manifest: frozen.digest.clone(),
            request_id: frozen.request.clone(),
            head: frozen.head,
        }
    }

    fn validate(&self, frozen: &GcFrozen) -> Result<()> {
        if frozen.head != self.cursor || frozen.vault_etag != self.vault_etag {
            return Err(SsyncError::Conflict(
                "stale GC declaration head or header".into(),
            ));
        }
        Ok(())
    }
}

/// One candidate entry of the frozen report, for display only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcCandidate {
    pub id: String,
    pub bytes: u64,
}

/// The frozen report of a completed plan declaration. Never an authority to
/// reclaim: v1 vaults are never sweepable and the client has no sweep path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcReport {
    pub plan: String,
    /// Frozen declaration digest paired with `request_id` for exact retry.
    pub manifest: String,
    /// Request identity used for this exact declaration.
    pub request_id: String,
    pub state: String,
    pub head: u64,
    pub declared_ids: u64,
    pub pages: u64,
    pub digest: String,
    pub status: ssync_net::GcStatus,
    /// First [`DISPLAY_CANDIDATES`] candidates for display. Never proof of
    /// unreferenced content; the server inventory minus the declared union.
    pub candidates: Vec<GcCandidate>,
    pub candidate_count: u64,
    pub candidate_bytes: u64,
    pub candidates_truncated: bool,
}

/// Result of the confirmed GC inspection flow.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)] // GcReport rides with short marker variants only
pub enum GcInspection {
    /// The remote does not offer GC plans to this bearer.
    Unsupported,
    /// The local catalog is not at the verified log head; sync first.
    NotCurrent,
    Done(GcReport),
}

/// Completion receipt of an authorized physical GC sweep (`POST /v2/gc/plans/{id}/sweep`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcSweepReport {
    pub plan: String,
    pub manifest_digest: String,
    pub request_id: String,
    pub etag: String,
    pub head: u64,
    pub declared_ids: u64,
    pub reclaimed_ids: u64,
    pub reclaimed_bytes: u64,
}

/// Outcome of a physical GC sweep operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GcSweepOutcome {
    /// The remote does not support GC or physical sweep (`gc != "sweep"`).
    Unsupported,
    /// An empty vault (`cursor == 0`) or local catalog is behind remote log head.
    NotCurrent,
    /// The plan sealed cleanly, but the server has not yet authorized physical sweep
    /// (e.g. `grace_pending`, `legacy_v1`, `sweep_disabled`, `unsafe_coverage`, or `stale`).
    NotSweepable {
        plan: String,
        manifest_digest: Option<String>,
        reason: Option<String>,
        not_before: Option<u64>,
        candidate_count: u64,
        candidate_bytes: u64,
    },
    /// Physical sweep succeeded (or replayed idempotently).
    Swept(GcSweepReport),
}

/// Result of a validated bootstrap attempt. `head` is the sequence the live
/// catalog was installed at (checkpoint sequence plus the whole tail replay);
/// the counters and warnings cover exactly the tail replay.
pub(super) struct Bootstrap {
    pub(super) head: u64,
    pub(super) applied: u64,
    pub(super) rejected: u64,
    pub(super) changed: bool,
    pub(super) warnings: Vec<crate::index::Warning>,
}

/// A full-log replay in a private scratch catalog: the verified history, its
/// prefix digest, and the pre-checked streaming size budget `(compact, (rows_len, full_len))`.
struct Replay {
    head: u64,
    chain: fmt::Hash,
    encoding: Option<(bool, (u64, u64))>,
    attempt: Attempt,
}

/// Replay counters a bootstrap install reports for the tail it replayed.
#[derive(Default, Clone)]
struct Counters {
    applied: u64,
    rejected: u64,
    changed: bool,
}

/// One private bootstrap/replay attempt. The scratch catalog is a separate
/// SQLCipher database in the vault directory, encrypted with the same local
/// key, laid out exactly like the live store. Every path out of this struct —
/// success, cancellation, transport failure, a semantic impossibility, a
/// panic — removes the file, so the live store never holds an intermediate
/// checkpoint state and a process loss leaves at most an encrypted scratch
/// file that the next attempt sweeps.
struct Attempt {
    db: Option<rusqlite::Connection>,
    path: PathBuf,
}

impl Attempt {
    const PREFIX: &'static str = ".ssync-bootstrap-";

    fn connection(&mut self) -> &mut rusqlite::Connection {
        self.db.as_mut().expect("attempt connection is open")
    }

    fn create(data: &Path, local: &LocalKey) -> Result<Self> {
        // A leftover scratch database is a discarded attempt: sweep it before
        // starting. The attempt mutex serializes callers in this process and
        // the vault directory lock excludes every other process.
        for entry in fs::read_dir(data)? {
            let entry = entry?;
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with(Self::PREFIX)
            {
                Self::remove(&entry.path());
            }
        }
        let path = data.join(format!(
            "{}{}",
            Self::PREFIX,
            hex::encode(fmt::random_id()?)
        ));
        // Never adopt a concurrent attempt's file: create is exclusive.
        fs::File::create_new(&path)?;
        let db = crate::open_encrypted(&path, local, OpenFlags::SQLITE_OPEN_READ_WRITE)?
            .ok_or_else(|| crate::index::corrupt("scratch store failed authentication"))?;
        // Same layout as the live store, so the replay and the final state
        // read see an identical schema. Journal-mode DELETE keeps the scratch
        // self-contained: removal is one file plus, at most, a transient
        // rollback journal.
        db.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;")?;
        db.execute_batch(include_str!("schema.sql"))?;
        db.execute_batch(include_str!("name_triggers.sql"))?;
        db.execute_batch(include_str!("accounting.sql"))?;
        db.execute_batch(include_str!("pin_summary.sql"))?;
        db.execute(
            "INSERT INTO config(singleton,url,token,device) VALUES(1,'','','')",
            [],
        )?;
        Ok(Self { db: Some(db), path })
    }

    /// Remove a scratch database and any side file it may still have.
    fn remove(path: &Path) {
        for suffix in ["", "-journal", "-wal", "-shm"] {
            let mut name = path.as_os_str().to_os_string();
            name.push(suffix);
            let _ = fs::remove_file(PathBuf::from(name));
        }
        if let Some(dir) = path.parent() {
            let _ = File::open(dir).and_then(|d| d.sync_all());
        }
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        // Best effort: a failed removal is swept by the next attempt and by
        // the next Vault::open.
        self.db = None;
        Self::remove(&self.path);
    }
}

struct SourceFrames {
    needed: std::collections::BTreeMap<u64, fmt::Id>,
    captured: std::collections::BTreeMap<u64, Vec<u8>>,
    bytes: usize,
}
impl SourceFrames {
    fn new(needed: std::collections::BTreeMap<u64, fmt::Id>) -> Self {
        Self {
            needed,
            captured: std::collections::BTreeMap::new(),
            bytes: 0,
        }
    }

    fn capture(&mut self, entry: ssync_net::LogEntry) -> Option<()> {
        let Some(expected_rid) = self.needed.remove(&entry.seq) else {
            return Some(());
        };
        if expected_rid != entry.record_id {
            return None;
        }
        self.bytes = self.bytes.checked_add(entry.payload.len())?;
        if self.bytes > ck::MAX_COMPACT_PLAINTEXT {
            return None;
        }
        self.captured.insert(entry.seq, entry.payload);
        Some(())
    }
}

impl Vault {
    /// Ask the server for its storage-extension capabilities. `None` when the
    /// route is absent or every capability is off (a plain v1 server).
    pub fn storage_features(&self) -> Result<Option<StorageFeatures>> {
        let request = self.unlocked()?.request()?;
        let features = match self.remote_read(
            || self.resume(&request).map(drop),
            || request.remote.storage_features(),
        )? {
            Ok(f) => f,
            // A plain v1 server: the route is absent, every extension off.
            Err(RemoteError::NotFound) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        Ok(match features {
            f if f.checkpoint || f.gc.is_some() => Some(f),
            _ => None,
        })
    }

    /// Publish the catalog state at the verified log head as an encrypted
    /// checkpoint. The sealed state is never read off the live catalog alone:
    /// the exact authenticated prefix is first replayed into a private scratch
    /// catalog, the prefix chain is recomputed over every frame of the whole
    /// log, and the live catalog must equal that replayed state before
    /// anything is sealed ("equal cursor is not history equality"). Nothing
    /// here caches anchors; every call re-derives the full history.
    pub fn publish_checkpoint(&self) -> Result<PublishOutcome> {
        // The original surface keeps its contract: a role refusal of the PUT
        // is reported like every other per-bearer refusal.
        Ok(self.publish()?.unwrap_or(PublishOutcome::Unsupported))
    }

    /// Opt-in maintenance policy. Call after successful sync on a trusted
    /// publisher. A missing slot or one at least `min_gap` records behind is
    /// eligible; publication still runs the full independent safety checks.
    pub fn auto_checkpoint(&self, min_gap: u64) -> Result<Option<PublishOutcome>> {
        let min_gap = min_gap.max(1);
        let request = self.unlocked()?.request()?;
        let head = self.resume(&request)?.cursor()?;
        if head < min_gap {
            return Ok(None);
        }
        match self.remote_read(
            || self.resume(&request).map(drop),
            || request.remote.storage_features(),
        )? {
            Ok(features) if features.checkpoint => (),
            Ok(_) | Err(RemoteError::NotFound | RemoteError::Forbidden) => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let current = match self.remote_read(
            || self.resume(&request).map(drop),
            || request.remote.get_checkpoint(),
        )? {
            Ok(slot) => slot.map_or(0, |c| c.seq),
            Err(RemoteError::NotFound | RemoteError::Forbidden) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if head.saturating_sub(current) < min_gap {
            return Ok(None);
        }
        drop(self.resume(&request)?);
        self.publish_at(&request)
            .map(|result| Some(result.unwrap_or(PublishOutcome::Unsupported)))
    }

    /// The standalone typed publication. Identical to [`Self::publish_checkpoint`]
    /// except for the checkpoint `PUT`'s refusals: a `403` (`forbidden` or
    /// `read_only`, a credential whose role may not write) is the typed
    /// [`CheckpointPublishError::Forbidden`], while a `404` (checkpoint off or
    /// not a publisher) stays [`PublishOutcome::Unsupported`]. Neither is
    /// retried and neither touches the slot.
    pub fn publish_checkpoint_typed(
        &self,
    ) -> std::result::Result<PublishOutcome, CheckpointPublishError> {
        self.publish()?
            .map_err(|PutForbidden| CheckpointPublishError::Forbidden)
    }

    fn publish(&self) -> Result<std::result::Result<PublishOutcome, PutForbidden>> {
        let request = self.unlocked()?.request()?;
        self.publish_at(&request)
    }

    fn publish_at(
        &self,
        request: &Request,
    ) -> Result<std::result::Result<PublishOutcome, PutForbidden>> {
        let features = match self.remote_read(
            || self.resume(request).map(drop),
            || request.remote.storage_features(),
        )? {
            Ok(f) => f,
            // A plain v1 server and a bearer the server declines outright are
            // the same outcome for the caller: no publication is possible.
            Err(RemoteError::NotFound | RemoteError::Forbidden) => {
                return Ok(Ok(PublishOutcome::Unsupported));
            }
            Err(e) => return Err(e.into()),
        };
        if !features.checkpoint {
            return Ok(Ok(PublishOutcome::Unsupported));
        }
        let max = features
            .max_checkpoint_bytes
            .unwrap_or(ssync_net::MAX_CHECKPOINT_BYTES as u64)
            .min(ssync_net::MAX_CHECKPOINT_BYTES as u64);
        // Replay the exact authenticated prefix into a private scratch
        // catalog: authenticates every frame, folds the prefix chain and
        // produces the sealed state as a faithful reducer output.
        let replayed = match self.replay_verified_prefix(request, max)? {
            Some(replay) => replay,
            None => return Ok(Ok(PublishOutcome::Unverified)),
        };
        let Replay {
            head,
            chain,
            encoding: replay_encoding,
            mut attempt,
        } = replayed;
        // An empty log has no state worth sealing.
        if head == 0 {
            return Ok(Ok(PublishOutcome::Empty));
        }
        // The local catalog has to sit at the head this replay ended at.
        let cursor = {
            let g = self.resume(request)?;
            g.cursor()?
        };
        if head != cursor {
            return Ok(Ok(PublishOutcome::NotCurrent));
        }
        // Equal cursor is not history equality: the live catalog must be the
        // very state the verified prefix reduces to. Compare cursor-to-cursor
        // across all four state tables without materializing `CheckpointState`.
        let header = {
            let g = self.resume(request)?;
            g.0.configured.clone().ok_or(SsyncError::NotConfigured)?
        };
        let header_digest = *blake3::hash(&header).as_bytes();
        let vault = {
            let g = self.resume(request)?;
            *g.header()?.vault_id()
        };
        let matches = self.work(
            request,
            |g| {
                Ok((
                    g.cursor()?,
                    g.0.configured.clone().ok_or(SsyncError::NotConfigured)?,
                ))
            },
            |disk, (at, configured), stop| {
                if at != head || configured != header {
                    return Err(SsyncError::Cancelled);
                }
                let scratch = attempt.connection();
                for sql in STATE_ROWS {
                    if !same_rows(&disk.db, scratch, sql, stop)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            },
            |_, value| Ok(value),
        )?;
        if !matches {
            drop(attempt);
            tracing::warn!(
                head,
                "catalog diverged from the verified prefix; refusing to publish"
            );
            return Ok(Ok(PublishOutcome::Diverged));
        }
        let Some((compact, (rows_len, full_len))) = replay_encoding else {
            drop(attempt);
            return Ok(Ok(PublishOutcome::TooLarge));
        };
        let stop = std::sync::atomic::AtomicBool::new(false);
        let ck_header = ck::CheckpointHeader {
            seq: head,
            vault,
            prefix: chain,
            header_digest,
        };
        let capacity = (if compact { rows_len } else { full_len }) as usize;
        let encoded =
            encode_db_state_streaming(attempt.connection(), ck_header, compact, capacity, &stop)?;
        // Drop and unlink the scratch SQLCipher DB before allocating ciphertext for sealing.
        drop(attempt);
        let Some(encoded) = encoded else {
            return Ok(Ok(PublishOutcome::TooLarge));
        };
        if encoded.len() as u64 + ck::ENVELOPE_OVERHEAD > max {
            return Ok(Ok(PublishOutcome::TooLarge));
        }
        let sealed = {
            let key = {
                let g = self.resume(request)?;
                g.master()?.checkpoint_key()
            };
            let aad = ck::envelope_aad(&vault, head, &chain, &header_digest);
            ck::seal(&key, &aad, &encoded)?
        };
        drop(encoded);
        self.store_publication(request, head, &chain, sealed)
    }

    /// CAS publication against the server slot, resolving every ambiguous
    /// reply by an exact-bytes GET. One replace attempt at most.
    fn store_publication(
        &self,
        request: &Request,
        seq: u64,
        chain: &fmt::Hash,
        sealed: Vec<u8>,
    ) -> Result<std::result::Result<PublishOutcome, PutForbidden>> {
        let vault_etag = {
            let g = self.resume(request)?;
            let configured = g.0.configured.as_ref().ok_or(SsyncError::NotConfigured)?;
            blake3::hash(configured).to_hex().to_string()
        };
        let served_exactly = |tuple: &ssync_net::CheckpointTuple| -> bool {
            // A lost reply can only come back as *this* publication: the same
            // ciphertext, the same sequence, the same prefix digest, bound to
            // the same header, with an ETag that hashes to the bytes.
            tuple.bytes == sealed
                && tuple.seq == seq
                && tuple.prefix == *chain
                && tuple.vault_etag == vault_etag
                && tuple.etag.as_str() == blake3::hash(&sealed).to_hex().as_str()
        };
        let check = || self.resume(request).map(drop);
        // A bearer the server declines outright can never publish or read back:
        // a definite per-bearer refusal, not a transient failure.
        let current = match self.remote_read(check, || request.remote.get_checkpoint()) {
            Ok(Err(RemoteError::Forbidden)) => return Ok(Ok(PublishOutcome::Unsupported)),
            other => other??,
        };
        let if_match = match &current {
            None => None,
            Some(tuple) => {
                if tuple.seq > seq {
                    return Ok(Ok(PublishOutcome::Superseded { seq: tuple.seq }));
                }
                // Exact bytes and bindings at an equal sequence: a lost reply
                // came back.
                if served_exactly(tuple) {
                    return Ok(Ok(PublishOutcome::Published {
                        seq: tuple.seq,
                        etag: tuple.etag.clone(),
                    }));
                }
                // Equal or older: replacing is contract-legal (S >= stored S).
                Some(tuple.etag.clone())
            }
        };
        let prefix_hex = hex::encode(chain);
        let sent = self.remote_read(check, || {
            request.remote.put_checkpoint(
                &sealed,
                seq,
                &vault_etag,
                &prefix_hex,
                if_match.as_deref(),
            )
        });
        let published = match sent {
            Ok(Ok(etag)) => Some(etag),
            // Another publisher won the slot between GET and PUT, or the
            // reply was lost entirely. Resolve exactly by GET-and-compare;
            // never a blind re-PUT.
            Ok(Err(RemoteError::PreconditionFailed | RemoteError::Network(_))) => None,
            // 404: checkpoint off, or this bearer holds the shared credential
            // but the operator has not listed it as a publisher. A definite,
            // per-bearer refusal, not a transient failure and never a reason
            // to retry.
            Ok(Err(RemoteError::NotFound)) => return Ok(Ok(PublishOutcome::Unsupported)),
            // 403 (`forbidden` / `read_only`): the credential's role may not
            // write, decided before the body or publisher list is examined.
            // Equally definite and never retried; typed apart from 404 so
            // the caller can tell a read-only bearer from a disabled slot.
            Ok(Err(RemoteError::Forbidden)) => return Ok(Err(PutForbidden)),
            Ok(Err(e)) => return Err(e.into()),
            Err(e) => return Err(e),
        };
        if published.is_none() {
            let now = match self.remote_read(check, || request.remote.get_checkpoint()) {
                Ok(Err(RemoteError::Forbidden)) => return Ok(Ok(PublishOutcome::Unsupported)),
                other => other??,
            };
            return Ok(Ok(match now {
                Some(ref tuple) if served_exactly(tuple) => PublishOutcome::Published {
                    seq: tuple.seq,
                    etag: tuple.etag.clone(),
                },
                Some(tuple) if tuple.seq > seq => PublishOutcome::Superseded { seq: tuple.seq },
                _ => PublishOutcome::Unresolved,
            }));
        }
        Ok(Ok(PublishOutcome::Published {
            seq,
            etag: published.unwrap(),
        }))
    }

    /// Replay the entire log into a private scratch catalog, authenticating
    /// every frame and folding the exact frame bytes into the prefix chain.
    /// The returned state is the reducer output over that verified history —
    /// never a copy of the live catalog. `Ok(None)` marks unverified history:
    /// any authentication failure or duplicated record id refuses to derive a
    /// sealed state over it.
    fn replay_verified_prefix(&self, request: &Request, max: u64) -> Result<Option<Replay>> {
        let check = || self.resume(request).map(drop);
        let (key, vault, queries, data) = {
            let g = self.resume(request)?;
            (
                g.master()?.log_key(),
                *g.header()?.vault_id(),
                g.queries.clone(),
                g.0.data.clone(),
            )
        };
        // The scratch attempt owns its connection and removes its file on
        // every path out, including cancellation and transport failure.
        let local = {
            let g = self.resume(request)?;
            g.master()?.local_key()
        };
        let mut attempt = Attempt::create(&data, &local)?;
        let path = attempt.path.clone();
        let db = attempt.connection();
        let stop = std::sync::atomic::AtomicBool::new(false);
        let mut after = 0u64;
        let mut chain = ck::prefix_initial();
        let result = (|| {
            loop {
                let page = self.remote_read(check, || {
                    request.remote.read_log(
                        after,
                        ssync_net::MAX_LOG_LIMIT,
                        crate::index::LOG_PAGE_BYTES,
                    )
                })??;
                let head = page.head_seq;
                if head < after || (head > after && page.entries.is_empty()) {
                    return Err(SsyncError::Protocol("invalid log head".into()));
                }
                let (at, next_chain, warnings) = crate::index::apply_page(
                    db, &path, false, page, after, &key, vault, &queries, &stop, chain,
                )?;
                // A state may only be sealed over fully authenticated history:
                // a frame that fails authentication or a record id replayed at a
                // different sequence makes the served log unverified.
                if warnings.iter().any(|w| {
                    matches!(
                        w,
                        crate::index::Warning::InvalidFrame(..) | crate::index::Warning::Replay(..)
                    )
                }) {
                    return Ok(None);
                }
                chain = next_chain;
                after = at;
                if after == head {
                    let lens = encoded_lens(db)?;
                    let enc = encoding(lens, max).and_then(|c| lens.map(|l| (c, l)));
                    return Ok(Some((head, chain, enc)));
                }
            }
        })();
        Ok(result?.map(|(head, chain, encoding)| Replay {
            head,
            chain,
            encoding,
            attempt,
        }))
    }

    /// The prefix digest recomputed through `seq` over the frames the server
    /// actually serves (pages from `first` onward). Every frame is
    /// authenticated; any corruption is `Ok(None)` — the replay fallback
    /// handles it, the hint never gets to.
    #[allow(clippy::too_many_arguments)]
    fn prefix_through(
        &self,
        request: &Request,
        key: &ssync_format::LogKey,
        vault: &ssync_format::Id,
        seq: u64,
        mut page: ssync_net::LogPage,
        sources: &mut SourceFrames,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Option<fmt::Hash>> {
        let mut after: u64 = 0;
        let mut chain = ck::prefix_initial();
        loop {
            if page.head_seq < seq || page.entries.is_empty() {
                return Err(SsyncError::Protocol(
                    "checkpoint beyond the log head".into(),
                ));
            }
            for entry in page.entries {
                if Some(entry.seq) != after.checked_add(1) || entry.seq > page.head_seq {
                    return Err(SsyncError::Protocol("out-of-order log page".into()));
                }
                match fmt::open_record(key, vault, &entry.record_id, &entry.payload) {
                    Ok(_) => {}
                    Err(e) if e.is_corruption() => return Ok(None),
                    Err(e) => return Err(e.into()),
                }
                chain = ck::prefix_next(
                    &chain,
                    &ck::frame_bytes(entry.seq, &entry.record_id, &entry.payload),
                );
                after = entry.seq;
                if sources.capture(entry).is_none() {
                    return Ok(None);
                }
                if after == seq {
                    return Ok(sources.needed.is_empty().then_some(chain));
                }
            }
            page = self.remote_read(check, || {
                request.remote.read_log(
                    after,
                    ssync_net::MAX_LOG_LIMIT,
                    crate::index::LOG_PAGE_BYTES,
                )
            })??;
        }
    }

    /// Try to install a server checkpoint into an empty catalog — but only
    /// when the operator has opted in to trusting the publisher for this
    /// session. The hint is validated independently before anything is
    /// installed: the sealed prefix digest is recomputed through the
    /// checkpoint sequence over the frames the server actually serves, and
    /// the checkpoint sequence must lie within a sampled head. The install
    /// and the entire tail replay then run in a private scratch catalog that
    /// is discarded atomically on cancellation, process loss, transport
    /// failure or an impossible tail; only a fully validated attempt reaches
    /// the live store, in one transaction. Returns the validated outcome, or
    /// `None` when the checkpoint is absent, stale, unreadable, untrusted,
    /// unbindable or the attempt failed — in every one of those cases the
    /// caller falls back to a clean full replay and the live store is
    /// untouched. Never throws on checkpoint content: a hostile or damaged
    /// checkpoint is a *fallback*, not an error.
    pub(super) fn bootstrap_checkpoint(
        &self,
        request: &Request,
        header_bytes: &[u8],
        header_etag: &str,
        caller_check: &dyn Fn() -> Result<()>,
    ) -> Result<Option<Bootstrap>> {
        let check = || {
            caller_check()?;
            self.resume(request).map(drop)
        };
        // Trust-in-author gate: a checkpoint is another device's claim about
        // history, and the shared bearer alone is not a publisher to trust.
        // Without this session's explicit consent the hint is never fetched.
        if !self.checkpoint_trust() {
            return Ok(None);
        }
        // The single capability probe: a plain v1 server, a disabled cache or
        // an empty slot all answer 404, which leaves the replay untouched.
        // Any other probe failure is a transient signal for full replay, not
        // an error. A body larger than the wire maximum is refused by the
        // HTTP layer itself.
        let tuple = match self.remote_read(check, || request.remote.get_checkpoint()) {
            Ok(Ok(Some(tuple))) => tuple,
            _ => return Ok(None),
        };
        // Wire metadata pre-checks: the publication must be bound to the very
        // header this session verified, at a non-zero sequence.
        if tuple.vault_etag != header_etag || tuple.seq == 0 {
            return Ok(None);
        }
        let header_digest = *blake3::hash(header_bytes).as_bytes();
        let (key, vault, cursor) = {
            let g = self.resume(request)?;
            (
                g.master()?.checkpoint_key(),
                *g.header()?.vault_id(),
                g.cursor()?,
            )
        };
        // Never reset a good cursor: bootstrap only fills an empty catalog.
        if cursor != 0 {
            return Ok(None);
        }
        let aad = ck::envelope_aad(&vault, tuple.seq, &tuple.prefix, &header_digest);
        let opened = match ck::open(&key, &aad, &tuple.bytes) {
            Ok(plain) => plain,
            Err(_) => return Ok(None),
        };
        let (plain, compact) = match ck::unwrap_bootstrap_plaintext(opened) {
            Ok(unwrapped) => unwrapped,
            // Unsupported version or damaged zstd frame: clean fallback, never an error.
            Err(_) => return Ok(None),
        };
        let (ck_header, needed_sources) = match ck::inspect_checkpoint_stream(&plain, compact) {
            Ok(inspected) => inspected,
            Err(_) => return Ok(None),
        };
        // The sealed state must independently repeat every binding.
        if ck_header.seq != tuple.seq
            || ck_header.vault != vault
            || ck_header.prefix != tuple.prefix
            || ck_header.header_digest != header_digest
        {
            return Ok(None);
        }
        // Sample the head before deriving anything from the hint: a sequence
        // beyond the served log can never be installed on it.
        let first = self.remote_read(check, || {
            request
                .remote
                .read_log(0, ssync_net::MAX_LOG_LIMIT, crate::index::LOG_PAGE_BYTES)
        })??;
        let first_head = first.head_seq;
        if ck_header.seq > first_head {
            return Ok(None);
        }
        // Bind the hint to *this* server's history: recompute the prefix
        // digest through the sealed sequence over the served frames.
        let log_key = {
            let g = self.resume(request)?;
            g.master()?.log_key()
        };
        let seq = ck_header.seq;
        let mut sources = SourceFrames::new(needed_sources);
        let mut chain = match self.prefix_through(
            request,
            &log_key,
            &vault,
            seq,
            first,
            &mut sources,
            &check,
        )? {
            Some(chain) => chain,
            None => return Ok(None),
        };
        if chain != ck_header.prefix {
            return Ok(None);
        }
        let rehydrated = sources.captured;
        // Private attempt: install at S and replay the whole tail into the
        // scratch catalog. Any failure below discards it and falls back to a
        // clean full replay; the live store stays an empty catalog.
        let tail = self.remote_read(check, || {
            request.remote.read_log(
                seq,
                ssync_net::MAX_LOG_LIMIT,
                crate::index::LOG_PAGE_BYTES,
            )
        })??;
        if tail.head_seq < first_head || (tail.entries.is_empty() && tail.head_seq != seq) {
            return Ok(None);
        }
        // A complete tail already in memory can be reduced in the very same
        // live transaction as the checkpoint. Stream rows straight from `plain`
        // into SQLite without materializing `CheckpointState`.
        if tail.entries.last().map_or(seq, |entry| entry.seq) == tail.head_seq {
            let header = header_bytes.to_vec();
            let installed = self.work(
                request,
                |g| Ok((g.queries.clone(), g.cursor()?, g.0.configured.clone())),
                |disk, (queries, cursor, configured), stop| {
                    if cursor != 0 || configured != Some(header) {
                        return Err(SsyncError::Cancelled);
                    }
                    let tx = disk.db.transaction()?;
                    let staging = queries.staging();
                    install_streamed_rows(
                        &tx,
                        &plain,
                        &rehydrated,
                        Counters::default(),
                        stop,
                    )?;
                    let (head, _, warnings) = if tail.entries.is_empty() {
                        (seq, chain, Vec::new())
                    } else {
                        crate::index::apply_in_transaction(
                            &tx,
                            &disk.index_path,
                            false,
                            tail,
                            seq,
                            &log_key,
                            vault,
                            stop,
                            chain,
                        )?
                    };
                    let done =
                        tx.query_row("SELECT applied,rejected,changed FROM config", [], |r| {
                            Ok(Bootstrap {
                                head,
                                applied: r.get(0)?,
                                rejected: r.get(1)?,
                                changed: r.get(2)?,
                                warnings,
                            })
                        })?;
                    drop(staging);
                    tx.commit()?;
                    Ok(done)
                },
                |_, done| Ok(done),
            );
            return match installed {
                Ok(done) => Ok(Some(done)),
                Err(e) if bootstrap_fallback(&e) => Ok(None),
                Err(e) => Err(e),
            };
        }
        let (mut final_attempt, final_seq, totals, warnings) = {
            let (data, queries, local) = {
                let g = self.resume(request)?;
                (g.0.data.clone(), g.queries.clone(), g.master()?.local_key())
            };
            let stop = std::sync::atomic::AtomicBool::new(false);
            let _guard = self
                .bootstrap
                .lock()
                .map_err(|_| SsyncError::Io("bootstrap mutex poisoned".into()))?;
            let mut attempt = Attempt::create(&data, &local)?;
            let path = attempt.path.clone();
            let db = attempt.connection();
            let installed = (|| {
                {
                    let tx = db.transaction()?;
                    let staging = queries.staging();
                    install_streamed_rows(&tx, &plain, &rehydrated, Counters::default(), &stop)?;
                    drop(staging);
                    tx.commit()?;
                }
                // Free the plaintext buffer and rehydrated source map before tail replay.
                drop(plain);
                drop(rehydrated);
                let mut after = seq;
                let mut greatest = first_head;
                let mut warnings = Vec::new();
                let mut first_tail = Some(tail);
                loop {
                    let page = match first_tail.take() {
                        Some(page) => page,
                        None => self.remote_read(check, || {
                            request.remote.read_log(
                                after,
                                ssync_net::MAX_LOG_LIMIT,
                                crate::index::LOG_PAGE_BYTES,
                            )
                        })??,
                    };
                    let head = page.head_seq;
                    if head < greatest {
                        return Err(SsyncError::Protocol("server head moved backwards".into()));
                    }
                    let (at, tail_chain, page_warnings) = crate::index::apply_page(
                        db, &path, false, page, after, &log_key, vault, &queries, &stop, chain,
                    )?;
                    warnings.extend(page_warnings);
                    chain = tail_chain;
                    after = at;
                    greatest = greatest.max(head);
                    if after == head {
                        if !encoded_lens(db)?
                            .is_some_and(|(_, full)| full <= 2 * ck::MAX_COMPACT_PLAINTEXT as u64)
                        {
                            return Err(SsyncError::Protocol(
                                "checkpoint attempt state too large".into(),
                            ));
                        }
                        let final_seq: u64 =
                            db.query_row("SELECT cursor FROM config", [], |r| r.get(0))?;
                        let totals =
                            db.query_row("SELECT applied,rejected,changed FROM config", [], |r| {
                                Ok(Counters {
                                    applied: r.get(0)?,
                                    rejected: r.get(1)?,
                                    changed: r.get::<_, i64>(2)? != 0,
                                })
                            })?;
                        return Ok((final_seq, totals, warnings));
                    }
                }
            })();
            let (final_seq, totals, warnings) = match installed {
                Ok(ok) => ok,
                Err(e) if bootstrap_fallback(&e) => {
                    tracing::warn!(%e, "checkpoint attempt failed; full replay");
                    return Ok(None);
                }
                Err(e) => return Err(e),
            };
            (attempt, final_seq, totals, warnings)
        };
        // Stream rows cursor-to-cursor from `final_attempt` directly into the live
        // store transaction without materializing `CheckpointState` in RAM.
        let header = header_bytes.to_vec();
        let installed = self.work(
            request,
            |g| {
                Ok((
                    g.queries.clone(),
                    g.cursor()?,
                    g.0.configured.clone().ok_or(SsyncError::NotConfigured)?,
                ))
            },
            |disk, (queries, cursor, configured), stop| {
                if cursor != 0 || configured != header {
                    return Err(SsyncError::Protocol(
                        "catalog changed during bootstrap".into(),
                    ));
                }
                copy_catalog_rows(
                    final_attempt.connection(),
                    &mut disk.db,
                    &queries,
                    final_seq,
                    totals.clone(),
                    stop,
                )
            },
            |_, ()| Ok(()),
        );
        drop(final_attempt);
        match installed {
            Ok(()) => {
                tracing::info!(
                    head = final_seq,
                    REDUCER_VERSION,
                    "checkpoint installed and tail replay validated"
                );
                Ok(Some(Bootstrap {
                    head: final_seq,
                    applied: totals.applied,
                    rejected: totals.rejected,
                    changed: totals.changed,
                    warnings,
                }))
            }
            // A concurrent writer won the empty catalog: fall back to a full
            // replay instead of racing it.
            Err(SsyncError::Protocol(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Local summary of what a GC declaration would cover. No network traffic.
    pub fn gc_live_preview(&self) -> Result<GcLivePreview> {
        let request = self.unlocked()?.request()?;
        self.work(
            &request,
            |g| g.cursor(),
            |disk, cursor, stop| {
                let count: u64 = if crate::history::has_version_blobs_table(&disk.db)? {
                    disk.db.query_row(
                        "SELECT count(*) FROM (
                             SELECT blob FROM chunks
                             UNION
                             SELECT thumb FROM nodes WHERE thumb IS NOT NULL
                             UNION
                             SELECT blob FROM version_blobs
                         )",
                        [],
                        |r| r.get(0),
                    )?
                } else {
                    disk.db.query_row(
                        "SELECT count(*) FROM (SELECT blob FROM chunks UNION SELECT thumb FROM nodes WHERE thumb IS NOT NULL)",
                        [],
                        |r| r.get(0),
                    )?
                };
                crate::work::check(stop)?;
                Ok(GcLivePreview {
                    live_ids: count,
                    cursor,
                })
            },
            |_, value| Ok(value),
        )
    }

    /// The confirmed GC action: declare the current-only live set of the
    /// catalog at the verified head, seal the plan and fetch the server's
    /// candidate report. Requires explicit operator consent upstream — the
    /// marks disclose the set of referenced blob hashes.
    ///
    /// The declaration is frozen first: one transaction inside the encrypted
    /// declaration journal writes the sorted live-id rows together with the
    /// head, the vault binding and a fresh request id, and commits before the
    /// first request leaves the device. Every network step repeats exactly
    /// that identity, so a lost reply or a process restart resumes the same
    /// plan with the same pages — the server replays an identical request
    /// instead of recording a second, different declaration, which it would
    /// answer with `busy` or `request_conflict`. A frozen declaration whose
    /// identity no longer matches the unlocked vault (the catalog moved past
    /// the frozen head, or the header changed) fails closed: an error that
    /// sends nothing, and the journal stays until the vault matches again or
    /// the declaration is discarded explicitly.
    pub fn gc_declare(&self) -> Result<GcInspection> {
        let _serial = self
            .gc_declaration
            .lock()
            .map_err(|_| SsyncError::Io("GC declaration mutex poisoned".into()))?;
        let request = self.unlocked()?.request()?;
        // Read-only local gates precede even capability discovery. Never create
        // an empty journal on a rejected stale declaration.
        let context = self.gc_context(&request)?;
        if let Some(ref frozen) = read_pending(&context)? {
            context.validate(frozen)?;
        }
        self.gc_declare_inner(&request, false, context, None)
    }

    /// [`Vault::gc_declare`] under a sticky caller cancel. Additive: the
    /// uncancellable form is unchanged.
    ///
    /// Identity is the same as `gc_declare`: an existing frozen declaration
    /// of this configuration is resumed exactly (same request id, head, pages
    /// and manifest) and never replaced; a stale one (moved head or header)
    /// fails closed with `Conflict` before any remote call or local write.
    /// Only when no declaration is pending is a new one frozen, and its
    /// identity commits to the encrypted journal before the first mutating
    /// request (the plan create) is sent.
    ///
    /// Cancellation is sticky and covers every phase: waiting for the GC
    /// lock or the writer lane (a queued call gives up without holding
    /// them), capability discovery, the head read, the live-set freeze (its
    /// page scan stops; its commit is fenced, so a cancelled freeze persists
    /// nothing and sends nothing), DNS/connect, send, response header and
    /// body (a private transport whose sockets are shut down), and retry
    /// backoff. Every journal write is fenced against [`CancelToken::cancel`],
    /// which waits out an in-progress bounded write; once `cancel` returns
    /// nothing more is sent and the journal is final for this call. All work
    /// runs on the caller's thread, so on return no task holds the session
    /// keys, the journal, the lane or the GC lock. A cancelled request whose
    /// remote completion is unknown (or known but not yet recorded) keeps the
    /// exact frozen identity: `gc_declare_pending` shows it and the next
    /// call, cancellable or not, replays the same request id and pages.
    pub fn gc_declare_cancellable(&self, cancel: &CancelToken) -> Result<GcInspection> {
        cancel.check()?;
        let _serial = self.gc_serial_cancellable(cancel)?;
        let mut request = self.unlocked()?.request()?;
        // Read-only local gates precede even capability discovery, exactly
        // like `gc_declare`; reading may roll back a hot journal, so fenced.
        let context = cancel.fenced(|| {
            let context = self.gc_context(&request)?;
            if let Some(ref frozen) = read_pending(&context)? {
                context.validate(frozen)?;
            }
            Ok(context)
        })?;
        self.gc_cancellable_transport(&mut request, cancel)?;
        self.gc_declare_inner(&request, false, context, Some(cancel))
    }

    /// Bind this call's remote to a private transport that both `cancel`
    /// and a vault lock shut down.
    fn gc_cancellable_transport(&self, request: &mut Request, cancel: &CancelToken) -> Result<()> {
        let stop = Arc::new(ssync_net::TransportInterrupt::new());
        cancel.register(&stop)?;
        // Lock retires the session's transfers, and with it this transport.
        self.resume(request)?.transfers.0.register(&stop)?;
        if let Some(remote) = request.remote.disposable(stop) {
            request.remote = remote;
        }
        Ok(())
    }

    /// Retry the exact existing declaration identified by its displayed
    /// (manifest, request_id) pair. A mismatch or absent freeze is rejected
    /// before network traffic; this path can never mint a replacement id.
    pub fn gc_declare_retry(&self, manifest: &str, request_id: &str) -> Result<GcInspection> {
        let _serial = self
            .gc_declaration
            .lock()
            .map_err(|_| SsyncError::Io("GC declaration mutex poisoned".into()))?;
        let request = self.unlocked()?.request()?;
        let context = self.gc_context(&request)?;
        let frozen = read_pending(&context)?
            .ok_or_else(|| SsyncError::Conflict("no frozen GC declaration to retry".into()))?;
        context.validate(&frozen)?;
        if frozen.digest != manifest || frozen.request != request_id {
            return Err(SsyncError::Conflict(
                "GC retry identity does not match the frozen declaration".into(),
            ));
        }
        // The compared identity is the one dispatched: the journal it names is
        // reopened, never re-derived from a header that may have moved since.
        self.gc_declare_inner(&request, true, context, None)
    }

    /// Read the current configuration's durable pending identity without network,
    /// database creation, migration, cleanup or writes. Missing means `None`.
    /// A stale head is still displayable, but cannot authorize retry or forget.
    /// The one exception to "no writes" is crash recovery: a hot rollback
    /// journal left by a process that died mid-commit is played back first
    /// (with the scoped key and the identity check), since no read-only open
    /// can proceed past it.
    pub fn gc_declare_pending(&self) -> Result<Option<GcPendingSnapshot>> {
        let _serial = self
            .gc_declaration
            .lock()
            .map_err(|_| SsyncError::Io("GC declaration mutex poisoned".into()))?;
        let request = self.unlocked()?.request()?;
        let context = self.gc_context(&request)?;
        Ok(read_pending(&context)?.map(|f| context.snapshot(&f)))
    }

    /// Compare the entire displayed snapshot and dispatch under the same lock.
    /// Any stale scope, generation, pair or head fails before *any* remote call
    /// or local write. This operation can never mint a new declaration.
    pub fn gc_declare_retry_if_current(&self, expected: GcPendingSnapshot) -> Result<GcInspection> {
        let _serial = self
            .gc_declaration
            .lock()
            .map_err(|_| SsyncError::Io("GC declaration mutex poisoned".into()))?;
        let request = self.unlocked()?.request()?;
        let (context, _) = self.gc_compare_pending(&request, &expected)?;
        self.gc_declare_inner(&request, true, context, None)
    }

    /// [`Vault::gc_declare_retry_if_current`] under a sticky caller cancel.
    ///
    /// Same atomic five-field compare (scope, generation, manifest, request
    /// id, head) plus context/head validation, under the same GC lock, before
    /// any remote call or local write; it can never mint a declaration and
    /// only ever resends the frozen request.
    ///
    /// Cancellation is sticky and covers every phase: waiting for the GC lock
    /// (a queued call gives up without ever holding it), capability
    /// discovery, DNS/connect, send, response header and body (a private
    /// transport whose sockets are shut down), and the retry backoff. After
    /// cancellation nothing more is sent and the declaration journal is not
    /// mutated: every journal write is fenced against [`CancelToken::cancel`],
    /// which waits out an in-progress bounded local write, so once `cancel`
    /// returns the journal is final for this call. All work runs on the
    /// caller's thread; on return no task holds the session keys, the
    /// journal or the GC lock. A cancelled request whose remote completion is
    /// unknown (or known but not yet recorded) keeps the exact frozen
    /// identity, so the next retry replays the same request id and pages.
    pub fn gc_declare_retry_if_current_cancellable(
        &self,
        expected: GcPendingSnapshot,
        cancel: &CancelToken,
    ) -> Result<GcInspection> {
        cancel.check()?;
        let _serial = self.gc_serial_cancellable(cancel)?;
        let mut request = self.unlocked()?.request()?;
        // Compare first: a stale snapshot is refused before any transport is
        // even built, exactly like the uncancellable path. The compare may
        // roll back a hot journal, so it is fenced like any journal write.
        let (context, _) = cancel.fenced(|| self.gc_compare_pending(&request, &expected))?;
        self.gc_cancellable_transport(&mut request, cancel)?;
        self.gc_declare_inner(&request, true, context, Some(cancel))
    }

    /// Wait for the GC declaration lock without outliving a cancellation: a
    /// queued caller polls and gives up the moment its token is cancelled.
    fn gc_serial_cancellable(&self, cancel: &CancelToken) -> Result<MutexGuard<'_, ()>> {
        loop {
            match self.gc_declaration.try_lock() {
                Ok(guard) => {
                    // Cancelled while acquiring: release at once.
                    cancel.check()?;
                    return Ok(guard);
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    cancel.sleep(std::time::Duration::from_millis(5))?;
                }
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    return Err(SsyncError::Io("GC declaration mutex poisoned".into()));
                }
            }
        }
    }

    /// Local-only compare-and-forget. Never aborts a server plan, and never
    /// removes a replacement declaration or another configuration's journal.
    pub fn gc_declare_forget_if_current(&self, expected: GcPendingSnapshot) -> Result<()> {
        let _serial = self
            .gc_declaration
            .lock()
            .map_err(|_| SsyncError::Io("GC declaration mutex poisoned".into()))?;
        let _lane = self.lane()?;
        let request = self.unlocked()?.request()?;
        let (context, frozen) = self.gc_compare_pending(&request, &expected)?;
        let _session = self.resume(&request)?;
        discard_exact(&context, &frozen)
    }

    fn gc_compare_pending(
        &self,
        request: &Request,
        expected: &GcPendingSnapshot,
    ) -> Result<(GcContext, GcFrozen)> {
        let context = self.gc_context(request)?;
        if expected.scope != context.scope || expected.generation != context.generation {
            return Err(SsyncError::Conflict("stale GC scope or generation".into()));
        }
        let frozen = read_pending(&context)?
            .ok_or_else(|| SsyncError::Conflict("no frozen GC declaration".into()))?;
        if context.snapshot(&frozen) != *expected {
            return Err(SsyncError::Conflict("stale GC pending snapshot".into()));
        }
        context.validate(&frozen)?;
        Ok((context, frozen))
    }

    fn gc_context(&self, request: &Request) -> Result<GcContext> {
        gc_context_of(&self.resume(request)?)
    }
}

/// The GC context of the session `g` guards, derived without re-entering the
/// shell mutex (callers that already hold it, e.g. under the writer lane).
fn gc_context_of(g: &Unlocked<'_>) -> Result<GcContext> {
    {
        let (url, token): (String, Zeroizing<String>) =
            g.db.query_row("SELECT url,token FROM config", [], |r| {
                Ok((r.get(0)?, Zeroizing::new(r.get(1)?)))
            })?;
        let header = g.0.configured.as_ref().ok_or(SsyncError::NotConfigured)?;
        let local = g.master()?.local_key();
        // Key the opaque fingerprint so filenames/API values are not offline
        // bearer-guessing or cross-installation correlation oracles.
        let domain_key = gc_journal_key(&local);
        let mut hash = blake3::Hasher::new_keyed(domain_key.as_bytes());
        for part in [url.as_bytes(), token.as_bytes(), header.as_slice()] {
            hash.update(&(part.len() as u64).to_le_bytes());
            hash.update(part);
        }
        let scope = hash.finalize().to_hex().to_string();
        let generation = gc_generation(&g.db)?;
        hash.update(generation.as_bytes());
        // Bind ciphertext too, not just its filename: a same-vault journal
        // copied from a different endpoint/incarnation must not authenticate.
        let scoped_key = Zeroizing::new(*hash.finalize().as_bytes());
        Ok(GcContext {
            path: g
                .0
                .data
                .join(format!("{GC_JOURNAL_PREFIX}{scope}-{generation}.db")),
            local: LocalKey::from_bytes(&scoped_key),
            scope,
            generation,
            cursor: g.cursor()?,
            vault_etag: blake3::hash(header).to_hex().to_string(),
        })
    }
}

/// A mismatch cannot use the frozen header as authority. Confirm that the
/// installed header still matches the authenticated, unlocked session.
fn recovery_context(session: &Unlocked<'_>) -> Result<GcContext> {
    let header = read_header(&session.0.data)?
        .ok_or_else(|| SsyncError::Corrupt("missing vault header".into()))?;
    if session.0.configured.as_deref() != Some(&header) {
        return Err(SsyncError::Conflict(
            "installed vault header changed".into(),
        ));
    }
    VaultHeader::from_json(&header)?
        .verify_with_master_key(session.master()?, session.header()?.vault_id())?;
    gc_context_of(session)
}

impl Vault {
    /// The current configuration's journal path and scoped key, for a test that
    /// must disturb the journal file from outside this process.
    #[cfg(test)]
    pub(crate) fn gc_journal_for_test(&self) -> Result<(PathBuf, LocalKey)> {
        let request = self.unlocked()?.request()?;
        let context = self.gc_context(&request)?;
        Ok((context.path, gc_journal_key(&context.local)))
    }

    fn gc_declare_inner(
        &self,
        request: &Request,
        retry_only: bool,
        carried: GcContext,
        cancel: Option<&CancelToken>,
    ) -> Result<GcInspection> {
        let cancelled = || cancel.map_or(Ok(()), CancelToken::check);
        // Journal writes are fenced: none starts after (or overlaps the end
        // of) a cancellation.
        let fenced = |f: &mut dyn FnMut() -> Result<()>| gc_fenced(cancel, f);
        let sleep = |delay| match cancel {
            Some(c) => c.sleep(delay),
            None => {
                std::thread::sleep(delay);
                Ok(())
            }
        };
        // Read-only local gates precede even capability discovery. Never create
        // an empty journal on a missing retry or a rejected stale declaration.
        // Every caller has already compared the pending declaration against this
        // exact context; dispatch reuses it rather than re-deriving scope, head
        // or header from state that may have moved in between.
        let context = carried;
        let check = || {
            cancelled()?;
            let g = self.resume(request)?;
            if g.cursor()? != context.cursor {
                return Err(SsyncError::Conflict(
                    "catalog moved during GC declaration".into(),
                ));
            }
            // The journal scope binds the vault header. A header published by a
            // concurrent sync is fenced exactly like a cursor move, before any
            // remote call, so the frozen body is never sent under another header.
            let header = g.0.configured.as_ref().ok_or(SsyncError::NotConfigured)?;
            if blake3::hash(header).to_hex().to_string() != context.vault_etag {
                return Err(SsyncError::Conflict(
                    "vault header changed during GC declaration".into(),
                ));
            }
            Ok(())
        };
        let features = match self
            .remote_read_backoff(check, sleep, || Ok(request.remote.storage_features()))?
        {
            Ok(f) => f,
            Err(RemoteError::NotFound) => return Ok(GcInspection::Unsupported),
            Err(e) => return Err(e.into()),
        };
        if features.gc.is_none() {
            return Ok(GcInspection::Unsupported);
        }
        let cursor = context.cursor;
        let vault_etag = context.vault_etag.clone();
        // Reuse the frozen declaration of an earlier life, or freeze a new
        // one; nothing is sent either way. The probe is read-only (it may
        // roll back a hot journal, so it is fenced): no journal file is
        // created until a declaration is actually frozen.
        if gc_fenced(cancel, || read_pending(&context))?.is_none() {
            if retry_only {
                return Err(SsyncError::Conflict(
                    "no frozen GC declaration to retry".into(),
                ));
            }
            // The declaration must cover the verified head exactly.
            let head = self
                .remote_read_backoff(check, sleep, || {
                    Ok(request.remote.read_log(cursor, 1, 1024 * 1024))
                })??
                .head_seq;
            if head != cursor {
                return Ok(GcInspection::NotCurrent);
            }
            cancelled()?;
            #[cfg(test)]
            crate::tests::gc_scope_bind::cut(&context.path, "declare-validated");
            // The freeze commits the exact replay identity before the first
            // mutating request below; a cancelled freeze commits nothing.
            self.freeze_declaration(request, head, &context, cancel)?;
        }
        // Opening may roll back the journal: fenced like a write.
        let mut j = gc_fenced(cancel, || open_gc_journal(&context.path, &context.local))?;
        let frozen = read_frozen(&j)?
            .ok_or_else(|| crate::index::corrupt("declaration journal froze nothing"))?;
        // Identity gate, for a resumed declaration and a fresh one alike:
        // the frozen body may only be sent for exactly the vault and the
        // head it was frozen at. A moved catalog or a different header is a
        // fail-closed refusal — never a silent redeclaration.
        if frozen.vault_etag != vault_etag {
            return Err(SsyncError::Conflict(
                "declaration frozen under a different vault header; discard it to redeclare".into(),
            ));
        }
        if frozen.head != cursor {
            return Err(SsyncError::Conflict(format!(
                "catalog moved past the frozen declaration head {}",
                frozen.head
            )));
        }
        let create = || {
            self.remote_read_backoff(check, sleep, || {
                Ok(request.remote.gc_create_plan(
                    &frozen.request,
                    frozen.head,
                    &frozen.vault_etag,
                    GC_COVERAGE,
                ))
            })
        };
        // Plan identity: a recorded plan is reused; a fresh one is created
        // under the frozen request id (the lost-reply replay of an earlier
        // create returns the same plan and never records a second one).
        let plan = match frozen.plan.clone() {
            Some(plan) => plan,
            None => {
                let started = create()??;
                // A create acknowledged after cancellation is not recorded:
                // the frozen request id replays to the same plan next time.
                check()?;
                fenced(&mut || record_plan(&j, &started.plan))?;
                started.plan
            }
        };
        // Ask the plan's state once: a fresh create is collecting, but a
        // replayed one may already be sealed (its seal reply was lost), and
        // marks after the seal are refused.
        let mut status = {
            let mut recreated = false;
            loop {
                match self
                    .remote_read_backoff(check, sleep, || Ok(request.remote.gc_plan_status(&plan)))
                {
                    Ok(Ok(status)) => break status,
                    Ok(Err(RemoteError::NotFound)) if !recreated => {
                        // The plan was pruned server-side. The frozen
                        // identity recreates it — the same request id with
                        // the same body derives the same plan id; anything
                        // else means the identity no longer names this plan.
                        let started = create()??;
                        if started.plan != plan {
                            return Err(SsyncError::Protocol(
                                "server derived a different plan for the frozen declaration".into(),
                            ));
                        }
                        recreated = true;
                    }
                    Ok(Err(e)) => return Err(e.into()),
                    Err(e) => return Err(e),
                }
            }
        };
        let sealed = status.manifest_digest.is_some();
        if frozen.sealed && !sealed {
            return Err(SsyncError::Protocol(
                "the plan of a sealed declaration is no longer sealed".into(),
            ));
        }
        if sealed {
            // The report must be this frozen declaration's own.
            if status.head != frozen.head || status.marked_ids != frozen.ids {
                return Err(SsyncError::Protocol(
                    "sealed plan does not match the frozen declaration".into(),
                ));
            }
            // Converge the journal with what the server already holds (the
            // original seal reply may have been the one lost).
            check()?;
            fenced(&mut || record_sealed(&j))?;
        } else if status.state != "collecting" {
            return Err(SsyncError::Protocol(format!(
                "declaration plan is {} and cannot proceed",
                status.state
            )));
        }
        if !sealed {
            // Marks, page by page out of the frozen rows: an identical page
            // replays, so a lost reply or restart resends exactly the same
            // bytes with the same page split.
            for page in 0..frozen.pages {
                let ids = gc_frozen_page(&j, page)?;
                self.remote_read_backoff(check, sleep, || {
                    Ok(request.remote.gc_put_marks(&plan, page, &ids))
                })??;
            }
            // The seal of the exact frozen declaration: a lost reply replays
            // the same status; a different declaration on a sealed plan is a
            // server refusal that surfaces as an error.
            status = self.remote_read_backoff(check, sleep, || {
                Ok(request
                    .remote
                    .gc_seal_plan(&plan, frozen.pages, frozen.ids, &frozen.digest))
            })??;
            check()?;
            fenced(&mut || record_sealed(&j))?;
        }
        // Candidates are a server report over the frozen declaration.
        let mut candidates = Vec::new();
        let mut count = 0u64;
        let mut bytes = 0u64;
        let mut after = None;
        let mut truncated = false;
        loop {
            let page = self.remote_read_backoff(check, sleep, || {
                Ok(request.remote.gc_candidates(&plan, after.as_deref(), 4096))
            })??;
            for (id, size) in page.items {
                count += 1;
                bytes += size;
                if candidates.len() < DISPLAY_CANDIDATES {
                    candidates.push(GcCandidate { id, bytes: size });
                } else {
                    truncated = true;
                }
            }
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        // The report is complete: the frozen body is no longer needed.
        check()?;
        fenced(&mut || clear_frozen(&mut j))?;
        Ok(GcInspection::Done(GcReport {
            plan,
            manifest: frozen.digest.clone(),
            request_id: frozen.request.clone(),
            state: status.state.clone(),
            head: frozen.head,
            declared_ids: frozen.ids,
            pages: frozen.pages,
            digest: frozen.digest,
            status,
            candidates,
            candidate_count: count,
            candidate_bytes: bytes,
            candidates_truncated: truncated,
        }))
    }

    /// Forget one frozen declaration locally. **Nothing is sent**: the
    /// protocol has no plan-abort route, and a look must never be turned
    /// into a mutation by forgetting it. A discarded declaration frees the
    /// journal for a fresh one; if the discarded plan is still open or
    /// sealed-unexpired server-side, the next create is refused with `busy`
    /// until the server expires it — a typed refusal, never a corrupted
    /// declaration, because the new declaration mints a new request id.
    /// Serialized with the writer lane and opens without `CREATE`, comparing
    /// the observed frozen record atomically before deleting it; fails closed
    /// when the journal itself does not belong to this vault or vanished.
    pub fn gc_declare_discard(&self) -> Result<()> {
        let _serial = self
            .gc_declaration
            .lock()
            .map_err(|_| SsyncError::Io("GC declaration mutex poisoned".into()))?;
        let _lane = self.lane()?;
        let request = self.unlocked()?.request()?;
        let context = self.gc_context(&request)?;
        let Some(frozen) = read_pending(&context)? else {
            return Ok(());
        };
        if frozen.vault_etag != context.vault_etag {
            return Err(SsyncError::Conflict(
                "inspect mismatched declaration before recovery".into(),
            ));
        }
        #[cfg(test)]
        crate::tests::gc_scope_bind::cut(&context.path, "legacy-discard-validated");
        let _session = self.resume(&request)?;
        #[cfg(test)]
        crate::tests::gc_scope_bind::cut(&context.path, "legacy-discard-action");
        discard_exact(&context, &frozen)
    }

    /// Inspect the current authenticated vault's scoped declaration journal for
    /// a header-mismatched record eligible for explicit local-only recovery.
    ///
    /// Read-only (no network, no journal creation, no mutation, except rolling
    /// back a hot rollback journal just like [`Vault::gc_declare_pending`]).
    /// Never opens or touches the legacy unscoped `gc-declare.db` or another
    /// scope/generation's journal.
    ///
    /// Returns `Ok(None)` when no journal exists, no record is pending, or the
    /// pending record matches the current vault header (a legitimate pending
    /// declaration, not mismatched). Fails closed (`Conflict` or `Corrupt`) if
    /// the journal fails vault/scope authentication, is foreign, or holds a
    /// structurally corrupt record whose integrity cannot be proven. Records
    /// with acknowledged plan progress are not eligible either.
    ///
    /// When eligible, mints a fresh single-use, session-bound `confirmation`
    /// tied to the current unlocked session epoch and vault-keyed record
    /// `fingerprint`. Locking, resetting, reconfiguring, reopening or calling
    /// `gc_declare_mismatched` again invalidates any prior confirmation.
    pub fn gc_declare_mismatched(&self) -> Result<Option<GcMismatchedRecord>> {
        let _serial = self
            .gc_declaration
            .lock()
            .map_err(|_| SsyncError::Io("GC declaration mutex poisoned".into()))?;
        let _lane = self.lane()?;
        let request = self.unlocked()?.request()?;
        let mut session = self.resume(&request)?;
        session.gc_recovery = None;
        let context = recovery_context(&session)?;
        let Some(record) = read_mismatched(&context)? else {
            return Ok(None);
        };
        let fingerprint = mismatched_fingerprint(&context, &record);
        let confirmation = hex::encode(fmt::random_id()?);
        session.gc_recovery = Some(GcMismatchedConfirmation {
            epoch: request.epoch,
            fingerprint: fingerprint.clone(),
            confirmation: confirmation.clone(),
        });
        Ok(Some(GcMismatchedRecord {
            scope: context.scope,
            generation: context.generation,
            manifest: record.frozen.digest,
            request_id: record.frozen.request,
            head: record.frozen.head,
            recorded_vault_etag: record.frozen.vault_etag,
            current_vault_etag: context.vault_etag,
            fingerprint,
            confirmation,
        }))
    }

    /// Explicit local-only recovery for an authenticated, structurally intact
    /// header-mismatched record in the current vault's scoped journal.
    ///
    /// Requires the exact [`GcMismatchedRecord`] returned by
    /// [`Vault::gc_declare_mismatched`] and its fresh single-use `confirmation`
    /// from the same unlocked session. Serialized under the GC lock and writer
    /// lane; opens the existing journal without `CREATE`, re-verifies vault/scope
    /// authentication, record integrity, header mismatch, and the vault-keyed
    /// record fingerprint inside one `BEGIN IMMEDIATE` transaction before
    /// deleting the mismatched record locally.
    ///
    /// Never adopts, replays or mutates remote state; never creates, resets or
    /// downgrades a journal; never touches legacy `gc-declare.db` or another
    /// scope/generation; refuses legitimate matching-header pending records,
    /// replacement records, stale/replayed confirmations, and unauthenticated,
    /// foreign or corrupt journals.
    pub fn gc_declare_recover_mismatched(
        &self,
        expected: GcMismatchedRecord,
        confirmation: &str,
    ) -> Result<()> {
        let _serial = self
            .gc_declaration
            .lock()
            .map_err(|_| SsyncError::Io("GC declaration mutex poisoned".into()))?;
        let _lane = self.lane()?;
        let request = self.unlocked()?.request()?;
        let mut session = self.resume(&request)?;
        let pending = session.gc_recovery.take();
        let context = recovery_context(&session)?;
        let valid = pending.is_some_and(|pending| {
            pending.epoch == request.epoch
                && expected.scope == context.scope
                && expected.generation == context.generation
                && expected.current_vault_etag == context.vault_etag
                && pending.fingerprint == expected.fingerprint
                && pending.confirmation == confirmation
                && expected.confirmation == confirmation
        });
        if !valid {
            return Err(SsyncError::Conflict(
                "inspect again before GC mismatch recovery".into(),
            ));
        }
        recover_mismatched_exact(&context, &expected)
    }

    /// Local-only atomic compare-and-discard of exactly the displayed pending
    /// declaration. Unlike [`Vault::gc_declare_forget_if_current`] there is
    /// **no current-head fence**: a record whose frozen head the catalog has
    /// moved past (which can never be retried) is removable on purpose. Every
    /// other dimension is checked under the GC lock and the writer lane: the
    /// unlocked session, the configuration scope and generation, the journal's
    /// authentication with this vault and scope, the frozen vault header, and
    /// the stored manifest, request id and frozen head of the snapshot.
    ///
    /// Nothing is sent and no journal is created. A missing record, an
    /// already-settled (completed report) record, another configuration's
    /// record or any replacement declaration is a `Conflict` that leaves every
    /// byte untouched: the identity is re-read and compared inside the same
    /// immediate journal transaction that deletes it, so a replacement can
    /// never be discarded. Like [`Vault::gc_declare_discard`], no server plan
    /// is aborted.
    pub fn gc_declare_discard_if_current(&self, expected: GcPendingSnapshot) -> Result<()> {
        let _serial = self
            .gc_declaration
            .lock()
            .map_err(|_| SsyncError::Io("GC declaration mutex poisoned".into()))?;
        let _lane = self.lane()?;
        let request = self.unlocked()?.request()?;
        let context = self.gc_context(&request)?;
        if expected.scope != context.scope || expected.generation != context.generation {
            return Err(SsyncError::Conflict("stale GC scope or generation".into()));
        }
        // Read-only gate first: absence never creates or writes a journal.
        let frozen = read_pending(&context)?
            .ok_or_else(|| SsyncError::Conflict("no frozen GC declaration".into()))?;
        if context.snapshot(&frozen) != expected {
            return Err(SsyncError::Conflict("stale GC pending snapshot".into()));
        }
        // The header is still bound: a record frozen under another vault
        // header is not this vault's declaration. The head is deliberately not.
        if frozen.vault_etag != context.vault_etag {
            return Err(SsyncError::Conflict(
                "GC declaration frozen under a different vault header".into(),
            ));
        }
        #[cfg(test)]
        crate::tests::gc_scope_bind::cut(&context.path, "discard-validated");
        // A lock or reconfigure since the compare cancels the discard.
        let _session = self.resume(&request)?;
        #[cfg(test)]
        crate::tests::gc_scope_bind::cut(&context.path, "discard-action");
        discard_exact(&context, &frozen)
    }

    /// Declare a sweep-capable `history-and-reservations` GC plan covering:
    /// - live catalog `chunks` (including `/.ssync-trash`) and `nodes.thumb`
    /// - full retained `version_blobs` across live, Trashed, and Empty-Trashed nodes
    /// - pending local upload queue reservations (`transfer_chunks.blob` and `blake3(transfer_jobs.thumb)`)
    pub fn gc_declare_for_sweep(&self) -> Result<GcInspection> {
        let _serial = self
            .gc_declaration
            .lock()
            .map_err(|_| SsyncError::Io("GC declaration mutex poisoned".into()))?;
        let request = self.unlocked()?.request()?;
        let check_live = || self.resume(&request).map(drop);
        let sleep = |delay| {
            std::thread::sleep(delay);
            Ok(())
        };
        let features = match self
            .remote_read_backoff(check_live, sleep, || Ok(request.remote.storage_features()))?
        {
            Ok(f) => f,
            Err(RemoteError::NotFound) => return Ok(GcInspection::Unsupported),
            Err(e) => return Err(e.into()),
        };
        if features.gc.is_none() {
            return Ok(GcInspection::Unsupported);
        }
        crate::history::ensure_history_complete_for_sweep(self, &request)?;
        let context = self.gc_context(&request)?;
        let cursor = context.cursor;
        if cursor == 0 {
            return Ok(GcInspection::NotCurrent);
        }
        let head = self.remote_read_backoff(check_live, sleep, || Ok(request.remote.log_head()))??;
        if head != cursor {
            return Ok(GcInspection::NotCurrent);
        }
        let retained_ids: Vec<fmt::Hash> = self.query_for(&request, |db, stop| {
            let now_cursor: u64 = db.query_row("SELECT cursor FROM config", [], |r| r.get(0))?;
            if now_cursor != cursor {
                return Err(SsyncError::Conflict(
                    "catalog moved during GC sweep declaration".into(),
                ));
            }
            collect_sweep_retained_ids(db, stop)
        })?;
        let check = || {
            let g = self.resume(&request)?;
            if g.cursor()? != cursor {
                return Err(SsyncError::Conflict(
                    "catalog moved during GC sweep declaration".into(),
                ));
            }
            let header = g.0.configured.as_ref().ok_or(SsyncError::NotConfigured)?;
            if blake3::hash(header).to_hex().to_string() != context.vault_etag {
                return Err(SsyncError::Conflict(
                    "vault header changed during GC sweep declaration".into(),
                ));
            }
            Ok(())
        };
        let request_id = hex::encode(fmt::random_id()?);
        let started = self.remote_read_backoff(check, sleep, || {
            Ok(request.remote.gc_create_plan(
                &request_id,
                cursor,
                &context.vault_etag,
                "history-and-reservations",
            ))
        })??;
        let plan = started.plan;
        let mut hasher = blake3::Hasher::new();
        for id in &retained_ids {
            hasher.update(id);
        }
        let digest = hasher.finalize().to_hex().to_string();
        let pages = retained_ids.len().div_ceil(GC_PAGE_IDS) as u64;
        for (page_idx, chunk) in retained_ids.chunks(GC_PAGE_IDS).enumerate() {
            self.remote_read_backoff(check, sleep, || {
                Ok(request.remote.gc_put_marks(&plan, page_idx as u64, chunk))
            })??;
        }
        let status = self.remote_read_backoff(check, sleep, || {
            Ok(request
                .remote
                .gc_seal_plan(&plan, pages, retained_ids.len() as u64, &digest))
        })??;
        let mut candidates = Vec::new();
        let mut count = 0u64;
        let mut bytes = 0u64;
        let mut after = None;
        let mut truncated = false;
        loop {
            let page = self.remote_read_backoff(check, sleep, || {
                Ok(request.remote.gc_candidates(&plan, after.as_deref(), 4096))
            })??;
            for (id, size) in page.items {
                count += 1;
                bytes += size;
                if candidates.len() < DISPLAY_CANDIDATES {
                    candidates.push(GcCandidate { id, bytes: size });
                } else {
                    truncated = true;
                }
            }
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        Ok(GcInspection::Done(GcReport {
            plan,
            manifest: digest.clone(),
            request_id,
            state: status.state.clone(),
            head: cursor,
            declared_ids: retained_ids.len() as u64,
            pages,
            digest,
            status,
            candidates,
            candidate_count: count,
            candidate_bytes: bytes,
            candidates_truncated: truncated,
        }))
    }

    /// Execute physical reclamation (`POST /v2/gc/plans/{id}/sweep`) for an already sealed
    /// `history-and-reservations` plan identified by `(plan_id, manifest_digest)`.
    pub fn gc_sweep_plan(
        &self,
        plan_id: &str,
        manifest_digest: &str,
        request_id: Option<&str>,
    ) -> Result<GcSweepOutcome> {
        let _serial = self
            .gc_declaration
            .lock()
            .map_err(|_| SsyncError::Io("GC declaration mutex poisoned".into()))?;
        let request = self.unlocked()?.request()?;
        let check = || self.resume(&request).map(drop);
        let sleep = |delay| {
            std::thread::sleep(delay);
            Ok(())
        };
        let features = match self
            .remote_read_backoff(check, sleep, || Ok(request.remote.storage_features()))?
        {
            Ok(f) => f,
            Err(RemoteError::NotFound) => return Ok(GcSweepOutcome::Unsupported),
            Err(e) => return Err(e.into()),
        };
        if features.gc != Some(ssync_net::GcMode::Sweep) {
            return Ok(GcSweepOutcome::Unsupported);
        }
        let req_id = match request_id {
            Some(id) => id.to_owned(),
            None => hex::encode(fmt::random_id()?),
        };
        let (status, etag) = self.remote_read_backoff(check, sleep, || {
            Ok(request.remote.gc_plan_status_with_etag(plan_id))
        })??;
        if status.manifest_digest.as_deref() != Some(manifest_digest) {
            return Err(SsyncError::Conflict(
                "GC plan manifest digest does not match sealed server report".into(),
            ));
        }
        if status.state == "done" {
            return Ok(GcSweepOutcome::Swept(GcSweepReport {
                plan: plan_id.to_owned(),
                manifest_digest: manifest_digest.to_owned(),
                request_id: req_id,
                etag,
                head: status.head,
                declared_ids: status.marked_ids,
                reclaimed_ids: 0,
                reclaimed_bytes: 0,
            }));
        }
        if !status.sweepable {
            return Ok(GcSweepOutcome::NotSweepable {
                plan: plan_id.to_owned(),
                manifest_digest: status.manifest_digest,
                reason: status.reason,
                not_before: status.not_before,
                candidate_count: status.candidate_ids.unwrap_or(0),
                candidate_bytes: status.candidate_bytes.unwrap_or(0),
            });
        }
        match request
            .remote
            .gc_sweep_plan(plan_id, &etag, manifest_digest, &req_id)
        {
            Ok(receipt) => Ok(GcSweepOutcome::Swept(GcSweepReport {
                plan: plan_id.to_owned(),
                manifest_digest: manifest_digest.to_owned(),
                request_id: req_id,
                etag: receipt.etag,
                head: receipt.status.head,
                declared_ids: receipt.status.marked_ids,
                reclaimed_ids: receipt.reclaimed_ids,
                reclaimed_bytes: receipt.reclaimed_bytes,
            })),
            Err(RemoteError::Conflict(code))
                if matches!(
                    code.as_str(),
                    "grace_pending"
                        | "sweep_disabled"
                        | "unsafe_coverage"
                        | "stale"
                        | "expired"
                ) =>
            {
                Ok(GcSweepOutcome::NotSweepable {
                    plan: plan_id.to_owned(),
                    manifest_digest: status.manifest_digest,
                    reason: Some(code),
                    not_before: status.not_before,
                    candidate_count: status.candidate_ids.unwrap_or(0),
                    candidate_bytes: status.candidate_bytes.unwrap_or(0),
                })
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Declare a `history-and-reservations` GC plan and immediately execute physical sweep if the
    /// server reports `sweepable = true` (e.g. when `--gc-grace 0` or grace has elapsed).
    pub fn gc_declare_and_sweep(&self) -> Result<GcSweepOutcome> {
        match self.gc_declare_for_sweep()? {
            GcInspection::Unsupported => Ok(GcSweepOutcome::Unsupported),
            GcInspection::NotCurrent => Ok(GcSweepOutcome::NotCurrent),
            GcInspection::Done(report) => {
                let Some(manifest_digest) = report.status.manifest_digest.clone() else {
                    return Err(SsyncError::Protocol(
                        "sealed GC plan missing manifest_digest".into(),
                    ));
                };
                if !report.status.sweepable {
                    return Ok(GcSweepOutcome::NotSweepable {
                        plan: report.plan,
                        manifest_digest: Some(manifest_digest),
                        reason: report.status.reason,
                        not_before: report.status.not_before,
                        candidate_count: report.candidate_count,
                        candidate_bytes: report.candidate_bytes,
                    });
                }
                self.gc_sweep_plan(&report.plan, &manifest_digest, None)
            }
        }
    }

    /// Freeze the declaration: the whole sorted live-id set and its identity
    /// in one journaled transaction inside the encrypted journal, gathered
    /// and written one bounded page at a time. Local disk work only, under
    /// the writer lane (so the page stream sees one consistent catalog);
    /// commits before any network step can start. A declaration a racing
    /// sibling already froze is reused untouched — its identity must stay
    /// the one every attempt repeats.
    ///
    /// Under a `cancel` token the lane wait and the page scan stop on
    /// cancellation, and the open and the commit are fenced: a freeze either
    /// commits before `cancel` returns or leaves the journal unchanged.
    fn freeze_declaration(
        &self,
        request: &Request,
        head: u64,
        context: &GcContext,
        cancel: Option<&CancelToken>,
    ) -> Result<()> {
        let request_id = hex::encode(fmt::random_id()?);
        #[cfg(test)]
        crate::tests::gc_scope_bind::cut(&context.path, "freeze-action");
        let cancelled = || cancel.map_or(Ok(()), CancelToken::check);
        let lane = match cancel {
            Some(c) => self.lane_cancellable(c)?,
            None => self.lane()?,
        };
        let g = self.resume(request)?;
        // Bind the freeze to the exact context the caller validated. Header
        // publication (sync, password change) and reconfiguration all take
        // the writer lane, which this freeze now holds until its commit: the
        // comparison below cannot be overtaken. A moved scope, incarnation
        // or header is a refusal before any journal is opened or created.
        let now = gc_context_of(&g)?;
        if now.path != context.path
            || now.scope != context.scope
            || now.generation != context.generation
            || now.vault_etag != context.vault_etag
        {
            return Err(SsyncError::Conflict(
                "GC scope changed before the declaration freeze".into(),
            ));
        }
        let vault_etag = context.vault_etag.clone();
        let at = g.cursor()?;
        cancelled()?;
        let (path, local) = (now.path, now.local);
        self.write_job(
            lane,
            g,
            crate::work::Job::Mutation,
            move |disk, stop| {
                if at != head {
                    return Err(SsyncError::Protocol(
                        "catalog moved under the declaration freeze".into(),
                    ));
                }
                // One fenced section from open to commit: a cancel that
                // arrives mid-scan is seen at the next page (bounded work),
                // the transaction rolls back inside the fence, and `cancel`
                // returns only after that. The journal is then unchanged.
                gc_fenced(cancel, || {
                let mut j = open_gc_journal(&path, &local)?;
                let tx = j.transaction()?;
                if read_frozen(&tx)?.is_some() {
                    return Ok(()); // reuse the earlier freeze untouched
                }
                let mut count = 0u64;
                let mut digest = blake3::Hasher::new();
                let mut idx = 0i64;
                let mut last: Option<Vec<u8>> = None;
                let mut rows = tx.prepare_cached("INSERT INTO gc_rows(idx,id) VALUES(?,?)")?;
                let live_page_sql = if crate::history::has_version_blobs_table(&disk.db)? {
                    GC_LIVE_PAGE_WITH_HISTORY
                } else {
                    GC_LIVE_PAGE
                };
                loop {
                    crate::work::check(stop)?;
                    cancelled()?;
                    // Keyset pagination over the sorted union of live ids:
                    // one page in memory, strictly increasing across pages,
                    // duplicates removed by the UNION itself.
                    let page: Vec<Vec<u8>> = disk
                        .db
                        .prepare_cached(live_page_sql)?
                        .query_map(
                            params![last.as_deref().unwrap_or(&[]), GC_PAGE_IDS as i64],
                            |r| r.get::<_, Vec<u8>>(0),
                        )?
                        .collect::<rusqlite::Result<_>>()?;
                    if page.is_empty() {
                        break;
                    }
                    for id in &page {
                        rows.execute(params![idx, id])?;
                        idx += 1;
                        digest.update(id);
                    }
                    count += page.len() as u64;
                    let next = page.last().expect("nonempty page").clone();
                    last = Some(next);
                    if page.len() < GC_PAGE_IDS {
                        break;
                    }
                }
                drop(rows);
                tx.execute(
                    "INSERT INTO gc_decl(singleton,request,head,vault_etag,pages,ids,digest,plan,sealed,created_s)\
                     VALUES(1,?,?,?,?,?,?,NULL,0,?)",
                    params![
                        request_id,
                        head,
                        vault_etag,
                        count.div_ceil(GC_PAGE_IDS as u64) as i64,
                        count as i64,
                        digest.finalize().to_hex().to_string(),
                        unix_now(),
                    ],
                )?;
                // The commit is the durability point: past it, every lost
                // reply resumes; before it, nothing was sent at all.
                cancelled()?;
                tx.commit()?;
                Ok(())
                })
            },
            |_, ()| Ok(()),
        )
    }
}

/// Keyset query for one page of the sorted union of live ids: every id on
/// the page is greater than the last id of the previous page, duplicates
/// removed by the UNION, bounded by the marks-page maximum.
const GC_LIVE_PAGE: &str = "SELECT id FROM (
         SELECT blob AS id FROM chunks WHERE blob > ?1
         UNION
         SELECT thumb AS id FROM nodes WHERE thumb IS NOT NULL AND thumb > ?1
     ) ORDER BY id LIMIT ?2";

const GC_LIVE_PAGE_WITH_HISTORY: &str = "SELECT id FROM (
         SELECT blob AS id FROM chunks WHERE blob > ?1
         UNION
         SELECT thumb AS id FROM nodes WHERE thumb IS NOT NULL AND thumb > ?1
         UNION
         SELECT blob AS id FROM version_blobs WHERE blob > ?1
     ) ORDER BY id LIMIT ?2";

fn collect_sweep_retained_ids(
    db: &Connection,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<Vec<fmt::Hash>> {
    let mut set = std::collections::BTreeSet::<fmt::Hash>::new();
    let has_history = crate::history::has_version_blobs_table(db)?;
    let sql = if has_history {
        GC_LIVE_PAGE_WITH_HISTORY
    } else {
        GC_LIVE_PAGE
    };
    let mut last: Option<Vec<u8>> = None;
    loop {
        crate::work::check(stop)?;
        let page: Vec<Vec<u8>> = db
            .prepare_cached(sql)?
            .query_map(
                params![last.as_deref().unwrap_or(&[]), GC_PAGE_IDS as i64],
                |r| r.get::<_, Vec<u8>>(0),
            )?
            .collect::<rusqlite::Result<_>>()?;
        if page.is_empty() {
            break;
        }
        for raw in &page {
            let id: fmt::Hash = raw
                .as_slice()
                .try_into()
                .map_err(|_| SsyncError::Corrupt("retained blob id width".into()))?;
            set.insert(id);
        }
        last = page.last().cloned();
        if page.len() < GC_PAGE_IDS {
            break;
        }
    }
    let has_transfer_chunks: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='transfer_chunks')",
        [],
        |r| r.get(0),
    )?;
    if has_transfer_chunks {
        let mut stmt = db.prepare("SELECT DISTINCT blob FROM transfer_chunks")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            crate::work::check(stop)?;
            let raw: Vec<u8> = r.get(0)?;
            if let Ok(id) = fmt::Hash::try_from(raw.as_slice()) {
                set.insert(id);
            }
        }
    }
    let has_transfer_jobs: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='transfer_jobs')",
        [],
        |r| r.get(0),
    )?;
    if has_transfer_jobs {
        let mut stmt =
            db.prepare("SELECT thumb FROM transfer_jobs WHERE thumb IS NOT NULL AND state IN (0,1,2)")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            crate::work::check(stop)?;
            let sealed_thumb: Vec<u8> = r.get(0)?;
            set.insert(fmt::blob_id(&sealed_thumb));
        }
    }
    Ok(set.into_iter().collect())
}

/// A configuration incarnation is stored in the same transaction as settings.
/// Absence denotes the original incarnation (old stores need no migration on
/// read). Every successful replacement rotates it, even A -> B -> A and an
/// otherwise identical replacement. Failed transactions retain the old value.
pub(super) fn rotate_gc_generation(db: &Connection) -> Result<()> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS gc_configuration(singleton INTEGER PRIMARY KEY CHECK(singleton=1), generation TEXT NOT NULL)")?;
    db.execute(
        "INSERT OR REPLACE INTO gc_configuration VALUES(1,?1)",
        params![hex::encode(fmt::random_id()?)],
    )?;
    Ok(())
}

fn gc_generation(db: &Connection) -> Result<String> {
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='gc_configuration')",
        [],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok("initial".into());
    }
    Ok(db.query_row(
        "SELECT generation FROM gc_configuration WHERE singleton=1",
        [],
        |r| r.get(0),
    )?)
}

/// No CREATE flags, DDL or cleanup on the snapshot/rejection path. The one
/// exception is completing a hot rollback journal left by a process that died
/// mid-commit (see `recover_hot_gc_journal`): a read-only open cannot roll it
/// back, so without that step every snapshot, retry and forget would be stranded.
fn read_pending(context: &GcContext) -> Result<Option<GcFrozen>> {
    read_journal(context, read_frozen)
}

fn read_journal<T>(
    context: &GcContext,
    inspect: impl FnOnce(&Connection) -> Result<Option<T>>,
) -> Result<Option<T>> {
    if !crate::regular_file_exists(
        context.path.parent().unwrap(),
        context.path.file_name().unwrap().to_str().unwrap(),
    )? {
        return Ok(None);
    }
    recover_hot_gc_journal(context)?;
    let key = gc_journal_key(&context.local);
    let db = crate::open_encrypted(&context.path, &key, OpenFlags::SQLITE_OPEN_READ_ONLY)?
        .ok_or_else(|| {
            SsyncError::Conflict("declaration journal does not belong to this vault".into())
        })?;
    let empty: bool = db.query_row("SELECT count(*)=0 FROM sqlite_schema", [], |r| r.get(0))?;
    if empty {
        return Ok(None);
    }
    let expected = blake3::hash(key.as_bytes()).as_bytes().to_vec();
    let stored: Option<Vec<u8>> = db
        .query_row("SELECT v FROM meta WHERE k='key'", [], |r| r.get(0))
        .optional()?;
    if stored.as_deref() != Some(expected.as_slice()) {
        return Err(SsyncError::Conflict(
            "declaration journal does not belong to this vault".into(),
        ));
    }
    let tx = db.unchecked_transaction()?;
    inspect(&tx)
}

/// A rollback journal that is still on disk beside the declaration journal,
/// header and all, is hot: a writer died after the journal's first sync (a
/// cache spill or the commit itself) and before the commit or rollback
/// completed, so database pages may have started moving. SQLite only replays
/// it on a writable open, so a read-only snapshot would refuse forever. When,
/// and only when, that sidecar exists with content and a non-zero header byte
/// (SQLite's own test; an unsynced journal is inert), the journal is opened
/// writable without `CREATE` and its identity is checked; the first read
/// completes the rollback to the last committed declaration step. Nothing is
/// created, migrated, settled or removed by this step, and a journal that does
/// not authenticate with this scope is refused before any byte of it changes.
fn recover_hot_gc_journal(context: &GcContext) -> Result<()> {
    let mut hot = context.path.as_os_str().to_os_string();
    hot.push("-journal");
    let hot = PathBuf::from(hot);
    let len = match std::fs::metadata(&hot) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if len == 0 {
        return Ok(());
    }
    // SQLite's own rule: a journal whose header byte is zero was never
    // synced, so no database page can have moved and it is not hot. Such a
    // remnant is ignored here too, and the next write-mode open removes it.
    let mut first = [0u8; 1];
    match std::fs::File::open(&hot).and_then(|mut f| {
        use std::io::Read;
        f.read_exact(&mut first)
    }) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    }
    if first[0] == 0 {
        return Ok(());
    }
    let key = gc_journal_key(&context.local);
    let check = |k: &LocalKey| blake3::hash(k.as_bytes()).as_bytes().to_vec();
    let db = crate::open_encrypted(&context.path, &key, OpenFlags::SQLITE_OPEN_READ_WRITE)?
        .ok_or_else(|| {
            SsyncError::Conflict("declaration journal does not belong to this vault".into())
        })?;
    // The first read (SQLCipher's keyed-open probe, or the schema query)
    // acquires the shared lock and replays the hot journal; the identity row
    // proves the key before anything else.
    let stored: Option<Vec<u8>> = db
        .query_row("SELECT v FROM meta WHERE k='key'", [], |r| r.get(0))
        .optional()?;
    if stored.as_deref() != Some(check(&key).as_slice()) {
        return Err(SsyncError::Conflict(
            "declaration journal does not belong to this vault".into(),
        ));
    }
    read_frozen(&db)?;
    db.close().map_err(|(_, e)| e)?;
    Ok(())
}

/// Run a journal mutation under an optional cancellation fence.
fn gc_fenced<T>(cancel: Option<&CancelToken>, f: impl FnOnce() -> Result<T>) -> Result<T> {
    match cancel {
        Some(c) => c.fenced(f),
        None => f(),
    }
}

/// The declaration journal is keyed from the vault's local store key alone:
/// the context first binds that key to the scope and durable incarnation.
/// The key is never stored unsealed; only the original scope can open it.
fn gc_journal_key(local: &LocalKey) -> LocalKey {
    let derived = Zeroizing::new(blake3::derive_key(GC_JOURNAL_DOMAIN, local.as_bytes()));
    LocalKey::from_bytes(&derived)
}

/// Open the encrypted declaration journal, creating and initializing it on
/// first use. An existing file that does not authenticate with this vault's
/// key — another vault's journal, or a damaged one — **fails closed**: the
/// frozen declaration of an unknown identity is an error, never something
/// to reset and silently replace with a fresh declaration.
fn open_gc_journal(path: &Path, local: &LocalKey) -> Result<Connection> {
    let key = gc_journal_key(local);
    let check = |k: &LocalKey| blake3::hash(k.as_bytes()).as_bytes().to_vec();
    let db = crate::open_encrypted(
        path,
        &key,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )?
    .ok_or_else(|| {
        SsyncError::Conflict("declaration journal does not belong to this vault".into())
    })?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    // A tiny journal: one fsynced rollback-journal commit per declaration
    // step, no side files beyond the journal, temp state never on disk.
    db.execute_batch(
        "PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA temp_store=MEMORY;",
    )?;
    let fresh: bool = db.query_row("SELECT count(*)=0 FROM sqlite_schema", [], |r| r.get(0))?;
    if fresh {
        db.execute_batch("BEGIN IMMEDIATE")?;
        db.execute_batch(GC_JOURNAL_DDL)?;
        db.execute(
            "INSERT OR REPLACE INTO meta(k,v) VALUES('key',?1)",
            params![check(&key)],
        )?;
        db.execute_batch("COMMIT")?;
        return Ok(db);
    }
    let stored: Option<Vec<u8>> = db
        .query_row("SELECT v FROM meta WHERE k='key'", [], |r| r.get(0))
        .optional()?;
    if stored.as_deref() != Some(check(&key).as_slice()) {
        db.close().map_err(|(_, e)| e)?;
        return Err(SsyncError::Conflict(
            "declaration journal does not belong to this vault".into(),
        ));
    }
    Ok(db)
}

/// The frozen declaration, if the journal holds one.
fn read_frozen(db: &rusqlite::Connection) -> Result<Option<GcFrozen>> {
    db.query_row(
        "SELECT request,head,vault_etag,pages,ids,digest,plan,sealed FROM gc_decl WHERE singleton=1",
        [],
        |r| {
            Ok(GcFrozen {
                request: r.get(0)?,
                head: r.get(1)?,
                vault_etag: r.get(2)?,
                pages: r.get::<_, i64>(3)? as u64,
                ids: r.get::<_, i64>(4)? as u64,
                digest: r.get(5)?,
                plan: r.get(6)?,
                sealed: r.get::<_, i64>(7)? != 0,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

/// One marks page out of the frozen rows, strictly ascending and bounded by
/// the wire maximum — the exact bytes a replay must resend.
fn gc_frozen_page(db: &rusqlite::Connection, page: u64) -> Result<Vec<fmt::Hash>> {
    let from = (page * GC_PAGE_IDS as u64) as i64;
    let mut stmt =
        db.prepare_cached("SELECT id FROM gc_rows WHERE idx>=?1 AND idx<?2 ORDER BY idx")?;
    let rows = stmt
        .query_map(params![from, from + GC_PAGE_IDS as i64], |r| {
            r.get::<_, Vec<u8>>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(|v| {
            v.try_into()
                .map_err(|_| SsyncError::Corrupt("frozen declaration row width".into()))
        })
        .collect()
}

/// Record the plan id a create answered with, before anything else is sent.
fn record_plan(db: &rusqlite::Connection, plan: &str) -> Result<()> {
    db.execute(
        "UPDATE gc_decl SET plan=?1 WHERE singleton=1",
        params![plan],
    )?;
    Ok(())
}

/// Record that the seal of the frozen declaration was acknowledged.
fn record_sealed(db: &rusqlite::Connection) -> Result<()> {
    db.execute("UPDATE gc_decl SET sealed=1 WHERE singleton=1", params![])?;
    Ok(())
}

/// Settle the declaration: the frozen body is no longer needed. The journal
/// file itself stays initialized for the next declaration.
fn clear_frozen(db: &mut Connection) -> Result<()> {
    let tx = db.transaction()?;
    tx.execute("DELETE FROM gc_decl", [])?;
    tx.execute("DELETE FROM gc_rows", [])?;
    tx.commit()?;
    Ok(())
}

/// Delete the frozen declaration only if the journal still holds exactly
/// `expected`, compared and deleted in one immediate transaction. Opens the
/// existing journal without `CREATE`; a vanished file or a journal that does
/// not authenticate with this scope is a refusal, never a reset.
fn discard_exact(context: &GcContext, expected: &GcFrozen) -> Result<()> {
    discard_checked(context, |tx| match read_frozen(tx)? {
        Some(current) if current == *expected => Ok(()),
        _ => Err(SsyncError::Conflict("stale GC pending snapshot".into())),
    })
}

fn discard_checked(
    context: &GcContext,
    check_record: impl FnOnce(&Connection) -> Result<()>,
) -> Result<()> {
    let stale = || SsyncError::Conflict("stale GC pending snapshot".into());
    if !crate::regular_file_exists(
        context.path.parent().unwrap(),
        context.path.file_name().unwrap().to_str().unwrap(),
    )? {
        return Err(stale());
    }
    let key = gc_journal_key(&context.local);
    let check = blake3::hash(key.as_bytes()).as_bytes().to_vec();
    let mut db = crate::open_encrypted(&context.path, &key, OpenFlags::SQLITE_OPEN_READ_WRITE)?
        .ok_or_else(|| {
            SsyncError::Conflict("declaration journal does not belong to this vault".into())
        })?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    db.execute_batch("PRAGMA synchronous=FULL; PRAGMA temp_store=MEMORY;")?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let stored: Option<Vec<u8>> = tx
        .query_row("SELECT v FROM meta WHERE k='key'", [], |r| r.get(0))
        .optional()?;
    if stored.as_deref() != Some(check.as_slice()) {
        return Err(SsyncError::Conflict(
            "declaration journal does not belong to this vault".into(),
        ));
    }
    check_record(&tx)?;
    tx.execute("DELETE FROM gc_decl", [])?;
    tx.execute("DELETE FROM gc_rows", [])?;
    tx.commit()?;
    Ok(())
}

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Read and structurally validate a header-mismatched record from an already
/// opened, authenticated journal connection. Returns `Ok(None)` if no row
/// exists or if the row's `vault_etag` matches the current vault header
/// (legitimate pending record). Fails closed with `Corrupt` if any field or
/// `gc_rows` invariant cannot be proven intact.
fn read_validated_mismatched(
    db: &rusqlite::Connection,
    context: &GcContext,
) -> Result<Option<GcRecord>> {
    type DeclRow = (
        String,
        i64,
        String,
        i64,
        i64,
        String,
        Option<String>,
        i64,
        i64,
    );
    let row: Option<DeclRow> = db
        .query_row(
            "SELECT request,head,vault_etag,pages,ids,digest,plan,sealed,created_s FROM gc_decl WHERE singleton=1",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            },
        )
        .optional()?;
    let Some((request, head, vault_etag, pages, ids, digest, plan, sealed, created_s)) = row else {
        return Ok(None);
    };
    if vault_etag == context.vault_etag {
        return Ok(None);
    }
    // Clear only a known singleton journal. Unexpected objects (notably
    // delete triggers) would make the effects of the transaction unprovable.
    let known: bool = db.query_row(
        "SELECT (SELECT count(*) FROM gc_decl)=1 AND NOT EXISTS(SELECT 1 FROM sqlite_schema WHERE type!='table' OR name NOT IN ('meta','gc_decl','gc_rows'))",
        [], |r| r.get(0),
    )?;
    if !known || head < 0 || pages < 0 || ids < 0 || created_s < 0 || (sealed != 0 && sealed != 1) {
        return Err(SsyncError::Corrupt(
            "corrupt GC declaration metadata".into(),
        ));
    }
    let (head, pages, ids) = (head as u64, pages as u64, ids as u64);
    if !is_lower_hex(&request, 32)
        || !is_lower_hex(&digest, 64)
        || !is_lower_hex(&vault_etag, 64)
        || pages != ids.div_ceil(GC_PAGE_IDS as u64)
        || plan
            .as_deref()
            .is_some_and(|p| p.is_empty() || p.chars().any(char::is_control))
    {
        return Err(SsyncError::Corrupt(
            "corrupt GC declaration identity fields".into(),
        ));
    }
    if sealed != 0 || plan.is_some() {
        return Err(SsyncError::Conflict(
            "cannot recover a declaration with plan progress".into(),
        ));
    }
    let mut previous = None;
    let mut stmt = db.prepare_cached("SELECT idx, id FROM gc_rows ORDER BY idx")?;
    let mut rows = stmt.query([])?;
    let mut expected_idx = 0i64;
    let mut hasher = blake3::Hasher::new();
    while let Some(r) = rows.next()? {
        let idx: i64 = r.get(0)?;
        let id: Vec<u8> = r.get(1)?;
        if idx != expected_idx || id.len() != 32 || previous.as_ref().is_some_and(|p| p >= &id) {
            return Err(SsyncError::Corrupt(
                "corrupt GC declaration live-id rows".into(),
            ));
        }
        hasher.update(&id);
        previous = Some(id);
        expected_idx += 1;
    }
    if expected_idx as u64 != ids || hasher.finalize().to_hex().as_str() != digest {
        return Err(SsyncError::Corrupt(
            "corrupt GC declaration row digest".into(),
        ));
    }
    Ok(Some(GcRecord {
        frozen: GcFrozen {
            request,
            head,
            vault_etag,
            pages,
            ids,
            digest,
            plan,
            sealed: sealed != 0,
        },
        created_s,
    }))
}

fn read_mismatched(context: &GcContext) -> Result<Option<GcRecord>> {
    read_journal(context, |db| read_validated_mismatched(db, context))
}

fn mismatched_fingerprint(context: &GcContext, record: &GcRecord) -> String {
    let key = gc_journal_key(&context.local);
    let mut h = blake3::Hasher::new_keyed(key.as_bytes());
    let feed = |h: &mut blake3::Hasher, bytes: &[u8]| {
        h.update(&(bytes.len() as u64).to_le_bytes());
        h.update(bytes);
    };
    feed(&mut h, b"ssync/gc-declare/mismatched-recovery/v1");
    feed(&mut h, context.scope.as_bytes());
    feed(&mut h, context.generation.as_bytes());
    feed(&mut h, context.vault_etag.as_bytes());
    feed(&mut h, record.frozen.request.as_bytes());
    h.update(&record.frozen.head.to_le_bytes());
    feed(&mut h, record.frozen.vault_etag.as_bytes());
    h.update(&record.frozen.pages.to_le_bytes());
    h.update(&record.frozen.ids.to_le_bytes());
    feed(&mut h, record.frozen.digest.as_bytes());
    match record.frozen.plan.as_deref() {
        Some(plan) => {
            h.update(&[1]);
            feed(&mut h, plan.as_bytes());
        }
        None => {
            h.update(&[0]);
        }
    }
    h.update(&[u8::from(record.frozen.sealed)]);
    h.update(&record.created_s.to_le_bytes());
    h.finalize().to_hex().to_string()
}

/// Atomically re-verify and delete a header-mismatched declaration inside one
/// `BEGIN IMMEDIATE` transaction. Never creates a journal file; refuses
/// missing, unauthenticated, foreign, corrupt, legitimate matching-header, or
/// replaced records without modifying a byte.
fn recover_mismatched_exact(context: &GcContext, expected: &GcMismatchedRecord) -> Result<()> {
    let stale = || SsyncError::Conflict("stale GC mismatched record".into());
    discard_checked(context, |tx| {
        let Some(live) = read_validated_mismatched(tx, context)? else {
            return Err(stale());
        };
        let live_fp = mismatched_fingerprint(context, &live);
        if live_fp != expected.fingerprint
            || live.frozen.digest != expected.manifest
            || live.frozen.request != expected.request_id
            || live.frozen.head != expected.head
            || live.frozen.vault_etag != expected.recorded_vault_etag
        {
            return Err(stale());
        }
        Ok(())
    })
}

/// Remove the declaration journal and any transient side files. Called where
/// the whole vault identity goes away (reset, interrupted first unlock), so
/// a fresh vault can never meet an old journal it cannot open.
pub(super) fn remove_gc_journal(data: &Path) -> Result<()> {
    for entry in fs::read_dir(data)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(GC_JOURNAL_PREFIX)
        {
            crate::remove_file(&entry.path())?;
        }
    }
    Ok(())
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

/// Read the replayed state at the store cursor. Deterministic order.
/// Catalog rows either kept, or matched in order against an expected slice
/// one row at a time, so an equality check never holds a second whole state.
#[cfg(test)]
enum Rows<'a, T> {
    Keep(Vec<T>),
    Match(&'a [T]),
}

#[cfg(test)]
impl<T: PartialEq> Rows<'_, T> {
    fn new(expect: Option<&[T]>) -> Rows<'_, T> {
        expect.map_or(Rows::Keep(Vec::new()), Rows::Match)
    }
    fn put(&mut self, row: T) -> bool {
        match self {
            Rows::Keep(v) => {
                v.push(row);
                true
            }
            Rows::Match(rest) => match rest.split_first() {
                Some((first, tail)) if *first == row => {
                    *rest = tail;
                    true
                }
                _ => false,
            },
        }
    }
    fn done(self) -> Option<Vec<T>> {
        match self {
            Rows::Keep(v) => Some(v),
            Rows::Match(rest) => rest.is_empty().then(Vec::new),
        }
    }
}

#[cfg(test)]
fn read_state(
    db: &rusqlite::Connection,
    header_digest: fmt::Hash,
    prefix: fmt::Hash,
    vault: fmt::Id,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<CheckpointState> {
    scan_state(db, header_digest, prefix, vault, None, true, stop)?
        .ok_or_else(|| SsyncError::Corrupt("checkpoint state scan".into()))
}

/// Exactly `read_state(..) == *expect`, streamed: stops at the first differing row.
#[cfg(test)]
fn state_matches(
    db: &rusqlite::Connection,
    header_digest: fmt::Hash,
    prefix: fmt::Hash,
    vault: fmt::Id,
    expect: &CheckpointState,
    payloads: bool,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<bool> {
    if (expect.header_digest, expect.prefix, expect.vault) != (header_digest, prefix, vault) {
        return Ok(false);
    }
    Ok(scan_state(
        db,
        header_digest,
        prefix,
        vault,
        Some(expect),
        payloads,
        stop,
    )?
    .is_some())
}

/// `None` only when `expect` is given and the catalog differs from it.
#[cfg(test)]
fn scan_state(
    db: &rusqlite::Connection,
    header_digest: fmt::Hash,
    prefix: fmt::Hash,
    vault: fmt::Id,
    expect: Option<&CheckpointState>,
    payloads: bool,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<Option<CheckpointState>> {
    let seq: u64 = db.query_row("SELECT cursor FROM config", [], |r| r.get(0))?;
    if expect.is_some_and(|e| e.seq != seq) {
        return Ok(None);
    }
    let mut nodes = Rows::new(expect.map(|e| &e.nodes[..]));
    let mut stmt = db.prepare(
        "SELECT id,parent,name,display,kind,mtime,seq,created,removed,visible,src,op,
         size,mime,width,height,duration,taken,thumb FROM nodes ORDER BY id",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        crate::work::check(stop)?;
        let kind: i64 = r.get("kind")?;
        let src: Option<u64> = r.get("src")?;
        let op: Option<u32> = r.get("op")?;
        let row = ck::CheckpointNode {
            id: r
                .get::<_, Vec<u8>>("id")?
                .try_into()
                .map_err(|_| SsyncError::Corrupt("node id width".into()))?,
            parent: r
                .get::<_, Vec<u8>>("parent")?
                .try_into()
                .map_err(|_| SsyncError::Corrupt("node parent width".into()))?,
            name: r.get("name")?,
            display: r.get("display")?,
            kind: match kind {
                1 => fmt::NodeKind::Dir,
                2 => fmt::NodeKind::File,
                _ => return Err(SsyncError::Corrupt("node kind".into())),
            },
            mtime_ms: r.get("mtime")?,
            seq: r.get("seq")?,
            created_seq: r.get("created")?,
            removed: r.get::<_, i64>("removed")? != 0,
            visible: r.get::<_, i64>("visible")? != 0,
            src: src.zip(op),
            size: r.get("size")?,
            mime: r.get("mime")?,
            width: r.get("width")?,
            height: r.get("height")?,
            duration_ms: r.get::<_, i64>("duration")? as u64,
            taken_at_ms: r.get("taken")?,
            thumb: r
                .get::<_, Option<Vec<u8>>>("thumb")?
                .map(|t| {
                    t.try_into()
                        .map_err(|_| SsyncError::Corrupt("thumb id".into()))
                })
                .transpose()?,
        };
        if !nodes.put(row) {
            return Ok(None);
        }
    }
    let mut chunks = Rows::new(expect.map(|e| &e.chunks[..]));
    let mut stmt = db.prepare("SELECT node,idx,blob,plain_len FROM chunks ORDER BY node,idx")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        crate::work::check(stop)?;
        let row = ck::CheckpointChunk {
            node: r
                .get::<_, Vec<u8>>(0)?
                .try_into()
                .map_err(|_| SsyncError::Corrupt("chunk node width".into()))?,
            idx: r.get(1)?,
            blob: r
                .get::<_, Vec<u8>>(2)?
                .try_into()
                .map_err(|_| SsyncError::Corrupt("chunk blob width".into()))?,
            plain_len: r.get(3)?,
        };
        if !chunks.put(row) {
            return Ok(None);
        }
    }
    let mut seen = Rows::new(expect.map(|e| &e.seen[..]));
    let mut stmt = db.prepare(if payloads {
        "SELECT seq,rid,payload FROM seen ORDER BY seq"
    } else {
        "SELECT seq,rid,NULL FROM seen ORDER BY seq"
    })?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        crate::work::check(stop)?;
        let row = ck::CheckpointSeen {
            seq: r.get(0)?,
            rid: r
                .get::<_, Vec<u8>>(1)?
                .try_into()
                .map_err(|_| SsyncError::Corrupt("seen rid width".into()))?,
            payload: r.get(2)?,
        };
        if !seen.put(row) {
            return Ok(None);
        }
    }
    let mut counters = Rows::new(expect.map(|e| &e.counters[..]));
    let mut stmt = db.prepare("SELECT device,highest FROM counters ORDER BY device")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        crate::work::check(stop)?;
        let row = ck::CheckpointCounter {
            device: r
                .get::<_, Vec<u8>>(0)?
                .try_into()
                .map_err(|_| SsyncError::Corrupt("counter device width".into()))?,
            highest: u64::from_be_bytes(
                r.get::<_, Vec<u8>>(1)?
                    .try_into()
                    .map_err(|_| SsyncError::Corrupt("counter width".into()))?,
            ),
        };
        if !counters.put(row) {
            return Ok(None);
        }
    }
    let (Some(nodes), Some(chunks), Some(seen), Some(counters)) =
        (nodes.done(), chunks.done(), seen.done(), counters.done())
    else {
        return Ok(None);
    };
    Ok(Some(CheckpointState {
        seq,
        vault,
        prefix,
        header_digest,
        nodes,
        chunks,
        seen,
        counters,
    }))
}

const STATE_ROWS: [&str; 4] = [
    "SELECT id,parent,name,display,kind,mtime,seq,created,removed,visible,src,op,
     size,mime,width,height,duration,taken,thumb FROM nodes ORDER BY id",
    "SELECT node,idx,blob,plain_len FROM chunks ORDER BY node,idx",
    "SELECT seq,rid,payload FROM seen ORDER BY seq",
    "SELECT device,highest FROM counters ORDER BY device",
];

fn same_rows(
    a: &rusqlite::Connection,
    b: &rusqlite::Connection,
    sql: &str,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<bool> {
    let (mut a, mut b) = (a.prepare(sql)?, b.prepare(sql)?);
    let columns = a.column_count();
    let (mut a, mut b) = (a.query([])?, b.query([])?);
    loop {
        crate::work::check(stop)?;
        match (a.next()?, b.next()?) {
            (None, None) => return Ok(true),
            (Some(x), Some(y)) => {
                for i in 0..columns {
                    if x.get_ref(i)? != y.get_ref(i)? {
                        return Ok(false);
                    }
                }
            }
            _ => return Ok(false),
        }
    }
}

fn encoded_lens(db: &rusqlite::Connection) -> Result<Option<(u64, u64)>> {
    let (nodes, strings, srcs, thumbs): (u64, u64, u64, u64) = db.query_row(
        "SELECT count(*),coalesce(sum(length(CAST(name AS BLOB))+length(CAST(display AS BLOB))
         +length(CAST(mime AS BLOB))),0),count(CASE WHEN src IS NOT NULL AND op IS NOT NULL
         THEN 1 END),count(thumb) FROM nodes",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let (seen, payloads, payload_bytes): (u64, u64, u64) = db.query_row(
        "SELECT count(*),count(payload),coalesce(sum(length(CAST(payload AS BLOB))),0) FROM seen",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let count = |table: &str| {
        let sql = format!("SELECT count(*) FROM {table}");
        db.query_row(&sql, [], |r| r.get::<_, u64>(0))
    };
    Ok(
        ck::min_rows_bytes(nodes, count("chunks")?, seen, count("counters")?).and_then(|min| {
            ck::exact_rows_bytes(min, strings, srcs, thumbs, payloads, payload_bytes)
        }),
    )
}

fn encoding(lens: Option<(u64, u64)>, max: u64) -> Option<bool> {
    let (rows, full) = lens?;
    if full.checked_add(ck::ENVELOPE_OVERHEAD)? <= max {
        Some(false)
    } else {
        (rows <= ck::MAX_COMPACT_PLAINTEXT as u64).then_some(true)
    }
}

fn bootstrap_fallback(e: &SsyncError) -> bool {
    matches!(
        e,
        SsyncError::Protocol(_)
            | SsyncError::Corrupt(_)
            | SsyncError::InvalidArgument(_)
            | SsyncError::Conflict(_)
    )
}

/// Install a decoded checkpoint state into an empty catalog, atomically: one
/// transaction fills nodes, chunks, seen (with needed source payloads),
/// counters and the cursor, and rebuilds the trigram index from its final
/// rows. `counters` carries the replay totals to surface for this install
/// (defaults for the checkpoint itself). Any failure rolls the whole install
/// back; the caller replays.
/// Stream checkpoint rows directly from SQLite cursors into `CheckpointStreamEncoder`
/// without materializing `CheckpointState` vectors in memory.
fn encode_db_state_streaming(
    db: &rusqlite::Connection,
    header: ck::CheckpointHeader,
    compact: bool,
    capacity: usize,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<Option<Zeroizing<Vec<u8>>>> {
    let count = |table: &str| {
        let sql = format!("SELECT count(*) FROM {table}");
        db.query_row(&sql, [], |r| r.get::<_, u64>(0))
    };
    let n_nodes = count("nodes")?;
    let n_chunks = count("chunks")?;
    let n_seen = count("seen")?;
    let n_counters = count("counters")?;

    let mut enc = ck::CheckpointStreamEncoder::with_capacity(header, capacity, !compact);

    enc.begin_nodes(n_nodes);
    {
        let mut stmt = db.prepare(
            "SELECT id,parent,name,display,kind,mtime,seq,created,removed,visible,src,op,
             size,mime,width,height,duration,taken,thumb FROM nodes ORDER BY id",
        )?;
        let mut rows = stmt.query([])?;
        let mut written = 0u64;
        while let Some(r) = rows.next()? {
            crate::work::check(stop)?;
            let kind: i64 = r.get("kind")?;
            let src: Option<u64> = r.get("src")?;
            let op: Option<u32> = r.get("op")?;
            let row = ck::CheckpointNode {
                id: r
                    .get::<_, Vec<u8>>("id")?
                    .try_into()
                    .map_err(|_| SsyncError::Corrupt("node id width".into()))?,
                parent: r
                    .get::<_, Vec<u8>>("parent")?
                    .try_into()
                    .map_err(|_| SsyncError::Corrupt("node parent width".into()))?,
                name: r.get("name")?,
                display: r.get("display")?,
                kind: match kind {
                    1 => fmt::NodeKind::Dir,
                    2 => fmt::NodeKind::File,
                    _ => return Err(SsyncError::Corrupt("node kind".into())),
                },
                mtime_ms: r.get("mtime")?,
                seq: r.get("seq")?,
                created_seq: r.get("created")?,
                removed: r.get::<_, i64>("removed")? != 0,
                visible: r.get::<_, i64>("visible")? != 0,
                src: src.zip(op),
                size: r.get("size")?,
                mime: r.get("mime")?,
                width: r.get("width")?,
                height: r.get("height")?,
                duration_ms: r.get::<_, i64>("duration")? as u64,
                taken_at_ms: r.get("taken")?,
                thumb: r
                    .get::<_, Option<Vec<u8>>>("thumb")?
                    .map(|t| {
                        t.try_into()
                            .map_err(|_| SsyncError::Corrupt("thumb id".into()))
                    })
                    .transpose()?,
            };
            enc.write_node(&row);
            written += 1;
        }
        if written != n_nodes {
            return Err(SsyncError::Corrupt("checkpoint node count".into()));
        }
    }

    enc.begin_chunks(n_chunks);
    {
        let mut stmt = db.prepare("SELECT node,idx,blob,plain_len FROM chunks ORDER BY node,idx")?;
        let mut rows = stmt.query([])?;
        let mut written = 0u64;
        while let Some(r) = rows.next()? {
            crate::work::check(stop)?;
            let row = ck::CheckpointChunk {
                node: r
                    .get::<_, Vec<u8>>(0)?
                    .try_into()
                    .map_err(|_| SsyncError::Corrupt("chunk node width".into()))?,
                idx: r.get(1)?,
                blob: r
                    .get::<_, Vec<u8>>(2)?
                    .try_into()
                    .map_err(|_| SsyncError::Corrupt("chunk blob width".into()))?,
                plain_len: r.get(3)?,
            };
            enc.write_chunk(&row);
            written += 1;
        }
        if written != n_chunks {
            return Err(SsyncError::Corrupt("checkpoint chunk count".into()));
        }
    }

    enc.begin_seen(n_seen);
    {
        let mut stmt = db.prepare(if compact {
            "SELECT seq,rid,NULL FROM seen ORDER BY seq"
        } else {
            "SELECT seq,rid,payload FROM seen ORDER BY seq"
        })?;
        let mut rows = stmt.query([])?;
        let mut written = 0u64;
        while let Some(r) = rows.next()? {
            crate::work::check(stop)?;
            let seen_seq: u64 = r.get(0)?;
            let rid: fmt::Id = r
                .get_ref(1)?
                .as_blob()
                .map_err(|_| SsyncError::Corrupt("seen rid blob".into()))?
                .try_into()
                .map_err(|_| SsyncError::Corrupt("seen rid width".into()))?;
            let payload: Option<&[u8]> = r
                .get_ref(2)?
                .as_blob_or_null()
                .map_err(|_| SsyncError::Corrupt("seen payload blob".into()))?;
            enc.write_seen(seen_seq, &rid, payload);
            written += 1;
        }
        if written != n_seen {
            return Err(SsyncError::Corrupt("checkpoint seen count".into()));
        }
    }

    enc.begin_counters(n_counters);
    {
        let mut stmt = db.prepare("SELECT device,highest FROM counters ORDER BY device")?;
        let mut rows = stmt.query([])?;
        let mut written = 0u64;
        while let Some(r) = rows.next()? {
            crate::work::check(stop)?;
            let row = ck::CheckpointCounter {
                device: r
                    .get::<_, Vec<u8>>(0)?
                    .try_into()
                    .map_err(|_| SsyncError::Corrupt("counter device width".into()))?,
                highest: u64::from_be_bytes(
                    r.get::<_, Vec<u8>>(1)?
                        .try_into()
                        .map_err(|_| SsyncError::Corrupt("counter width".into()))?,
                ),
            };
            enc.write_counter(&row);
            written += 1;
        }
        if written != n_counters {
            return Err(SsyncError::Corrupt("checkpoint counter count".into()));
        }
    }

    if compact {
        Ok(enc.finish_compact()?)
    } else {
        Ok(Some(enc.finish()))
    }
}

/// Stream rows directly from `CheckpointStreamDecoder` into SQLite `tx` without
/// materializing `CheckpointState`.
fn install_streamed_rows(
    tx: &Connection,
    plain: &[u8],
    rehydrated: &std::collections::BTreeMap<u64, Vec<u8>>,
    counters: Counters,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<()> {
    let mut dec = ck::CheckpointStreamDecoder::new(plain)?;
    let seq = dec.header().seq;
    tx.execute("DELETE FROM nodes", [])?;
    tx.execute("DELETE FROM chunks", [])?;
    tx.execute("DELETE FROM seen", [])?;
    tx.execute("DELETE FROM counters", [])?;
    tx.execute_batch("DROP TRIGGER names_insert; DROP TRIGGER names_change;")?;
    {
        let mut node = tx.prepare_cached(
            "INSERT INTO nodes(id,parent,name,display,folded,kind,mtime,seq,created,removed,
             visible,covered,src,op,size,mime,width,height,duration,taken,thumb,local_bytes)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,0,?,?,?,?,?,?,?,?,?,0)",
        )?;
        dec.read_nodes::<SsyncError>(|n| {
            crate::work::check(stop)?;
            let src = n.src.map(|(s, _)| s as i64);
            let op = n.src.map(|(_, o)| o);
            node.execute(params![
                &n.id[..],
                &n.parent[..],
                n.name,
                n.display,
                crate::index::fold(&n.name),
                n.kind as i32,
                n.mtime_ms,
                n.seq,
                n.created_seq,
                n.removed as i64,
                n.visible as i64,
                src,
                op,
                n.size,
                n.mime,
                n.width,
                n.height,
                n.duration_ms as i64,
                n.taken_at_ms,
                n.thumb.map(|t| t.to_vec()),
            ])?;
            Ok(())
        })?;
    }
    {
        let mut chunk =
            tx.prepare_cached("INSERT INTO chunks(node,idx,blob,plain_len) VALUES(?,?,?,?)")?;
        dec.read_chunks::<SsyncError>(|c| {
            crate::work::check(stop)?;
            chunk.execute(params![&c.node[..], c.idx, &c.blob[..], c.plain_len])?;
            Ok(())
        })?;
    }
    {
        let mut seen = tx.prepare_cached("INSERT INTO seen(seq,rid,payload) VALUES(?,?,?)")?;
        dec.read_seen::<SsyncError>(|seen_seq, rid, payload| {
            crate::work::check(stop)?;
            let effective = payload.or_else(|| rehydrated.get(&seen_seq).map(Vec::as_slice));
            seen.execute(params![seen_seq, &rid[..], effective])?;
            Ok(())
        })?;
    }
    {
        let mut counter = tx.prepare_cached(
            "INSERT INTO counters VALUES(?,?) ON CONFLICT(device) DO UPDATE SET highest=excluded.highest",
        )?;
        dec.read_counters::<SsyncError>(|c| {
            crate::work::check(stop)?;
            counter.execute(params![&c.device[..], c.highest.to_be_bytes().to_vec()])?;
            Ok(())
        })?;
    }
    dec.finish()?;
    tx.execute("INSERT INTO names(names) VALUES('rebuild')", [])?;
    tx.execute_batch(include_str!("name_triggers.sql"))?;
    crate::rank::flush(tx, stop)?;
    tx.execute(
        "UPDATE config SET cursor=?,applied=?,rejected=?,changed=?",
        params![
            seq,
            counters.applied as i64,
            counters.rejected as i64,
            counters.changed
        ],
    )?;
    Ok(())
}

/// Cursor-to-cursor catalog copy from a validated scratch `Attempt` connection into
/// `dest` inside a single atomic transaction (zero `CheckpointState` materialization).
fn copy_catalog_rows(
    src: &rusqlite::Connection,
    dest: &mut rusqlite::Connection,
    queries: &crate::query::Pool,
    final_seq: u64,
    counters: Counters,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<()> {
    let tx = dest.transaction()?;
    let staging = queries.staging();
    tx.execute("DELETE FROM nodes", [])?;
    tx.execute("DELETE FROM chunks", [])?;
    tx.execute("DELETE FROM seen", [])?;
    tx.execute("DELETE FROM counters", [])?;
    tx.execute_batch("DROP TRIGGER names_insert; DROP TRIGGER names_change;")?;
    {
        let mut read = src.prepare(
            "SELECT id,parent,name,display,folded,kind,mtime,seq,created,removed,
             visible,src,op,size,mime,width,height,duration,taken,thumb FROM nodes ORDER BY id",
        )?;
        let mut write = tx.prepare_cached(
            "INSERT INTO nodes(id,parent,name,display,folded,kind,mtime,seq,created,removed,
             visible,covered,src,op,size,mime,width,height,duration,taken,thumb,local_bytes)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,0,?,?,?,?,?,?,?,?,?,0)",
        )?;
        let mut rows = read.query([])?;
        while let Some(r) = rows.next()? {
            crate::work::check(stop)?;
            let mut vals = Vec::with_capacity(20);
            for col in 0..20 {
                vals.push(r.get::<_, rusqlite::types::Value>(col)?);
            }
            write.execute(rusqlite::params_from_iter(&vals))?;
        }
    }
    {
        let mut read = src.prepare("SELECT node,idx,blob,plain_len FROM chunks ORDER BY node,idx")?;
        let mut write =
            tx.prepare_cached("INSERT INTO chunks(node,idx,blob,plain_len) VALUES(?,?,?,?)")?;
        let mut rows = read.query([])?;
        while let Some(r) = rows.next()? {
            crate::work::check(stop)?;
            let vals = [
                r.get::<_, rusqlite::types::Value>(0)?,
                r.get::<_, rusqlite::types::Value>(1)?,
                r.get::<_, rusqlite::types::Value>(2)?,
                r.get::<_, rusqlite::types::Value>(3)?,
            ];
            write.execute(rusqlite::params_from_iter(&vals))?;
        }
    }
    {
        let mut read = src.prepare("SELECT seq,rid,payload FROM seen ORDER BY seq")?;
        let mut write = tx.prepare_cached("INSERT INTO seen(seq,rid,payload) VALUES(?,?,?)")?;
        let mut rows = read.query([])?;
        while let Some(r) = rows.next()? {
            crate::work::check(stop)?;
            let vals = [
                r.get::<_, rusqlite::types::Value>(0)?,
                r.get::<_, rusqlite::types::Value>(1)?,
                r.get::<_, rusqlite::types::Value>(2)?,
            ];
            write.execute(rusqlite::params_from_iter(&vals))?;
        }
    }
    {
        let mut read = src.prepare("SELECT device,highest FROM counters ORDER BY device")?;
        let mut write = tx.prepare_cached(
            "INSERT INTO counters VALUES(?,?) ON CONFLICT(device) DO UPDATE SET highest=excluded.highest",
        )?;
        let mut rows = read.query([])?;
        while let Some(r) = rows.next()? {
            crate::work::check(stop)?;
            let vals = [
                r.get::<_, rusqlite::types::Value>(0)?,
                r.get::<_, rusqlite::types::Value>(1)?,
            ];
            write.execute(rusqlite::params_from_iter(&vals))?;
        }
    }
    tx.execute("INSERT INTO names(names) VALUES('rebuild')", [])?;
    tx.execute_batch(include_str!("name_triggers.sql"))?;
    crate::rank::flush(&tx, stop)?;
    tx.execute(
        "UPDATE config SET cursor=?,applied=?,rejected=?,changed=?",
        params![
            final_seq,
            counters.applied as i64,
            counters.rejected as i64,
            counters.changed
        ],
    )?;
    drop(staging);
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog(name: &str, payload: &[u8]) -> rusqlite::Connection {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("schema.sql")).unwrap();
        db.execute_batch(
            "INSERT INTO config(singleton,url,token,device,cursor) VALUES(1,'','','',2);
             INSERT INTO seen VALUES(1,zeroblob(16),NULL);
             INSERT INTO counters VALUES(zeroblob(16),zeroblob(8));
             INSERT INTO chunks VALUES(zeroblob(16),0,zeroblob(32),5);",
        )
        .unwrap();
        db.execute("INSERT INTO seen VALUES(2,?,?)", [&[1; 16][..], payload])
            .unwrap();
        db.execute(
            "INSERT INTO nodes(id,parent,name,display,folded,kind,mtime,seq,created,removed,
             visible,covered,src,op,size,mime,width,height,duration,taken,thumb)
             VALUES(zeroblob(16),zeroblob(16),?1,?1,?1,2,0,2,2,0,1,0,2,0,5,'é',0,0,0,0,zeroblob(32))",
            [name],
        )
        .unwrap();
        db
    }

    #[test]
    fn checkpoint_exact_length_divergence_and_compact() {
        let stop = std::sync::atomic::AtomicBool::new(false);
        let (h, p, v) = ([1; 32], [2; 32], [3; 16]);
        let scratch = catalog("näme", &[7; 300]);
        let full = read_state(&scratch, h, p, v, &stop).unwrap();
        let compact = scan_state(&scratch, h, p, v, None, false, &stop)
            .unwrap()
            .unwrap();
        assert!(compact.seen.iter().all(|s| s.payload.is_none()));
        let lens = encoded_lens(&scratch).unwrap().unwrap();
        let exact = (
            ck::encode_state(&compact).len() as u64,
            ck::encode_state(&full).len() as u64,
        );
        assert_eq!(lens, exact);
        assert_eq!(lens.1, lens.0 + 4 + 300);

        let fits = lens.1 + ck::ENVELOPE_OVERHEAD;
        assert_eq!(encoding(Some(lens), fits), Some(false));
        assert_eq!(encoding(Some(lens), fits - 1), Some(true));
        let cap = ck::MAX_COMPACT_PLAINTEXT as u64;
        let min = ck::min_rows_bytes(1, 1, 2, 1).unwrap();
        assert!(min < cap);
        let oversized = ck::exact_rows_bytes(min, cap, 1, 1, 1, 300);
        assert!(oversized.is_some());
        assert_eq!(encoding(oversized, 16 << 20), None);
        let overflow = ck::exact_rows_bytes(min, 0, 0, 0, 1, u64::MAX);
        assert_eq!(overflow, None);
        assert_eq!(encoding(overflow, u64::MAX), None);
        assert_eq!(encoding(Some((cap, u64::MAX)), u64::MAX), None);
        assert_eq!(encoding(Some((cap, cap << 1)), 16 << 20), Some(true));
        assert_eq!(encoding(Some((cap + 1, cap << 1)), 16 << 20), None);

        let live = catalog("näme", &[7; 300]);
        assert!(state_matches(&live, h, p, v, &full, true, &stop).unwrap());
        assert!(state_matches(&live, h, p, v, &compact, false, &stop).unwrap());
        for sql in STATE_ROWS {
            assert!(same_rows(&live, &scratch, sql, &stop).unwrap());
        }
        let sealed = ck::encode_compact_state(&compact).unwrap().unwrap();
        assert_eq!(
            ck::decode_bootstrap_state(&sealed).unwrap(),
            (compact.clone(), true)
        );

        let mut other = vec![7; 300];
        other[299] = 8;
        for diverged in [catalog("näme", &other), catalog("näme", &[7; 299])] {
            assert!(!state_matches(&diverged, h, p, v, &full, true, &stop).unwrap());
            assert!(state_matches(&diverged, h, p, v, &compact, false, &stop).unwrap());
            assert!(!same_rows(&diverged, &scratch, STATE_ROWS[2], &stop).unwrap());
        }
        let renamed = catalog("name", &[7; 300]);
        assert!(!state_matches(&renamed, h, p, v, &compact, false, &stop).unwrap());
        assert!(!same_rows(&renamed, &scratch, STATE_ROWS[0], &stop).unwrap());
        live.execute("DELETE FROM seen WHERE seq=2", []).unwrap();
        assert!(!same_rows(&live, &scratch, STATE_ROWS[2], &stop).unwrap());

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(same_rows(&renamed, &scratch, STATE_ROWS[0], &stop).is_err());
    }

    #[test]
    fn streaming_codec_is_wire_identical_and_local_compaction_reclaims_orphans() {
        let stop = std::sync::atomic::AtomicBool::new(false);
        let (h, p, v) = ([9; 32], [8; 32], [7; 16]);
        let scratch = catalog("stream-tëst", &[0x5a; 512]);
        let full = read_state(&scratch, h, p, v, &stop).unwrap();
        let compact = scan_state(&scratch, h, p, v, None, false, &stop)
            .unwrap()
            .unwrap();
        let lens = encoded_lens(&scratch).unwrap().unwrap();
        let header = ck::CheckpointHeader {
            seq: full.seq,
            vault: v,
            prefix: p,
            header_digest: h,
        };

        // Full v1 streaming encoder must match `encode_state` byte-for-byte.
        let streamed_full =
            encode_db_state_streaming(&scratch, header, false, lens.1 as usize, &stop)
                .unwrap()
                .unwrap();
        assert_eq!(streamed_full.as_slice(), ck::encode_state(&full).as_slice());

        // Compact v2 streaming encoder must match `encode_compact_state` byte-for-byte.
        let streamed_compact =
            encode_db_state_streaming(&scratch, header, true, lens.0 as usize, &stop)
                .unwrap()
                .unwrap();
        assert_eq!(
            streamed_compact.as_slice(),
            ck::encode_compact_state(&compact).unwrap().unwrap().as_slice()
        );

        // Streaming inspect + streaming install into an empty DB must match legacy `install_rows`.
        let (unwrapped, is_compact) =
            ck::unwrap_bootstrap_plaintext(streamed_compact).unwrap();
        assert!(is_compact);
        let (inspected_header, needed) =
            ck::inspect_checkpoint_stream(&unwrapped, true).unwrap();
        assert_eq!(inspected_header, header);
        assert!(needed.contains_key(&2));
        let mut rehydrated = std::collections::BTreeMap::new();
        rehydrated.insert(2, vec![0x5a; 512]);

        let mut target = rusqlite::Connection::open_in_memory().unwrap();
        target.execute_batch(include_str!("schema.sql")).unwrap();
        target.execute_batch(include_str!("name_triggers.sql")).unwrap();
        target.execute_batch(include_str!("accounting.sql")).unwrap();
        target.execute_batch(include_str!("pin_summary.sql")).unwrap();
        target
            .execute(
                "INSERT INTO config(singleton,url,token,device,cursor) VALUES(1,'','','',0)",
                [],
            )
            .unwrap();
        {
            let tx = target.transaction().unwrap();
            install_streamed_rows(&tx, &unwrapped, &rehydrated, Counters::default(), &stop)
                .unwrap();
            tx.commit().unwrap();
        }
        for sql in STATE_ROWS {
            assert!(same_rows(&target, &scratch, sql, &stop).unwrap());
        }

        // Local SQLCipher compaction test: plant orphaned seen + version_frames payloads and verify
        // `compact_local_store` prunes them and shrinks `store.db` on disk without losing live state.
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let cache = dir.path().join("cache");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&cache).unwrap();
        let remote = ssync_net::MemoryRemote::new();
        let (vh, _mk, rk) = VaultHeader::create("compaction-pw").unwrap();
        remote.create_vault(&vh.to_json().unwrap()).unwrap();
        let vault = Vault::open_with_remote(
            data.to_string_lossy().into_owned(),
            cache.to_string_lossy().into_owned(),
            Box::new(remote),
        )
        .unwrap();
        vault
            .configure(
                "http://127.0.0.1:1".into(),
                "t".repeat(32),
                "dev".into(),
            )
            .unwrap();
        vault
            .unlock_with_recovery_key(rk.to_text().to_string())
            .unwrap();
        {
            let g = vault.unlocked().unwrap();
            g.db.execute_batch(crate::history::SCHEMA).unwrap();
            let big = vec![0xaa_u8; 512 * 1024];
            g.db.execute(
                "INSERT INTO seen(seq,rid,payload) VALUES(99,?,?)",
                params![&[9u8; 16][..], &big],
            )
            .unwrap();
            g.db.execute(
                "INSERT INTO version_frames(seq,rid,payload) VALUES(99,?,?)",
                params![&[9u8; 16][..], &big],
            )
            .unwrap();
        }
        let report = vault.compact_local_store().unwrap();
        assert_eq!(report.pruned_frames, 2);
        assert!(
            report.reclaimed_bytes > 512 * 1024,
            "expected >512 KiB reclaimed by VACUUM, got {report:?}"
        );
    }

    #[test]
    fn gc_declare_and_sweep_protects_live_trash_history_and_queue_while_reclaiming_orphans() {
        struct MemSrc<'a>(&'a [u8]);
        impl crate::ByteSource for MemSrc<'_> {
            fn len(&self) -> Result<u64> {
                Ok(self.0.len() as u64)
            }
            fn read(&self, offset: u64, len: u32) -> Result<Vec<u8>> {
                let s = (offset as usize).min(self.0.len());
                let e = s.saturating_add(len as usize).min(self.0.len());
                Ok(self.0[s..e].to_vec())
            }
        }
        struct NoProg;
        impl crate::TransferProgress for NoProg {
            fn on_progress(&self, _: u64, _: u64) {}
        }

        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let cache = dir.path().join("cache");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&cache).unwrap();

        let remote = ssync_net::MemoryRemote::new();
        remote.set_storage_features(Some(StorageFeatures {
            checkpoint: true,
            max_checkpoint_bytes: Some(ssync_net::MAX_CHECKPOINT_BYTES as u64),
            gc: Some(ssync_net::GcMode::Sweep),
        }));
        remote.enable_gc_sweep_v2();

        let (vh, _mk, rk) = VaultHeader::create("sweep-pw").unwrap();
        remote.create_vault(&vh.to_json().unwrap()).unwrap();
        let vault = Vault::open_with_remote(
            data.to_string_lossy().into_owned(),
            cache.to_string_lossy().into_owned(),
            Box::new(remote.clone()),
        )
        .unwrap();
        vault
            .configure("http://127.0.0.1:1".into(), "t".repeat(32), "dev".into())
            .unwrap();
        vault
            .unlock_with_recovery_key(rk.to_text().to_string())
            .unwrap();

        let cancel = CancelToken::new();
        // 1. Upload a file v1 ("version-1"), then overwrite it with v2 ("version-2") so v1 lives only in version_blobs!
        let up_v1 = vault
            .upload_stream(
                crate::UploadRequest {
                    parent_id: crate::ROOT_ID.into(),
                    name: "report.txt".into(),
                    mime: "text/plain".into(),
                    size: 16,
                    mtime_ms: 1_700_000_000_000,
                    taken_at_ms: 0,
                    width: 0,
                    height: 0,
                    duration_ms: 0,
                    thumb: None,
                    conflict_policy: crate::ConflictPolicy::Overwrite,
                },
                &MemSrc(b"version-1-secret"),
                &NoProg,
                &cancel,
            )
            .unwrap();
        let _up_v2 = vault
            .upload_stream(
                crate::UploadRequest {
                    parent_id: crate::ROOT_ID.into(),
                    name: "report.txt".into(),
                    mime: "text/plain".into(),
                    size: 16,
                    mtime_ms: 1_700_000_005_000,
                    taken_at_ms: 0,
                    width: 0,
                    height: 0,
                    duration_ms: 0,
                    thumb: None,
                    conflict_policy: crate::ConflictPolicy::Overwrite,
                },
                &MemSrc(b"version-2-secret"),
                &NoProg,
                &cancel,
            )
            .unwrap();

        // 2. Upload another file and soft-delete it into `/.ssync-trash`.
        let trashed = vault
            .upload_stream(
                crate::UploadRequest {
                    parent_id: crate::ROOT_ID.into(),
                    name: "in-trash.txt".into(),
                    mime: "text/plain".into(),
                    size: 12,
                    mtime_ms: 1_700_000_010_000,
                    taken_at_ms: 0,
                    width: 0,
                    height: 0,
                    duration_ms: 0,
                    thumb: None,
                    conflict_policy: crate::ConflictPolicy::Overwrite,
                },
                &MemSrc(b"trash-secret"),
                &NoProg,
                &cancel,
            )
            .unwrap();
        vault.trash_nodes(vec![trashed.node.id.clone()]).unwrap();

        // 3. Plant an orphaned blob on the server (simulating an evicted version beyond max_versions or failed upload).
        let orphan_bytes = b"unreferenced-orphan-ciphertext-blob".to_vec();
        let orphan_id = fmt::blob_id(&orphan_bytes);
        remote.put_blob(&orphan_id, &orphan_bytes).unwrap();
        assert!(remote.has_blob(&orphan_id).unwrap());

        // 4. Execute `gc_declare_and_sweep`: must reclaim ONLY `orphan_id` while protecting live v2, historical v1, and trashed file!
        let outcome = vault.gc_declare_and_sweep().unwrap();
        let GcSweepOutcome::Swept(swept) = outcome else {
            panic!("expected Swept outcome, got {outcome:?}");
        };
        assert_eq!(swept.reclaimed_ids, 1);
        assert_eq!(swept.reclaimed_bytes, orphan_bytes.len() as u64);
        assert!(!remote.has_blob(&orphan_id).unwrap());

        // Clear local cache to prove all retained versions + trash can still be fetched from the server!
        vault.clear_cache().unwrap();
        let reader = vault.open_file(up_v1.node.id.clone()).unwrap();
        assert_eq!(reader.read(0, 64).unwrap(), b"version-2-secret");
        let versions = vault.list_node_versions(up_v1.node.id.clone()).unwrap();
        assert_eq!(versions.len(), 2);
        let restored_v1 = vault
            .restore_node_version(up_v1.node.id.clone(), versions[1].version_seq)
            .unwrap();
        let reader_v1 = vault.open_file(restored_v1.id).unwrap();
        assert_eq!(reader_v1.read(0, 64).unwrap(), b"version-1-secret");
        let restored_trash = vault
            .restore_trash_nodes(vec![trashed.node.id])
            .unwrap();
        let reader_trash = vault.open_file(restored_trash[0].id.clone()).unwrap();
        assert_eq!(reader_trash.read(0, 64).unwrap(), b"trash-secret");
    }
}
