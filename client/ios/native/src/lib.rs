//! Additional metadata for the iOS viewer, alongside (not instead of) the core ABI.
#![forbid(unsafe_code)]
use rustix::fs::{AtFlags, FileType, Mode, OFlags, statat, unlinkat};
use rustix::io::Errno;
use ssync_ffi::{
    ByteSource, CancelToken, ConflictPolicy, FileReader, ManagedVault, NodeKind, PasswordAuth,
    ServerInfo, SsyncError, TransferProgress, UploadRequest, UploadResult, Vault,
};
use ssync_format::MasterKey;
use std::fs::{self, File};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use zeroize::Zeroizing;

uniffi::setup_scaffolding!();
ssync_ffi::uniffi_reexport_scaffolding!();
uniffi::use_remote_type!(ssync_ffi::SsyncError);
uniffi::use_remote_type!(ssync_ffi::ServerInfo);
uniffi::use_remote_type!(ssync_ffi::UploadRequest);
uniffi::use_remote_type!(ssync_ffi::UploadResult);

const MAX_SECRET: usize = 65_536;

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
        Ok(Self::from_bytes(Vec::with_capacity(capacity as usize)))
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
            let capacity = needed.max(bytes.capacity() * 2).min(MAX_SECRET);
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

#[uniffi::export]
pub fn blake3_digest(data: Vec<u8>) -> Vec<u8> {
    blake3::hash(&data).as_bytes().to_vec()
}

fn directory_changed() -> SsyncError {
    SsyncError::Io("vault directory identity changed".into())
}

fn verify_directory(path: &str, identity: (u64, u64)) -> Result<(), SsyncError> {
    // Reject dot components before Path normalizes them (including a trailing `/.`).
    if !path.starts_with('/')
        || path.ends_with('/')
        || path.split('/').any(|p| matches!(p, "." | ".."))
    {
        return Err(directory_changed());
    }
    let path = Path::new(path);
    for entry in path.ancestors() {
        let m = fs::symlink_metadata(entry).map_err(|_| directory_changed())?;
        if entry == path && (m.dev(), m.ino()) != identity {
            return Err(directory_changed());
        }
        if !m.is_dir() {
            // The only symlink ancestors accepted by Swift's AnchoredDirectory.
            #[cfg(target_vendor = "apple")]
            if entry != path
                && m.is_symlink()
                && (entry == Path::new("/var") || entry == Path::new("/tmp"))
            {
                let relative = Path::new("private").join(entry.file_name().unwrap());
                let absolute = Path::new("/").join(&relative);
                if fs::read_link(entry).is_ok_and(|p| {
                    p.as_os_str() == relative.as_os_str() || p.as_os_str() == absolute.as_os_str()
                }) && fs::symlink_metadata("/private").is_ok_and(|m| m.is_dir())
                    && fs::symlink_metadata(absolute).is_ok_and(|m| m.is_dir())
                {
                    continue;
                }
            }
            return Err(directory_changed());
        }
    }
    Ok(())
}

struct AnchoredDirectory {
    path: String,
    identity: (u64, u64),
    handle: File,
}

impl AnchoredDirectory {
    fn open(path: String, identity: (u64, u64)) -> Result<Self, SsyncError> {
        verify_directory(&path, identity)?;
        let handle = rustix::fs::open(
            path.as_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| directory_changed())?;
        Ok(Self {
            path,
            identity,
            handle: File::from(handle),
        })
    }

    fn verify(&self) -> Result<(), SsyncError> {
        let m = self.handle.metadata().map_err(|_| directory_changed())?;
        if !m.is_dir() || (m.dev(), m.ino()) != self.identity {
            return Err(directory_changed());
        }
        verify_directory(&self.path, self.identity)
    }
}

#[uniffi::export]
pub fn open_vault_anchored(
    data_dir: String,
    data_dev: u64,
    data_ino: u64,
    cache_dir: String,
    cache_dev: u64,
    cache_ino: u64,
) -> Result<Arc<Vault>, SsyncError> {
    let data = AnchoredDirectory::open(data_dir, (data_dev, data_ino))?;
    let cache = AnchoredDirectory::open(cache_dir, (cache_dev, cache_ino))?;
    data.verify()?;
    cache.verify()?;
    let result = Vault::open(data.path.clone(), cache.path.clone());
    data.verify()?;
    cache.verify()?;
    result
}

