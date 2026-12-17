//! Additional metadata for the Android viewer, alongside (not instead of) the core ABI.
#![forbid(unsafe_code)]
use rusqlite::OptionalExtension;
use ssync_ffi::{FileReader, ManagedVault, PasswordAuth, ServerInfo, SsyncError, Vault};
use ssync_format::MasterKey;
use std::{
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
};
use zeroize::Zeroizing;

uniffi::setup_scaffolding!();
ssync_ffi::uniffi_reexport_scaffolding!();
uniffi::use_remote_type!(ssync_ffi::SsyncError);
uniffi::use_remote_type!(ssync_ffi::ServerInfo);

/// Largest secret the transport carries: what `byte_len`/`read_word` and a JVM
/// `ByteArray` can address, so any input the former UniFFI string path
/// accepted still crosses.
const MAX_SECRET: usize = i32::MAX as usize;
/// Upfront reservation bound. A larger secret grows by zeroizing reallocation
/// as words actually arrive, so a claimed capacity cannot force a huge allocation.
const MAX_PREALLOC: usize = 65_536;

/// Scalar-word secret transport (parity with `ios/native`): tokens, passwords,
/// recovery keys and session keys cross the binding as `u64` words instead of
/// UniFFI string/byte buffers. Secret-input operations consume their handles,
/// including on error. Explicitly `wipe` exported handles after reading. These
/// APIs avoid UniFFI string/byte buffers for secrets; they do not erase copies
/// retained by the caller or OS.
#[derive(uniffi::Object)]
pub struct NativeSecret(Mutex<Option<Zeroizing<Vec<u8>>>>);

impl NativeSecret {
    fn from_bytes(bytes: Vec<u8>) -> Arc<Self> {
        Arc::new(Self(Mutex::new(Some(Zeroizing::new(bytes)))))
    }

    fn guard(&self) -> MutexGuard<'_, Option<Zeroizing<Vec<u8>>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn take_bytes(&self) -> Result<Zeroizing<Vec<u8>>, SsyncError> {
        self.guard().take().ok_or(SsyncError::Locked)
    }

    fn take_utf8(&self) -> Result<Zeroizing<String>, SsyncError> {
        let mut bytes = self.take_bytes()?;
        String::from_utf8(std::mem::take(&mut *bytes))
            .map(Zeroizing::new)
            .map_err(|e| {
                drop(Zeroizing::new(e.into_bytes()));
                SsyncError::InvalidArgument("expected UTF-8".into())
            })
    }
}

#[uniffi::export]
impl NativeSecret {
    #[uniffi::constructor]
    pub fn with_capacity(capacity: u32) -> Result<Arc<Self>, SsyncError> {
        if capacity as usize > MAX_SECRET {
            return Err(SsyncError::InvalidArgument("secret too large".into()));
        }
        Ok(Self::from_bytes(Vec::with_capacity(
            (capacity as usize).min(MAX_PREALLOC),
        )))
    }

    pub fn push_word(&self, word: u64, byte_count: u8) -> Result<(), SsyncError> {
        let mut guard = self.guard();
        let bytes = guard.as_mut().ok_or(SsyncError::Locked)?;
        let needed = bytes.len() + byte_count as usize;
        if !(1..=8).contains(&byte_count) || needed > MAX_SECRET {
            return Err(SsyncError::InvalidArgument("invalid secret append".into()));
        }
        if needed > bytes.capacity() {
            // Vec reallocation would free an unwiped copy of the old allocation.
            let capacity = needed
                .max(bytes.capacity().saturating_mul(2))
                .min(MAX_SECRET);
            let mut next = Zeroizing::new(Vec::with_capacity(capacity));
            next.extend_from_slice(bytes);
            *bytes = next;
        }
        bytes.extend_from_slice(&word.to_le_bytes()[..byte_count as usize]);
        Ok(())
    }

    pub fn byte_len(&self) -> Result<u32, SsyncError> {
        Ok(self.guard().as_ref().ok_or(SsyncError::Locked)?.len() as u32)
    }

