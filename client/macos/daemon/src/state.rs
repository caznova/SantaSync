use anyhow::{Context, Result, ensure};
use ssync_core::Vault;
use ssync_format::{Id, MasterKey, VaultHeader};
use ssync_net::HttpRemote;
use ssync_writer::ImportRetries;
use std::{
    fs,
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

pub fn private_dir(path: &Path) -> Result<PathBuf> {
    // Normalize trailing separators before lstat: lstat("link/") follows the link.
    ensure!(
        !path.as_os_str().is_empty()
            && !path
                .components()
                .any(|c| c == std::path::Component::ParentDir),
        "invalid directory"
    );
    let normalized: PathBuf = path.components().collect();
    let path = &normalized;
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(path)?;
    let m = path.symlink_metadata()?;
    ensure!(
        m.is_dir() && m.uid() == rustix::process::geteuid().as_raw() && m.mode() & 0o077 == 0,
        "expected an owner-only directory"
    );
    Ok(path.canonicalize()?)
}
pub fn install_header(dir: &Path, bytes: &[u8]) -> Result<()> {
    let mut tmp = tempfile::Builder::new()
        .prefix(".ssync-header-")
        .tempfile_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(dir.join("header")).map_err(|e| e.error)?;
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}
#[derive(Clone)]
pub struct State {
    pub dir: PathBuf,
    pub vault: Vault,
    // Core sync uses an optimistic cursor; don't race our own importer, RPC and poller.
    sync_lane: std::sync::Arc<std::sync::Mutex<()>>,
}
pub struct Credentials {
    pub master: MasterKey,
    pub id: Id,
    pub url: String,
    pub device: String,
    pub remote: ImportRetries<HttpRemote>,
    pub head: u64,
}
// Request-scoped only. Diagnostics and managed RPCs never retain a vault key
// while waiting on HTTP, or cache a connection across lock/credential rotation.
pub struct Endpoint {
    pub url: Zeroizing<String>,
    pub token: Zeroizing<String>,
    pub remote: ImportRetries<HttpRemote>,
}
impl State {
    pub fn open(path: &Path) -> Result<Self> {
        let dir = private_dir(path)?;
        let path = dir.to_str().context("invalid path")?.to_owned();
        let vault = Vault::open(path.clone(), path)?;
        Ok(Self {
            dir,
            vault,
            sync_lane: Default::default(),
        })
    }
    pub fn sync_now(&self) -> ssync_core::Result<ssync_core::SyncResult> {
        let _lane = self.sync_lane.lock().unwrap();
        self.vault.sync_now()
    }
    fn open_config(&self) -> Result<(MasterKey, rusqlite::Connection)> {
        let key = Zeroizing::new(self.vault.export_session_key()?);
        let master = MasterKey::from_bytes(key.as_slice().try_into()?);
        let db = ssync_core::open_store_read_only(&self.dir, &master.local_key())?;
        Ok((master, db))
    }
    pub fn endpoint(&self) -> Result<Endpoint> {
        let (_, db) = self.open_config()?;
        let (url, token) =
            db.query_row("SELECT url, token FROM config WHERE singleton=1", [], |r| {
                Ok((
                    Zeroizing::new(r.get::<_, String>(0)?),
                    Zeroizing::new(r.get::<_, String>(1)?),
                ))
            })?;
        let remote = ImportRetries::new(HttpRemote::new(&url, &token)?);
        Ok(Endpoint { url, token, remote })
    }
    pub fn credentials(&self) -> Result<Credentials> {
        let (master, db) = self.open_config()?;
        let (url, token, device, head): (String, Zeroizing<String>, String, u64) = db.query_row(
            "SELECT url,token,device,cursor FROM config WHERE singleton=1",
            [],
            |r| Ok((r.get(0)?, Zeroizing::new(r.get(1)?), r.get(2)?, r.get(3)?)),
        )?;
        let fd = rustix::fs::open(
            self.dir.join("header"),
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::NONBLOCK,
            rustix::fs::Mode::empty(),
        )?;
        let header = fs::File::from(fd);
        ensure!(header.metadata()?.is_file(), "invalid header");
        let mut bytes = Vec::new();
        header.take(4097).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 4096, "oversize header");
        let id = *VaultHeader::from_json(&bytes)?.vault_id();
        let remote = ImportRetries::new(HttpRemote::new(&url, &token)?);
        Ok(Credentials {
            master,
            id,
            url,
            device,
            remote,
            head,
        })
    }
}
