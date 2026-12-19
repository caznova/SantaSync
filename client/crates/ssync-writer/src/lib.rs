//! Blocking write path for the sSync CLI. Endpoint configuration and UI belong to the caller.
#![forbid(unsafe_code)]

mod budget;
mod import;
mod issues;
mod journal;
pub use issues::{PathIssue, PathIssues};
mod media;
mod progress;
mod replay;
mod source;
mod state;
mod sys;
mod transport;
mod upload;
pub use transport::{ImportRetries, SingleAttemptRemote, WriterTransport};

pub use import::{ImportOptions, ImportReport, ImportSource};
pub use progress::Progress;

use ssync_format::{Id, LocalKey, LogKey, MasterKey, RecoveryKey, VaultHeader};
use ssync_net::{Remote, RemoteError, TransportInterrupt};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("vault is already initialized")]
    AlreadyInitialized,
    #[error("vault creation unconfirmed: {cause}")]
    UnconfirmedCreate {
        vault: Id,
        served: Option<Id>,
        key: RecoveryKey,
        cause: RemoteError,
    },
    #[error("recovery key rotation unconfirmed: {cause}")]
    UnconfirmedRecoveryRotate {
        vault: Id,
        key: RecoveryKey,
        cause: RemoteError,
    },
    #[error("server is not empty")]
    NotEmpty,
    #[error("vault is not initialized")]
    NotInitialized,
    #[error(transparent)]
    Format(#[from] ssync_format::Error),
    #[error(transparent)]
    Remote(#[from] RemoteError),
    #[error("local I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("writer database: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("corrupt writer.db: incomplete, damaged or wrong vault key")]
    Corrupt,
    #[error("invalid argument: {0}")]
    Argument(String),
    #[error("writer state: {0}")]
    State(String),
    #[doc(hidden)]
    #[error("log head decreased during import")]
    FallingHead,
}

/// Check existing import memory with the unlocked local vault key before contacting
/// a server. Read-only CLI commands never create writer.db as a side effect.
pub fn validate_existing_state(dir: &std::path::Path, vault: Id, key: &LocalKey) -> Result<()> {
    match dir.join("writer.db").symlink_metadata() {
        Ok(_) => drop(state::State::open(dir, vault, key)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

/// An unlocked session bound to the remote it authenticated. Retains no password or recovery key.
/// A retrying transport cannot sit underneath the commit-time source checks:
/// ```compile_fail,E0277
/// use ssync_net::{MemoryRemote, RetryRemote};
/// use ssync_writer::Writer;
/// let retrying = RetryRemote::new(MemoryRemote::new());
/// let _ = Writer::join(&retrying, "password");
/// ```
pub struct Writer<'a> {
    remote: &'a dyn Remote,
    commits: &'a dyn SingleAttemptRemote,
    stop: Option<&'a TransportInterrupt>,
    vault: Id,
    log_key: LogKey,
    /// `K_local`: keys `writer.db`, the import memory in the state directory.
    local_key: LocalKey,
}

impl<'a> Writer<'a> {
    /// Create-only, even when two clients race. Display `recovery.to_text()` once, then drop it.
    pub fn create(remote: &'a dyn WriterTransport, password: &str) -> Result<(Self, RecoveryKey)> {
        let requests = remote.requests();
        let stats = requests.stats()?;
        if stats.vault_initialized {
            return Err(Error::AlreadyInitialized);
        }
        if stats.log_head != 0 || stats.blob_count != 0 {
            return Err(Error::NotEmpty);
        }
        let (header, master, recovery) = VaultHeader::create(password)?;
        let bytes = header.to_json()?;
        if let Err(e) = requests.create_vault(&bytes) {
            match e {
                RemoteError::PreconditionFailed => return Err(Error::AlreadyInitialized),
                RemoteError::Unauthorized
                | RemoteError::TooLarge
                | RemoteError::NotFound
                | RemoteError::BadRequest(_)
                | RemoteError::HeadMismatch { .. }
                | RemoteError::RecordIdConflict
                | RemoteError::HashMismatch => return Err(e.into()),
                _ => (),
            }
            // An unusable reply (not just a dropped connection) is not a refusal.
            let readback = requests.get_vault().ok().flatten();
            if !readback.as_ref().is_some_and(|h| h.bytes == bytes) {
                let served = readback
                    .and_then(|h| VaultHeader::from_json(&h.bytes).ok())
                    .map(|h| *h.vault_id())
                    .filter(|id| id != header.vault_id());
                return Err(Error::UnconfirmedCreate {
                    vault: *header.vault_id(),
                    served,
                    key: recovery,
                    cause: e,
                });
            }
        }
        Ok((Self::unlocked(remote, &header, &master), recovery))
    }

    /// Authenticate an existing header. Failed unwrap is `Error::Format(WrongPassword)`.
    pub fn join(remote: &'a dyn WriterTransport, password: &str) -> Result<Self> {
        let wire = remote
            .requests()
            .get_vault()?
            .ok_or(Error::NotInitialized)?;
        let header = VaultHeader::from_json(&wire.bytes)?;
        let master = header.open_with_password(password)?;
        Ok(Self::unlocked(remote, &header, &master))
    }

    /// Bind an already-unlocked device to the remote without stretching its password again.
    pub fn join_with_master_key(
        remote: &'a dyn WriterTransport,
        master: &MasterKey,
        vault: &Id,
    ) -> Result<Self> {
        let wire = remote
            .requests()
            .get_vault()?
            .ok_or(Error::NotInitialized)?;
        let header = VaultHeader::from_json(&wire.bytes)?;
        header.verify_with_master_key(master, vault)?;
        Ok(Self::unlocked(remote, &header, master))
    }

    /// Authenticate with the separately stored recovery key, without changing the password.
    pub fn join_with_recovery_key(
        remote: &'a dyn WriterTransport,
        recovery: &RecoveryKey,
    ) -> Result<Self> {
        let wire = remote
            .requests()
            .get_vault()?
            .ok_or(Error::NotInitialized)?;
        let header = VaultHeader::from_json(&wire.bytes)?;
        let master = header.open_with_recovery_key(recovery)?;
        Ok(Self::unlocked(remote, &header, &master))
    }

    fn unlocked(remote: &'a dyn WriterTransport, header: &VaultHeader, master: &MasterKey) -> Self {
        Self {
            remote: remote.requests(),
            commits: remote.commits(),
            stop: remote.import_interrupt(),
            vault: *header.vault_id(),
            log_key: master.log_key(),
            local_key: master.local_key(),
        }
    }

    pub fn vault_id(&self) -> Id {
        self.vault
    }
}

fn check_interrupt(stop: Option<&TransportInterrupt>) -> Result<()> {
    if stop.is_some_and(TransportInterrupt::is_interrupted) {
        return Err(RemoteError::BadRequest("import interrupted".into()).into());
    }
    Ok(())
}

/// Replace only the exact header authenticated with `old`. A racing change returns
/// `Error::Remote(PreconditionFailed)` rather than silently undoing another client's update.
pub fn change_password(remote: &dyn Remote, old: &str, new: &str) -> Result<()> {
    replace_password(remote, |header| {
        Ok(header.change_password(old, new)?.to_json()?)
    })
    .map(drop)
}

/// Return the exact acknowledged bytes so the caller can update its local header without
/// depending on a second successful network round trip. Authenticate the If-Match target
/// against the local session too: the server might have changed since the last sync.
pub fn change_unlocked_password(
    remote: &dyn Remote,
    old: zeroize::Zeroizing<String>,
    new: zeroize::Zeroizing<String>,
    master: MasterKey,
    vault: &Id,
) -> Result<Vec<u8>> {
    // Consume the unlock inputs when the replacement is sealed, before waiting for
    // the conditional PUT or reconciling a lost reply.
    replace_password(remote, move |header| {
        header.verify_with_master_key(&master, vault)?;
        Ok(header.change_password(&old, &new)?.to_json()?)
    })
}

fn replace_password(
    remote: &dyn Remote,
    rewrap: impl FnOnce(&VaultHeader) -> Result<Vec<u8>>,
) -> Result<Vec<u8>> {
    let wire = remote.get_vault()?.ok_or(Error::NotInitialized)?;
    let header = VaultHeader::from_json(&wire.bytes)?;
    let bytes = rewrap(&header)?;
    if let Err(e) = remote.replace_vault(&bytes, &wire.etag) {
        // A truncated success can look like a protocol error. A retried If-Match can
        // look like a competing writer's 412. Only byte equality resolves either case.
        if !remote.get_vault()?.is_some_and(|h| h.bytes == bytes) {
            return Err(e.into());
        }
    }
    Ok(bytes)
}

/// Authenticate with `password`, mint a fresh recovery key, and replace the remote header.
pub fn rotate_recovery_key(remote: &dyn Remote, password: &str) -> Result<RecoveryKey> {
    replace_recovery(remote, |header| {
        let (next, key) = header.rotate_recovery_key(password)?;
        Ok((next.to_json()?, key))
    })
    .map(|(_, key)| key)
}

/// Rotate the recovery key on an already-unlocked session using the current password.
pub fn rotate_unlocked_recovery_key(
    remote: &dyn Remote,
    password: zeroize::Zeroizing<String>,
    master: MasterKey,
    vault: &Id,
) -> Result<(Vec<u8>, RecoveryKey)> {
    replace_recovery(remote, move |header| {
        header.verify_with_master_key(&master, vault)?;
        let (next, key) = header.rotate_recovery_key(&password)?;
        drop(password);
        Ok((next.to_json()?, key))
    })
}

/// Rotate the recovery key on an already-unlocked session using the current recovery key.
pub fn rotate_unlocked_recovery_key_with_recovery(
    remote: &dyn Remote,
    current_recovery: zeroize::Zeroizing<String>,
    master: MasterKey,
    vault: &Id,
) -> Result<(Vec<u8>, RecoveryKey)> {
    replace_recovery(remote, move |header| {
        header.verify_with_master_key(&master, vault)?;
        let parsed = RecoveryKey::parse(&current_recovery)?;
        drop(current_recovery);
        let (next, key) = header.rotate_recovery_key_with_recovery(&parsed)?;
        drop(parsed);
        Ok((next.to_json()?, key))
    })
}

fn replace_recovery(
    remote: &dyn Remote,
    rewrap: impl FnOnce(&VaultHeader) -> Result<(Vec<u8>, RecoveryKey)>,
) -> Result<(Vec<u8>, RecoveryKey)> {
    let wire = remote.get_vault()?.ok_or(Error::NotInitialized)?;
    let header = VaultHeader::from_json(&wire.bytes)?;
    let (bytes, key) = rewrap(&header)?;
    if let Err(e) = remote.replace_vault(&bytes, &wire.etag) {
        match e {
            RemoteError::PreconditionFailed
            | RemoteError::Unauthorized
            | RemoteError::Forbidden
            | RemoteError::TooLarge
            | RemoteError::NotFound
            | RemoteError::BadRequest(_)
            | RemoteError::HeadMismatch { .. }
            | RemoteError::RecordIdConflict
            | RemoteError::HashMismatch => return Err(e.into()),
            _ => (),
        }
        match remote.get_vault() {
            Ok(Some(h)) if h.bytes == bytes => (),
            Ok(_) => return Err(e.into()),
            Err(_) => {
                return Err(Error::UnconfirmedRecoveryRotate {
                    vault: *header.vault_id(),
                    key,
                    cause: e,
                });
            }
        }
    }
    Ok((bytes, key))
}
