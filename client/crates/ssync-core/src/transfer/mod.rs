//! Unified bulk, parallel and resumable transfer engine (CLIENT_API §7.1).
//!
//! - `budget`: aggregate per-direction byte pacing.
//! - `queue`: the durable SQLCipher transfer queue and per-job chunk journal.
//! - `driver`: focus-aware selection, parallel chunk workers, the small-blob
//!   batch lane and single-record publication.
//!
//! Parallel chunk prefetch on the read side lives in `blobs::FileReader`.
//!
//! Invariants shared with the rest of the vault: no SQL transaction spans source
//! or network I/O; the session mutex is never held across a `ByteSource`, progress
//! or HTTP call; lock drops file keys immediately. The journal keeps only blob
//! IDs, plaintext chunk digests and ciphertext inside the encrypted store, so a
//! killed process leaves no plaintext and resumes without re-uploading finished
//! chunks (CLIENT_API §7.1, FORMAT §1 resume rules).
pub(super) mod budget;
mod driver;
pub(super) mod queue;

use super::*;
pub(super) use budget::Limits;
use ssync_format as fmt;
/// Chunk (and blob) size sealed by the transfer engine.
pub(super) const CHUNK: u32 = fmt::blob::WRITER_CHUNK_SIZE;

/// How a durable transfer invocation handles a typed `upload_busy` refusal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UploadBusyPolicy {
    /// Preserve the existing individual-PUT retry budget (three total attempts).
    /// Batch requests already return busy refusals without an inline retry.
    #[default]
    RetryInline,
    /// Return the first typed busy refusal to the scheduling owner without an
    /// inline busy retry. Network retries and admission waits are unchanged.
    Defer,
}

/// Per-invocation durable driver options; never persisted or shared with other
/// runs. Existing run methods use `Default` for backwards compatibility.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TransferRunOptions {
    pub upload_busy: UploadBusyPolicy,
}

/// Resolves the source of a queued job at run time. A durable job never owns a
/// platform handle: after a restart the host re-opens the source by job id and
/// validates its identity before the driver reads a chunk.
pub trait TransferSources: Send + Sync {
    /// `Err` fails only that job (its state becomes `Failed` with the message).
    fn open<'s>(&'s self, job: u64) -> Result<Box<dyn ByteSource + 's>>;
}

/// Serves every requested job from one fixed byte string (tests and fixtures).
#[derive(Clone)]
pub struct Fixed(pub Vec<u8>);
impl ByteSource for Fixed {
    fn len(&self) -> Result<u64> {
        Ok(self.0.len() as u64)
    }
    fn read(&self, offset: u64, len: u32) -> Result<Vec<u8>> {
        let start = usize::try_from(offset).map_err(|_| source_range())?;
        let end = start.checked_add(len as usize).ok_or_else(source_range)?;
        Ok(self.0.get(start..end).ok_or_else(source_range)?.to_vec())
    }
}
fn source_range() -> SsyncError {
    SsyncError::InvalidArgument("upload source read out of range".into())
}