// Only the fixed journal names owned by ManagedVault; remove the main file last.
const PENDING_FILES: [&str; 4] = [
    "pending.db-wal",
    "pending.db-shm",
    "pending.db-journal",
    "pending.db",
];

fn pending_file_exists(journal: &AnchoredDirectory, name: &str) -> Result<bool, SsyncError> {
    match statat(&journal.handle, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => Ok(true),
        Err(Errno::NOENT) => Ok(false),
        _ => Err(SsyncError::Io("invalid managed journal file".into())),
    }
}

// SQLite errors can contain SQL text; do not forward database diagnostics to Swift.
fn managed_db_error(error: SsyncError, context: &str) -> SsyncError {
    match error {
        SsyncError::Io(_) => SsyncError::Io(context.into()),
        SsyncError::Corrupt(_) => SsyncError::Corrupt(context.into()),
        error => error,
    }
}

fn managed_credentials(
    vault: &Vault,
    data_dir: &Path,
) -> Result<(Zeroizing<String>, Zeroizing<String>), SsyncError> {
    let key = Zeroizing::new(vault.export_session_key()?);
    let master = MasterKey::from_bytes(
        key.as_slice()
            .try_into()
            .map_err(|_| SsyncError::Corrupt("session key length".into()))?,
    );
    drop(key);
    let local_key = master.local_key();
    drop(master);
    // The core checks that store.db exists and is a regular, authenticated file.
    let db = ssync_core::open_store_read_only(data_dir, &local_key)
        .map_err(|e| managed_db_error(e, "could not open vault store"))?;
    drop(local_key);
    let credentials = db.query_row(
        "SELECT url, token FROM config WHERE singleton = 1",
        [],
        |row| Ok((Zeroizing::new(row.get(0)?), Zeroizing::new(row.get(1)?))),
    );
    drop(db);
    credentials.map_err(|e| match e {
        rusqlite::Error::QueryReturnedNoRows => SsyncError::NotConfigured,
        _ => SsyncError::Corrupt("managed endpoint unavailable".into()),
    })
}

/// Open a managed journal beside an unlocked vault without passing credentials to Swift.
#[uniffi::export]
pub fn open_managed(
    vault: Arc<Vault>,
    data_dir: String,
    data_dev: u64,
    data_ino: u64,
    journal_dir: String,
    journal_dev: u64,
    journal_ino: u64,
) -> Result<Arc<ManagedVault>, SsyncError> {
    let data = AnchoredDirectory::open(data_dir, (data_dev, data_ino))?;
    let journal = AnchoredDirectory::open(journal_dir, (journal_dev, journal_ino))?;
    open_managed_with(&vault, &data, &journal, ManagedVault::open)
}

fn open_managed_with(
    vault: &Vault,
    data: &AnchoredDirectory,
    journal: &AnchoredDirectory,
    open: impl FnOnce(String, String, String) -> Result<Arc<ManagedVault>, SsyncError>,
) -> Result<Arc<ManagedVault>, SsyncError> {
    let verify = || {
        data.verify()?;
        journal.verify()
    };
    verify()?;
    let (mut url, mut token) = managed_credentials(vault, Path::new(&data.path))?;
    let mut fresh = true;
    for name in PENDING_FILES {
        fresh &= !pending_file_exists(journal, name)?;
    }
    verify()?;
    // Move the strings into the core without cloning; it takes over wiping the token.
    let result = open(
        journal.path.clone(),
        std::mem::take(&mut *url),
        std::mem::take(&mut *token),
    );
    if let Err(error) = verify() {
        drop(result);
        // Never delete existing retry state or follow the possibly replaced directory path.
        if fresh {
            for name in PENDING_FILES {
                if matches!(pending_file_exists(journal, name), Ok(true)) {
                    let _ = unlinkat(&journal.handle, name, AtFlags::empty());
                }
            }
        }
        return Err(error);
    }
    result.map_err(|e| managed_db_error(e, "could not open managed journal"))
}

