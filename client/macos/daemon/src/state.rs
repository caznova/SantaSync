use anyhow::{Context, Result, ensure};
use ssync_core::Vault;
use ssync_format::{Id, MasterKey, VaultHeader};
use ssync_net::HttpRemote;
use ssync_writer::ImportRetries;
#[cfg(unix)]
use std::fs;
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

#[cfg(unix)]
pub fn private_dir(path: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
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
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}
#[derive(Clone)]
pub struct State {
    pub dir: PathBuf,
    pub vault: Vault,
    // Core sync uses an optimistic cursor; don't race our own importer, RPC and poller.
    sync_lane: std::sync::Arc<std::sync::Mutex<()>>,
    transport: Option<Transport>,
}
pub type Transport =
    std::sync::Arc<std::sync::Mutex<std::sync::Arc<ssync_net::TransportInterrupt>>>;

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
    #[cfg(unix)]
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_at(private_dir(path)?, None)
    }
    pub fn open_at(dir: PathBuf, transport: Option<Transport>) -> Result<Self> {
        let path = dir.to_str().context("invalid path")?.to_owned();
        let vault = Vault::open(path.clone(), path)?;
        Ok(Self {
            dir,
            vault,
            sync_lane: Default::default(),
            transport,
        })
    }
    pub fn sync_now(&self) -> ssync_core::Result<ssync_core::SyncResult> {
        let _lane = self.sync_lane.lock().unwrap();
        match &self.transport {
            None => self.vault.sync_now(),
            Some(transport) => {
                let stop = transport.lock().unwrap().clone();
                self.vault.sync_interruptible(stop)
            }
        }
    }
    fn remote(&self, url: &str, token: &str) -> Result<ImportRetries<HttpRemote>> {
        let remote = HttpRemote::new(url, token)?;
        Ok(match &self.transport {
            None => ImportRetries::new(remote),
            Some(transport) => {
                let stop = transport.lock().unwrap().clone();
                ImportRetries::new(remote.with_interrupt(stop.clone())).with_interrupt(stop)
            }
        })
    }
    #[allow(dead_code)]
    pub fn head(&self) -> Result<u64> {
        let (_, db) = self.open_config()?;
        Ok(db.query_row("SELECT cursor FROM config", [], |r| r.get(0))?)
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
        let remote = self.remote(&url, &token)?;
        Ok(Endpoint { url, token, remote })
    }
    pub fn credentials(&self) -> Result<Credentials> {
        let (master, db) = self.open_config()?;
        let (url, token, device, head): (String, Zeroizing<String>, String, u64) = db.query_row(
            "SELECT url,token,device,cursor FROM config WHERE singleton=1",
            [],
            |r| Ok((r.get(0)?, Zeroizing::new(r.get(1)?), r.get(2)?, r.get(3)?)),
        )?;
        #[cfg(unix)]
        let fd = rustix::fs::open(
            self.dir.join("header"),
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::NONBLOCK,
            rustix::fs::Mode::empty(),
        )?;
        #[cfg(unix)]
        let header = fs::File::from(fd);
        #[cfg(windows)]
        let header = ssync_win32::open_file_nofollow_ro(&self.dir.join("header"))?;
        ensure!(header.metadata()?.is_file(), "invalid header");
        let mut bytes = Vec::new();
        header.take(4097).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 4096, "oversize header");
        let id = *VaultHeader::from_json(&bytes)?.vault_id();
        let remote = self.remote(&url, &token)?;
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