    pub fn read_word(&self, offset: u32) -> Result<u64, SsyncError> {
        let guard = self.guard();
        let bytes = guard.as_ref().ok_or(SsyncError::Locked)?;
        let offset = offset as usize;
        if offset >= bytes.len() {
            return Err(SsyncError::InvalidArgument("invalid secret offset".into()));
        }
        Ok(bytes[offset..]
            .iter()
            .take(8)
            .enumerate()
            .fold(0, |word, (i, &b)| word | (u64::from(b) << (8 * i))))
    }

    pub fn wipe(&self) {
        *self.guard() = None;
    }
}

// Consume both handles even if one fails validation. Move the allocation into
// the core's owned String parameter only once all inputs have been validated.
fn take_pair(a: &NativeSecret, b: &NativeSecret) -> Result<(String, String), SsyncError> {
    let a = a.take_utf8();
    let b = b.take_utf8();
    let (mut a, mut b) = (a?, b?);
    Ok((std::mem::take(&mut *a), std::mem::take(&mut *b)))
}

#[uniffi::export]
pub fn export_session_key_secret(vault: Arc<Vault>) -> Result<Arc<NativeSecret>, SsyncError> {
    Ok(NativeSecret::from_bytes(vault.export_session_key()?))
}

#[uniffi::export]
pub fn unlock_with_session_key_words(
    vault: Arc<Vault>,
    w0: u64,
    w1: u64,
    w2: u64,
    w3: u64,
) -> Result<(), SsyncError> {
    let mut buf = Vec::with_capacity(32);
    for word in [w0, w1, w2, w3] {
        buf.extend_from_slice(&word.to_le_bytes());
    }
    vault.unlock_with_session_key(buf)
}

/// Any-length session key: the core checks the length after its own
/// `NotConfigured`/`Locked` precedence, as the former byte-buffer path did.
#[uniffi::export]
pub fn unlock_with_session_key_secret(
    vault: Arc<Vault>,
    key: Arc<NativeSecret>,
) -> Result<(), SsyncError> {
    vault.unlock_with_session_key(std::mem::take(&mut *key.take_bytes()?))
}

#[uniffi::export]
pub fn unlock_with_password_secret(
    vault: Arc<Vault>,
    password: Arc<NativeSecret>,
) -> Result<(), SsyncError> {
    vault.unlock_with_password(std::mem::take(&mut *password.take_utf8()?))
}

#[uniffi::export]
pub fn unlock_with_recovery_key_secret(
    vault: Arc<Vault>,
    recovery_key: Arc<NativeSecret>,
) -> Result<(), SsyncError> {
    vault.unlock_with_recovery_key(std::mem::take(&mut *recovery_key.take_utf8()?))
}

#[uniffi::export]
pub fn create_vault_secret(
    vault: Arc<Vault>,
    url: String,
    token: Arc<NativeSecret>,
    device_name: String,
    password: Arc<NativeSecret>,
) -> Result<Arc<NativeSecret>, SsyncError> {
    let (token, password) = take_pair(&token, &password)?;
    Ok(NativeSecret::from_bytes(
        vault
            .create_vault(url, token, device_name, password)?
            .into_bytes(),
    ))
}

#[uniffi::export]
pub fn change_password_with_password_secret(
    vault: Arc<Vault>,
    old_password: Arc<NativeSecret>,
    new_password: Arc<NativeSecret>,
) -> Result<(), SsyncError> {
    let (old, new) = take_pair(&old_password, &new_password)?;
    vault.change_password(PasswordAuth::CurrentPassword { old }, new)
}

#[uniffi::export]
pub fn change_password_with_recovery_secret(
    vault: Arc<Vault>,
    recovery_key: Arc<NativeSecret>,
    new_password: Arc<NativeSecret>,
) -> Result<(), SsyncError> {
    let (key, new) = take_pair(&recovery_key, &new_password)?;
    vault.change_password(PasswordAuth::RecoveryKey { key }, new)
}

#[uniffi::export]
pub fn rotate_recovery_key_with_password_secret(
    vault: Arc<Vault>,
    password: Arc<NativeSecret>,
) -> Result<Arc<NativeSecret>, SsyncError> {
    let old = std::mem::take(&mut *password.take_utf8()?);
    let mut key = Zeroizing::new(vault.rotate_recovery_key(PasswordAuth::CurrentPassword { old })?);
    Ok(NativeSecret::from_bytes(std::mem::take(&mut *key).into_bytes()))
}