#[uniffi::export]
pub fn upload_stream_verified(
    vault: Arc<Vault>,
    req: UploadRequest,
    expected_overwrite_node_id: Option<String>,
    expected_overwrite_seq: Option<u64>,
    source: Arc<dyn ByteSource>,
    progress: Arc<dyn TransferProgress>,
    cancel: Arc<CancelToken>,
) -> Result<UploadResult, SsyncError> {
    if req.conflict_policy == ConflictPolicy::Overwrite
        && let Some(expected_id) = expected_overwrite_node_id
    {
        let expected_seq = expected_overwrite_seq
            .ok_or_else(|| SsyncError::InvalidArgument("missing overwrite sequence".into()))?;
        if cancel.is_cancelled() {
            return Err(SsyncError::Cancelled);
        }
        vault.sync_now()?;
        if cancel.is_cancelled() {
            return Err(SsyncError::Cancelled);
        }
        let matches = vault.lookup_exact_children(req.parent_id.clone(), req.name.clone())?;
        if !matches!(matches.as_slice(), [node] if node.id == expected_id && node.kind == NodeKind::File)
        {
            return Err(SsyncError::Conflict("overwrite target changed".into()));
        }
        if vault.node_source(expected_id)?.seq != expected_seq {
            return Err(SsyncError::Conflict("overwrite version changed".into()));
        }
    }
    vault.upload_stream(req, source, progress, cancel)
}

#[derive(uniffi::Record)]
pub struct Snapshot {
    reader: Arc<FileReader>,
    sequence: u64,
}

#[uniffi::export]
pub fn open_snapshot(vault: Arc<Vault>, id: String) -> Result<Snapshot, SsyncError> {
    open_snapshot_with(&vault, id, Vault::open_file)
}

