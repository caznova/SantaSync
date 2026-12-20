//! sSync vault format (docs/FORMAT.md). Pure library: no I/O, network or database.
//! See this crate's README for the public API.
#![forbid(unsafe_code)]

pub mod blob;
pub mod cdc;
pub mod checkpoint;
mod crypto;
pub mod delta;
mod header;
pub mod index;
mod keys;
pub mod name;
pub mod record;

#[cfg(test)]
mod vectors;

pub use blob::{
    blob_id, check_chunk_size, chunk_byte_range, chunk_count, chunk_len, chunks_for_range,
    content_hash, open_chunk, open_thumb, seal_chunk, seal_thumb, verify_blob_id,
    verify_content_hash,
};
pub use checkpoint::{
    CheckpointChunk, CheckpointCounter, CheckpointHeader, CheckpointNode, CheckpointSeen,
    CheckpointState, CheckpointStreamDecoder, CheckpointStreamEncoder, decode_state, encode_state,
    envelope_aad, frame_bytes, inspect_checkpoint_stream, open, prefix_initial, prefix_next, seal,
    unwrap_bootstrap_plaintext,
};
pub use header::VaultHeader;
pub use index::{MemoryStore, Node, NodeStore, ROOT_ID, apply_op, apply_record, is_visible};
pub use keys::{CheckpointKey, FileKey, LocalKey, LogKey, MasterKey, RecoveryKey, random_id};
pub use name::{is_valid_name, normalize_name};
pub use record::{
    LogRecord, NodeKind, Op, PutNode, RemoveNode, open_record, seal_record, seal_record_v2,
};

/// Binary vault, record, device or node ID (hex is a transport/UI concern).
pub type Id = [u8; 16];
/// BLAKE3-256 digest, in binary.
pub type Hash = [u8; 32];
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    /// Malformed header, unknown format/version/alg, or KDF parameters out of range.
    #[error("invalid or unsupported vault header")]
    InvalidHeader,
    #[error("wrong password")]
    WrongPassword,
    #[error("wrong recovery key")]
    WrongRecoveryKey,
    #[error("invalid recovery key text")]
    InvalidRecoveryText,
    #[error("password derivation failed")]
    Kdf,
    #[error("operating system random source unavailable")]
    Random,
    /// Writer-only limit on the size of a single file entry (FORMAT.md section 4.1).
    #[error("file exceeds the writer's file size, chunk count, or blob size limit")]
    FileTooLarge,
    /// Bad input or envelope shape (wrong version byte, truncated, wrong length).
    #[error("invalid {0}")]
    Invalid(&'static str),
    /// A local writer supplied an operation the reducer would skip.
    #[error("invalid record operation: {0:?}")]
    InvalidOp(index::InvalidOp),
    /// AEAD tag did not verify: tampered bytes, wrong key or wrong AAD inputs.
    #[error("authentication failed")]
    Authentication,
    #[error("BLAKE3 digest mismatch")]
    HashMismatch,
    /// Authenticated record plaintext is not a valid `LogRecord`.
    #[error("invalid protobuf record")]
    Decode,
}

impl Error {
    /// True for errors that mean the data is damaged or forged (`Corrupt` in CLIENT_API.md).
    pub fn is_corruption(&self) -> bool {
        matches!(
            self,
            Error::Invalid(_) | Error::Authentication | Error::HashMismatch | Error::Decode
        )
    }
}