#[uniffi::export]
pub fn rotate_recovery_key_with_recovery_secret(
    vault: Arc<Vault>,
    recovery_key: Arc<NativeSecret>,
) -> Result<Arc<NativeSecret>, SsyncError> {
    let old = std::mem::take(&mut *recovery_key.take_utf8()?);
    let mut key =
        Zeroizing::new(vault.rotate_recovery_key(PasswordAuth::RecoveryKey { key: old })?);
    Ok(NativeSecret::from_bytes(std::mem::take(&mut *key).into_bytes()))
}

#[uniffi::export]
pub fn probe_server_secret(
    vault: Arc<Vault>,
    url: String,
    token: Arc<NativeSecret>,
) -> Result<ServerInfo, SsyncError> {
    vault.probe_server(url, std::mem::take(&mut *token.take_utf8()?))
}

#[uniffi::export]
pub fn configure_secret(
    vault: Arc<Vault>,
    url: String,
    token: Arc<NativeSecret>,
    device_name: String,
) -> Result<(), SsyncError> {
    vault.configure(url, std::mem::take(&mut *token.take_utf8()?), device_name)
}

#[derive(uniffi::Record)]
pub struct Snapshot {
    reader: Arc<FileReader>,
    sequence: u64,
}

#[uniffi::export]
fn open_snapshot(vault: Arc<Vault>, data_dir: String, id: String) -> Result<Snapshot, SsyncError> {
    let key = Zeroizing::new(vault.export_session_key()?);
    let mk = MasterKey::from_bytes(
        key.as_slice()
            .try_into()
            .map_err(|_| SsyncError::Corrupt("session key length".into()))?,
    );
    let db = ssync_core::open_store_read_only(Path::new(&data_dir), &mk.local_key())
        .map_err(|e| store_error(e, "could not open vault store"))?;
    let mut node = [0; 16];
    hex::decode_to_slice(&id, &mut node)
        .map_err(|_| SsyncError::InvalidArgument("node id".into()))?;
    // Separate statement snapshots: every later write to this node strictly advances seq.
    let sequence = || -> Result<Option<u64>, SsyncError> {
        db.query_row(
            "SELECT seq FROM nodes WHERE id=? AND visible=1",
            [node],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| store_error(e.into(), "could not read file snapshot"))
    };
    let before = sequence()?;
    // open_file decides validity, including the virtual root (which has no row)
    // and noncanonical ids. Absence before a successful open means an insertion raced us.
    let reader = vault.open_file(id)?;
    let Some(before) = before else {
        return Err(SsyncError::Cancelled);
    };
    if sequence()? != Some(before) {
        return Err(SsyncError::Cancelled);
    }
    Ok(Snapshot {
        reader,
        sequence: before,
    })
}

/// Open the managed store surface (wire contract §11) beside an unlocked sync vault.
///
/// A managed session needs the endpoint and the bearer token, and both belong to the
/// unlocked core: they live only in `config` inside the encrypted store. Reading them here
/// — with the session's own local key, exactly as `open_snapshot` reads the index — keeps
/// the token inside Rust; the app receives the managed handle and never the credential.
/// `journal_dir` holds that token's encrypted pending journal, so one vault's journal is
/// never inherited by another, and a token change opens a fresh one.
#[uniffi::export]
fn open_managed(
    vault: Arc<Vault>,
    data_dir: String,
    journal_dir: String,
) -> Result<Arc<ManagedVault>, SsyncError> {
    let key = Zeroizing::new(vault.export_session_key()?);
    let mk = MasterKey::from_bytes(
        key.as_slice()
            .try_into()
            .map_err(|_| SsyncError::Corrupt("session key length".into()))?,
    );
    let db = ssync_core::open_store_read_only(Path::new(&data_dir), &mk.local_key())
        .map_err(|e| store_error(e, "could not open vault store"))?;
    // An unlocked store always carries its endpoint: a missing row is a store that is not
    // configured, while any other failure is a store problem and must not read as one.
    let (url, token): (String, Zeroizing<String>) = db
        .query_row("SELECT url,token FROM config", [], |r| {
            Ok((r.get(0)?, Zeroizing::new(r.get(1)?)))
        })
        .map_err(managed_endpoint_error)?;
    ManagedVault::open(journal_dir, url, token.as_str().to_owned())
        .map_err(|e| store_error(e, "could not open managed session"))
}