fn open_snapshot_with(
    vault: &Vault,
    id: String,
    open: impl FnOnce(&Vault, String) -> Result<Arc<FileReader>, SsyncError>,
) -> Result<Snapshot, SsyncError> {
    let before = match vault.node_source(id.clone()) {
        Ok(source) => Some(source.seq),
        Err(SsyncError::NotFound) => None,
        Err(error) => return Err(error),
    };
    let reader = match open(vault, id.clone()) {
        Err(SsyncError::NotFound) if before.is_some() => return Err(SsyncError::Cancelled),
        result => result?,
    };
    // Sequence numbers strictly advance on mutation. A successful open after
    // absence, or a missing/changed source after open, cannot certify the reader.
    let sequence = before.ok_or(SsyncError::Cancelled)?;
    match vault.node_source(id) {
        Ok(source) if source.seq == sequence => Ok(Snapshot { reader, sequence }),
        Ok(_) | Err(SsyncError::NotFound) => Err(SsyncError::Cancelled),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ssync_ffi::Node;
    use ssync_testserver::{TEST_TOKEN, TestServer};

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
        for count in [0, 9, 255] {
            assert!(matches!(
                handle.push_word(0, count),
                Err(SsyncError::InvalidArgument(_))
            ));
        }
        for _ in 0..MAX_SECRET / 8 {
            handle.push_word(0, 8).unwrap();
        }
        assert!(matches!(
            handle.push_word(0, 1),
            Err(SsyncError::InvalidArgument(_))
        ));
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
    fn secret_vault_flow() {
        let tmp = tempfile::tempdir().unwrap();
        let server = TestServer::start().unwrap();
        let open = |name: &str| {
            Vault::open(
                tmp.path().join(name).display().to_string(),
                tmp.path()
                    .join(format!("{name}-cache"))
                    .display()
                    .to_string(),
            )
            .unwrap()
        };
        let vault = open("data");
        let token = || secret(TEST_TOKEN.as_bytes());
        let t = token();
        assert!(
            !probe_server_secret(vault.clone(), server.url().into(), t.clone())
                .unwrap()
                .vault_initialized
        );
        wiped(&t);
        let (t, p) = (token(), secret(b"initial"));
        let recovery = create_vault_secret(
            vault.clone(),
            server.url().into(),
            t.clone(),
            "ios".into(),
            p.clone(),
        )
        .unwrap();
        wiped(&t);
        wiped(&p);
        let copy_secret = |src: &NativeSecret| {
            let len = src.byte_len().unwrap();
            let handle = NativeSecret::with_capacity(len).unwrap();
            for i in (0..len).step_by(8) {
                handle
                    .push_word(src.read_word(i).unwrap(), (len - i).min(8) as u8)
                    .unwrap();
            }
            handle
        };
        let key = export_session_key_secret(vault.clone()).unwrap();
        assert_eq!(key.byte_len().unwrap(), 32);
        vault.lock().unwrap();
        let [a, b, c, d] = [0, 8, 16, 24].map(|i| key.read_word(i).unwrap());
        key.wipe();
        wiped(&key);
        unlock_with_session_key_words(vault.clone(), a, b, c, d).unwrap();
        vault.lock().unwrap();
        let p = secret(b"wrong");
        assert!(unlock_with_password_secret(vault.clone(), p.clone()).is_err());
        wiped(&p);
        let p = secret(b"initial");
        unlock_with_password_secret(vault.clone(), p.clone()).unwrap();
        wiped(&p);
        let (old, new) = (secret(b"initial"), secret(b"second"));
        change_password_with_password_secret(vault.clone(), old.clone(), new.clone()).unwrap();
        wiped(&old);
        wiped(&new);
        let (r, new) = (copy_secret(&recovery), secret(b"final"));
        change_password_with_recovery_secret(vault.clone(), r.clone(), new.clone()).unwrap();
        wiped(&r);
        wiped(&new);
        let p_rot = secret(b"final");
        let rk2 = rotate_recovery_key_with_password_secret(vault.clone(), p_rot.clone()).unwrap();
        wiped(&p_rot);
        let rk2_copy = copy_secret(&rk2);
        let rk3 =
            rotate_recovery_key_with_recovery_secret(vault.clone(), rk2_copy.clone()).unwrap();
        wiped(&rk2_copy);
        vault.lock().unwrap();
        assert!(unlock_with_recovery_key_secret(vault.clone(), recovery.clone()).is_err());
        wiped(&recovery);
        assert!(unlock_with_recovery_key_secret(vault.clone(), rk2.clone()).is_err());
        wiped(&rk2);
        unlock_with_recovery_key_secret(vault, rk3.clone()).unwrap();
        wiped(&rk3);
        let peer = open("peer");
        let t = token();
        configure_secret(peer.clone(), server.url().into(), t.clone(), "peer".into()).unwrap();
        wiped(&t);
        let p = secret(b"final");
        unlock_with_password_secret(peer, p.clone()).unwrap();
        wiped(&p);
    }

    #[test]
    fn anchored_roots() {
        use std::fs;
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let cache = tmp.path().join("cache");
        fs::create_dir(&data).unwrap();
        fs::create_dir(&cache).unwrap();
        let d = fs::metadata(&data).unwrap();
        let c = fs::metadata(&cache).unwrap();
        let open = || {
            open_vault_anchored(
                data.display().to_string(),
                d.dev(),
                d.ino(),
                cache.display().to_string(),
                c.dev(),
                c.ino(),
            )
        };
        drop(open().unwrap());
        let saved = tmp.path().join("saved");
        for path in [&data, &cache] {
            fs::rename(path, &saved).unwrap();
            assert!(matches!(open(), Err(SsyncError::Io(_))));
            assert!(!path.exists());
            std::os::unix::fs::symlink(&saved, path).unwrap();
            assert!(matches!(open(), Err(SsyncError::Io(_))));
            fs::remove_file(path).unwrap();
            fs::create_dir(path).unwrap();
            assert!(matches!(open(), Err(SsyncError::Io(_))));
            fs::remove_dir(path).unwrap();
            fs::rename(&saved, path).unwrap();
        }
    }

    #[test]
    fn anchored_roots_reject_symlink_ancestor_before_open() {
        let tmp = tempfile::tempdir().unwrap();
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(tmp.path(), &alias).unwrap();
        let data = tmp.path().join("data");
        let cache = tmp.path().join("cache");
        fs::create_dir(&data).unwrap();
        fs::create_dir(&cache).unwrap();
        let d = fs::metadata(&data).unwrap();
        let c = fs::metadata(&cache).unwrap();
        for (dp, cp) in [
            (alias.join("data"), cache.clone()),
            (data.clone(), alias.join("cache")),
        ] {
            assert!(matches!(
                open_vault_anchored(
                    dp.display().to_string(),
                    d.dev(),
                    d.ino(),
                    cp.display().to_string(),
                    c.dev(),
                    c.ino()
                ),
                Err(SsyncError::Io(_))
            ));
            for path in [&data, &cache] {
                assert!(fs::read_dir(path).unwrap().next().is_none());
            }
        }
    }

    #[test]
    fn digest_matches_core() {
        let data = b"ios node source";
        assert_eq!(blake3_digest(data.to_vec()), blake3::hash(data).as_bytes());
    }

    const ROOT: &str = "00000000000000000000000000000000";
    struct Bytes(&'static [u8]);
    impl ByteSource for Bytes {
        fn len(&self) -> Result<u64, SsyncError> {
            Ok(self.0.len() as u64)
        }
        fn read(&self, offset: u64, len: u32) -> Result<Vec<u8>, SsyncError> {
            Ok(self
                .0
                .iter()
                .skip(offset as usize)
                .take(len as usize)
                .copied()
                .collect())
        }
    }
    impl TransferProgress for Bytes {
        fn on_progress(&self, _: u64, _: u64) {}
    }
    fn request(bytes: &[u8]) -> UploadRequest {
        UploadRequest {
            parent_id: ROOT.into(),
            name: "example".into(),
            mime: "text/plain".into(),
            size: bytes.len() as u64,
            mtime_ms: 0,
            taken_at_ms: 0,
            width: 0,
            height: 0,
            duration_ms: 0,
            thumb: None,
            conflict_policy: ConflictPolicy::Overwrite,
        }
    }

    fn upload(vault: &Vault, bytes: &'static [u8]) -> Node {
        let source = Arc::new(Bytes(bytes));
        vault
            .upload_stream(request(bytes), source.clone(), source, CancelToken::new())
            .unwrap()
            .node
    }

    struct Fixture {
        vault: Arc<Vault>,
        server: TestServer,
        tmp: tempfile::TempDir,
    }
    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let server = TestServer::start().unwrap();
            let vault = Vault::open(
                tmp.path().join("data").display().to_string(),
                tmp.path().join("cache").display().to_string(),
            )
            .unwrap();
            vault
                .create_vault(
                    server.url().into(),
                    TEST_TOKEN.into(),
                    "ios".into(),
                    "password".into(),
                )
                .unwrap();
            Self { vault, server, tmp }
        }
    }

    fn managed_fixture() -> (Fixture, AnchoredDirectory, AnchoredDirectory) {
        let fixture = Fixture::new();
        fixture.server.store().set_managed_enabled(true);
        let data = fixture.tmp.path().join("data");
        let journal = data.join("managed");
        fs::create_dir(&journal).unwrap();
        let [data, journal] = [data, journal].map(|path| {
            let m = fs::metadata(&path).unwrap();
            AnchoredDirectory::open(
                path.into_os_string().into_string().unwrap(),
                (m.dev(), m.ino()),
            )
            .unwrap()
        });
        (fixture, data, journal)
    }

    fn open_test_managed(
        vault: &Arc<Vault>,
        (data, (data_dev, data_ino)): (&str, (u64, u64)),
        (journal, (journal_dev, journal_ino)): (&str, (u64, u64)),
    ) -> Result<Arc<ManagedVault>, SsyncError> {
        open_managed(
            vault.clone(),
            data.into(),
            data_dev,
            data_ino,
            journal.into(),
            journal_dev,
            journal_ino,
        )
    }

    #[test]
    fn anchored_managed_preview_uses_encrypted_journal() {
        let (fixture, data, journal) = managed_fixture();
        let managed = open_test_managed(
            &fixture.vault,
            (&data.path, data.identity),
            (&journal.path, journal.identity),
        )
        .expect("managed open should succeed");
        assert!(matches!(
            managed.preview(),
            Ok(ssync_ffi::ManagedPreview::Done(_))
        ));

        let pending = Path::new(&journal.path).join("pending.db");
        let unkeyed = rusqlite::Connection::open_with_flags(
            &pending,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let schema = unkeyed.query_row("SELECT count(*) FROM sqlite_schema", [], |r| {
            r.get::<_, i64>(0)
        });
        assert!(
            matches!(schema, Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::NotADatabase))
        );
        drop(unkeyed);

        let key = Zeroizing::new(fixture.vault.export_session_key().unwrap());
        let hex_key = Zeroizing::new(hex::encode(key.as_slice()));
        for entry in fs::read_dir(&journal.path).unwrap() {
            let bytes = fs::read(entry.unwrap().path()).unwrap();
            for sensitive in [
                fixture.server.url().as_bytes(),
                TEST_TOKEN.as_bytes(),
                key.as_slice(),
                hex_key.as_bytes(),
            ] {
                assert!(!bytes.windows(sensitive.len()).any(|w| w == sensitive));
            }
        }
    }

    #[test]
    fn anchored_managed_rejects_wrong_identity_and_symlinks() {
        let (fixture, data, journal) = managed_fixture();
        let data_link = fixture.tmp.path().join("data-link");
        let journal_link = fixture.tmp.path().join("journal-link");
        std::os::unix::fs::symlink(&data.path, &data_link).unwrap();
        std::os::unix::fs::symlink(&journal.path, &journal_link).unwrap();
        let journal_via_link = data_link.join("managed");
        let (data_dev, data_ino) = data.identity;
        let (journal_dev, journal_ino) = journal.identity;
        let d = (data.path.as_str(), data.identity);
        let j = (journal.path.as_str(), journal.identity);
        for (data_arg, journal_arg) in [
            ((d.0, (data_dev ^ 1, data_ino)), j),
            ((d.0, (data_dev, data_ino ^ 1)), j),
            (d, (j.0, (journal_dev ^ 1, journal_ino))),
            (d, (j.0, (journal_dev, journal_ino ^ 1))),
            ((data_link.to_str().unwrap(), d.1), j),
            (d, (journal_link.to_str().unwrap(), j.1)),
            (d, (journal_via_link.to_str().unwrap(), j.1)),
        ] {
            assert!(matches!(
                open_test_managed(&fixture.vault, data_arg, journal_arg),
                Err(SsyncError::Io(_))
            ));
        }
        assert!(fs::read_dir(&journal.path).unwrap().next().is_none());
    }

    #[test]
    fn anchored_managed_locked_leaves_no_journal() {
        let (fixture, data, journal) = managed_fixture();
        fixture.vault.lock().unwrap();
        assert!(matches!(
            open_test_managed(
                &fixture.vault,
                (&data.path, data.identity),
                (&journal.path, journal.identity),
            ),
            Err(SsyncError::Locked)
        ));
        assert!(fs::read_dir(&journal.path).unwrap().next().is_none());
    }

    #[test]
    fn anchored_managed_cleanup_does_not_touch_replacement_or_existing_journals() {
        for (replace_journal, preexisting) in [(false, false), (true, false), (true, true)] {
            let (fixture, data, journal) = managed_fixture();
            if preexisting {
                drop(
                    open_managed_with(&fixture.vault, &data, &journal, ManagedVault::open).unwrap(),
                );
            }
            let (replaced, saved) = (
                if replace_journal {
                    &journal.path
                } else {
                    &data.path
                },
                fixture.tmp.path().join("saved"),
            );
            let replacement = Path::new(&journal.path).join("pending.db");
            let result = open_managed_with(&fixture.vault, &data, &journal, |path, url, token| {
                let result = ManagedVault::open(path, url, token);
                assert!(result.is_ok(), "managed journal setup failed");
                fs::rename(replaced, &saved).unwrap();
                fs::create_dir_all(&journal.path).unwrap();
                fs::write(&replacement, b"replacement journal").unwrap();
                result
            });
            assert!(matches!(result, Err(SsyncError::Io(_))));
            assert_eq!(fs::read(replacement).unwrap(), b"replacement journal");
            let original = if replace_journal {
                saved
            } else {
                saved.join("managed")
            };
            assert_eq!(original.join("pending.db").exists(), preexisting);
            if !preexisting {
                assert!(fs::read_dir(original).unwrap().next().is_none());
            }
        }
    }

    #[test]
    fn snapshot_contract() {
        let fixture = Fixture::new();
        let vault = &fixture.vault;
        let node = upload(vault, b"snapshot");
        let open = |id: &str| open_snapshot(vault.clone(), id.into());
        let snapshot = open(&node.id).unwrap();
        assert_eq!(
            snapshot.sequence,
            vault.node_source(node.id.clone()).unwrap().seq
        );
        assert_eq!(snapshot.reader.read(0, 8).unwrap(), b"snapshot");
        let directory = vault.create_folder(ROOT.into(), "folder".into()).unwrap();
        for id in [
            "xyz",
            "00",
            &"gg".repeat(16),
            ROOT,
            &directory.id,
            &"AA".repeat(16),
        ] {
            assert!(matches!(open(id), Err(SsyncError::InvalidArgument(_))));
        }
        let upper = node.id.to_uppercase();
        if upper != node.id {
            assert!(matches!(open(&upper), Err(SsyncError::InvalidArgument(_))));
        }
        assert!(matches!(open(&"ff".repeat(16)), Err(SsyncError::NotFound)));
        let result = open_snapshot_with(vault, node.id.clone(), |vault, id| {
            let reader = vault.open_file(id)?;
            vault.lock()?;
            Ok(reader)
        });
        assert!(matches!(result, Err(SsyncError::Locked)));
        assert!(matches!(open(&node.id), Err(SsyncError::Locked)));
    }

    impl Fixture {
        fn peer(&self) -> Arc<Vault> {
            let peer = Vault::open(
                self.tmp.path().join("peer").display().to_string(),
                self.tmp.path().join("peer-cache").display().to_string(),
            )
            .unwrap();
            peer.configure(self.server.url().into(), TEST_TOKEN.into(), "peer".into())
                .unwrap();
            peer.unlock_with_password("password".into()).unwrap();
            peer
        }

        fn approval(&self) -> (String, u64) {
            let node = upload(&self.vault, b"original");
            let seq = self.vault.node_source(node.id.clone()).unwrap().seq;
            (node.id, seq)
        }

        fn overwrite(&self, id: &str, seq: u64) -> Result<UploadResult, SsyncError> {
            let source = Arc::new(Bytes(b"approved overwrite"));
            upload_stream_verified(
                self.vault.clone(),
                request(source.0),
                Some(id.into()),
                Some(seq),
                source.clone(),
                source,
                CancelToken::new(),
            )
        }
    }

    #[test]
    fn verified_overwrite_updates_approved_version() {
        let fixture = Fixture::new();
        let (id, seq) = fixture.approval();
        assert_eq!(fixture.overwrite(&id, seq).unwrap().node.id, id);
        assert_eq!(
            fixture.vault.read_file_range(id, 0, 1024).unwrap(),
            b"approved overwrite"
        );
    }

    #[test]
    fn verified_overwrite_rejects_replacement_file() {
        let fixture = Fixture::new();
        let (id, seq) = fixture.approval();
        let peer = fixture.peer();
        peer.rename_node(id.clone(), "moved aside".into()).unwrap();
        let replacement = upload(&peer, b"different file");
        assert_ne!(replacement.id, id);
        assert!(matches!(
            fixture.overwrite(&id, seq),
            Err(SsyncError::Conflict(_))
        ));
        peer.sync_now().unwrap();
        assert_eq!(
            peer.read_file_range(replacement.id, 0, 1024).unwrap(),
            b"different file"
        );
        assert_eq!(peer.read_file_range(id, 0, 1024).unwrap(), b"original");
    }

    #[test]
    fn verified_overwrite_rejects_newer_version() {
        let fixture = Fixture::new();
        let (id, seq) = fixture.approval();
        let peer = fixture.peer();
        assert_eq!(upload(&peer, b"newer content").id, id);
        assert!(peer.node_source(id.clone()).unwrap().seq > seq);
        assert!(matches!(
            fixture.overwrite(&id, seq),
            Err(SsyncError::Conflict(_))
        ));
        peer.sync_now().unwrap();
        assert_eq!(peer.read_file_range(id, 0, 1024).unwrap(), b"newer content");
    }

    #[test]
    fn insertion_during_open_cancels_snapshot() {
        let fixture = Fixture::new();
        let peer = fixture.peer();
        let node = upload(&fixture.vault, b"insert");
        assert!(matches!(
            peer.node_source(node.id.clone()),
            Err(SsyncError::NotFound)
        ));
        let result = open_snapshot_with(&peer, node.id, |vault, id| {
            vault.sync_now()?;
            vault.open_file(id)
        });
        assert!(matches!(result, Err(SsyncError::Cancelled)));
    }

    #[test]
    fn overwrite_during_open_cancels_snapshot() {
        let fixture = Fixture::new();
        let node = upload(&fixture.vault, b"first");
        let result = open_snapshot_with(&fixture.vault, node.id, |vault, id| {
            let reader = vault.open_file(id.clone())?;
            assert_eq!(upload(vault, b"replacement").id, id);
            Ok(reader)
        });
        assert!(matches!(result, Err(SsyncError::Cancelled)));
    }

    #[test]
    fn deletion_during_open_cancels_snapshot() {
        let fixture = Fixture::new();
        for before_open in [true, false] {
            let node = upload(&fixture.vault, b"file");
            let result = open_snapshot_with(&fixture.vault, node.id, |vault, id| {
                if before_open {
                    vault.delete_nodes(vec![id.clone()])?;
                    vault.open_file(id)
                } else {
                    let reader = vault.open_file(id.clone())?;
                    vault.delete_nodes(vec![id])?;
                    Ok(reader)
                }
            });
            assert!(matches!(result, Err(SsyncError::Cancelled)));
        }
    }
}
