use anyhow::{Context, Result, bail, ensure};
use rusqlite::Connection;
use ssync_core::{SyncResult, Vault};
use ssync_format::{Id, LogKey, MasterKey, VaultHeader};
use ssync_net::{HttpRemote, RateLimitRetry, RetryRemote, TransportInterrupt};
use std::io::Write;
use std::{
    env, fs, io,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};
use zeroize::Zeroizing;

pub fn utf8(path: &Path) -> Result<String> {
    Ok(path
        .to_str()
        .context("this operation requires a UTF-8 path")?
        .to_owned())
}

pub fn state_path(path: Option<PathBuf>) -> Result<PathBuf> {
    Ok(match path {
        Some(p) if !p.as_os_str().is_empty() => p,
        Some(_) => bail!("empty --state"),
        None => env::home_dir()
            .context("no home directory; specify --state")?
            .join(".ssync"),
    })
}

// Compare directory identities, not just spellings (e.g. case-insensitive APFS).
fn inside(canonical: &Path, root: &fs::Metadata) -> Result<bool> {
    for ancestor in canonical.ancestors() {
        let m = ancestor.metadata()?;
        if (m.dev(), m.ino()) == (root.dev(), root.ino()) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub struct State {
    pub dir: PathBuf,
    pub vault: Vault,
}

impl State {
    pub fn open(
        dir: &Path,
        create: bool,
        source: Option<&ssync_writer::ImportSource>,
    ) -> Result<Self> {
        if create {
            fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(dir)?;
        }
        let meta = fs::symlink_metadata(dir)
            .context("cannot open state directory (init or join first)")?;
        ensure!(
            meta.is_dir()
                && meta.uid() == rustix::process::geteuid().as_raw()
                && meta.mode() & 0o077 == 0,
            "--state must be an owner-only directory (0700), not a symlink"
        );
        let dir = dir.canonicalize()?;
        if let Some(source) = source {
            let (path, observed) = source.state_check_root()?;
            let src = path.canonicalize()?;
            let current = src.metadata()?;
            ensure!(
                (current.dev(), current.ino()) == (observed.dev(), observed.ino()),
                "source root replaced before state admission"
            );
            ensure!(
                !inside(&dir, &observed)? && !inside(&src, &dir.metadata()?)?,
                "source and state directories must be disjoint"
            );
        }
        if create {
            for name in ["writer.db", "store.db"] {
                match dir.join(name).symlink_metadata() {
                    Ok(_) => bail!("{name} already exists; use a fresh --state for init or join"),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e.into()),
                }
            }
        }
        let path = utf8(&dir)?;
        let vault = Vault::open(path.clone(), path)?;
        Ok(Self { dir, vault })
    }
    pub fn install_header(&self, bytes: &[u8]) -> Result<()> {
        let mut tmp = tempfile::Builder::new()
            .prefix(".ssync-header-")
            .tempfile_in(&self.dir)?;
        tmp.write_all(bytes)?;
        tmp.as_file().sync_all()?;
        tmp.persist(self.dir.join("header"))?;
        fs::File::open(&self.dir)?.sync_all()?;
        Ok(())
    }

    pub fn sync_now(&self) -> Result<SyncResult> {
        Ok(self.vault.sync_now()?)
    }

    pub fn master(&self) -> Result<MasterKey> {
        let session = Zeroizing::new(self.vault.export_session_key()?);
        Ok(MasterKey::from_bytes(session.as_slice().try_into()?))
    }
    pub fn log_key(&self) -> Result<LogKey> {
        Ok(self.master()?.log_key())
    }
    /// A read-only connection to the unlocked core store, for the settings and the verifier's
    /// v1 fields that Vault does not expose. Never write via SQL.
    pub fn store(&self) -> Result<Connection> {
        Ok(ssync_core::open_store_read_only(
            &self.dir,
            &self.master()?.local_key(),
        )?)
    }

    pub fn settings(&self, db: &Connection) -> Result<Settings> {
        let (url, token, device) = db
            .query_row(
                "SELECT url,token,device FROM config WHERE singleton=1",
                [],
                |r| Ok((r.get(0)?, Zeroizing::new(r.get(1)?), r.get(2)?)),
            )
            .context("not configured; use init or join first")?;
        let header = fs::read(self.dir.join("header")).context("missing vault header")?;
        Ok(Settings {
            url,
            token,
            device,
            vault_id: *VaultHeader::from_json(&header)?.vault_id(),
            strict_h2c: false,
        })
    }
}

const CLI_RATE_LIMIT_RETRY: RateLimitRetry = RateLimitRetry {
    attempts: 3,
    max_wait: std::time::Duration::from_secs(5),
    budget: std::time::Duration::from_secs(15),
};

pub struct Settings {
    pub url: String,
    pub token: Zeroizing<String>,
    pub device: String,
    pub vault_id: Id,
    /// Set from the CLI's global `--strict-h2c`; never persisted.
    pub strict_h2c: bool,
}
impl Settings {
    pub(crate) fn build_remote(
        &self,
        stop: Arc<TransportInterrupt>,
    ) -> Result<RetryRemote<HttpRemote>> {
        Ok(RetryRemote::new(crate::import::import_http(
            &self.url,
            &self.token,
            self.strict_h2c,
        )?)
        .with_rate_limit_retry(CLI_RATE_LIMIT_RETRY)
        .with_interrupt(stop))
    }

    /// Reads wait out short `429 rate_limited` replies within a fixed bound;
    /// writes through this handle are never resent on a rate refusal.
    /// Installs a SIGINT handler wired to `TransportInterrupt` so rate-limit
    /// and network backoffs cancel gracefully instead of terminating by signal.
    pub fn remote(&self) -> Result<(RetryRemote<HttpRemote>, Arc<TransportInterrupt>)> {
        let stop = Arc::new(TransportInterrupt::new());
        let signal = stop.clone();
        ctrlc::set_handler(move || {
            if signal.is_interrupted() {
                std::process::exit(130);
            }
            signal.interrupt();
            eprintln!("interrupt requested; cancelling");
        })
        .context("could not install interrupt handler")?;
        let remote = self.build_remote(stop.clone())?;
        Ok((remote, stop))
    }
}

/// Write a claimed device token into the private state directory (0600, nofollow).
pub fn write_token(dir: &Path, token: &str) -> Result<PathBuf> {
    let path = dir.join("token");
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .mode(0o600)
        .open(&path)?;
    f.write_all(token.as_bytes())?;
    f.sync_all()?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    Ok(path)
}

pub fn token(path: &Path) -> Result<Zeroizing<String>> {
    let mut token = Zeroizing::new(
        fs::read_to_string(path)
            .map_err(|e| io::Error::new(e.kind(), "could not read UTF-8 token file"))?,
    );
    // A token file may end in a line terminator, but cannot contain multiple tokens.
    if token.ends_with('\n') {
        token.pop();
        if token.ends_with('\r') {
            token.pop();
        }
    }
    Ok(token)
}

#[cfg(test)]
mod strict_h2c_tests {
    use super::*;

    fn test_settings(url: &str, strict_h2c: bool) -> Settings {
        Settings {
            url: url.into(),
            token: Zeroizing::new("x".repeat(32)),
            device: "dev".into(),
            vault_id: Id::default(),
            strict_h2c,
        }
    }

    /// Verifies `Settings::remote()` and `Settings::build_remote()` select h2c on
    /// `http://` only when `strict_h2c` is set, and refuse `https://` when `strict_h2c`
    /// is set without downgrading TLS.
    #[test]
    fn settings_remote_wires_strict_h2c_and_refuses_https() {
        let (remote, _stop) = test_settings("http://example.invalid/v1", true)
            .remote()
            .unwrap();
        assert!(remote.inner().strict_h2c());

        let stop = Arc::new(TransportInterrupt::new());
        let http_default = test_settings("http://example.invalid/v1", false)
            .build_remote(stop.clone())
            .unwrap();
        assert!(!http_default.inner().strict_h2c());

        let https_default = test_settings("https://example.invalid/v1", false)
            .build_remote(stop.clone())
            .unwrap();
        assert!(!https_default.inner().strict_h2c());

        assert!(
            test_settings("https://example.invalid/v1", true)
                .build_remote(stop)
                .is_err()
        );
    }
}