fn managed_endpoint_error(error: rusqlite::Error) -> SsyncError {
    match error {
        rusqlite::Error::QueryReturnedNoRows => SsyncError::NotConfigured,
        _ => SsyncError::Corrupt("managed endpoint unavailable".into()),
    }
}

fn store_error(error: SsyncError, message: &str) -> SsyncError {
    match error {
        SsyncError::Io(_) => SsyncError::Io(message.into()),
        SsyncError::Corrupt(_) => SsyncError::Corrupt(message.into()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret(bytes: &[u8]) -> Arc<NativeSecret> {
        let handle = NativeSecret::with_capacity(0).unwrap();
        for chunk in bytes.chunks(8) {
            let mut word = [0; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            handle
                .push_word(u64::from_le_bytes(word), chunk.len() as u8)
                .unwrap();
        }
        handle
    }

    fn wiped(handle: &NativeSecret) {
        assert!(matches!(handle.byte_len(), Err(SsyncError::Locked)));
        assert!(matches!(handle.read_word(0), Err(SsyncError::Locked)));
        assert!(matches!(handle.push_word(0, 1), Err(SsyncError::Locked)));
    }

    #[test]
    fn scalar_transport() {
        for len in [0, 1, 7, 8, 9, 32, 43] {
            let bytes: Vec<_> = (0..len).map(|i| 0xff - i).collect();
            let handle = secret(&bytes);
            assert_eq!(handle.byte_len().unwrap(), u32::from(len));
            for offset in 0..len {
                let chunk = &bytes[offset as usize..bytes.len().min(offset as usize + 8)];
                let mut expected = [0; 8];
                expected[..chunk.len()].copy_from_slice(chunk);
                assert_eq!(
                    handle.read_word(offset.into()).unwrap().to_le_bytes(),
                    expected
                );
            }
            assert!(matches!(
                handle.read_word(len.into()),
                Err(SsyncError::InvalidArgument(_))
            ));
            handle.wipe();
            wiped(&handle);
        }
        assert!(NativeSecret::with_capacity(MAX_SECRET as u32 + 1).is_err());
        let handle = NativeSecret::with_capacity(MAX_SECRET as u32).unwrap();
        assert!(handle.guard().as_ref().unwrap().capacity() <= MAX_PREALLOC);
        for count in [0, 9, 255] {
            assert!(matches!(
                handle.push_word(0, count),
                Err(SsyncError::InvalidArgument(_))
            ));
        }
        for _ in 0..MAX_PREALLOC / 8 + 1 {
            handle.push_word(u64::MAX, 8).unwrap();
        }
        handle.push_word(0, 1).unwrap();
        assert_eq!(handle.byte_len().unwrap() as usize, MAX_PREALLOC + 9);
        assert_eq!(handle.read_word(MAX_PREALLOC as u32).unwrap(), u64::MAX);
        let invalid = secret(&[0xff]);
        let other = secret(b"other");
        assert!(matches!(
            take_pair(&invalid, &other),
            Err(SsyncError::InvalidArgument(_))
        ));
        wiped(&invalid);
        wiped(&other);
    }

    #[test]
    fn sqlite_diagnostics_do_not_cross_the_binding() {
        let err = rusqlite::Error::InvalidColumnName("fixture-private-diagnostic".into());
        assert!(
            matches!(managed_endpoint_error(err), SsyncError::Corrupt(msg) if msg == "managed endpoint unavailable")
        );
        assert!(matches!(
            managed_endpoint_error(rusqlite::Error::QueryReturnedNoRows),
            SsyncError::NotConfigured
        ));
        assert!(
            matches!(store_error(SsyncError::Io("fixture-private-diagnostic".into()), "store unavailable"), SsyncError::Io(msg) if msg == "store unavailable")
        );
    }
}
