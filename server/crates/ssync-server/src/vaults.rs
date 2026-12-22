//! Named vault configuration (`--vault`, `--vaults-config`).
use crate::{Policy, StorageConfig, auth};
use anyhow::{Context, bail, ensure};
use serde::Deserialize;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    str::FromStr,
};

/// One named vault as configured; `None` falls back to the top-level options.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VaultSpec {
    pub id: String,
    pub data_dir: PathBuf,
    pub quota_bytes: Option<u64>,
    pub tokens_file: Option<PathBuf>,
    pub named_tokens_file: Option<PathBuf>,
    pub enable_devices: Option<bool>,
    pub enable_checkpoint: Option<bool>,
    pub enable_gc: Option<bool>,
    pub enable_gc_sweep: Option<bool>,
    pub enable_replication: Option<bool>,
}

/// `<id>=<data_dir>` or `<id>=<data_dir>:quota=<bytes>`.
impl FromStr for VaultSpec {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> anyhow::Result<Self> {
        let (id, rest) = s
            .split_once('=')
            .context("expected <id>=<data_dir>[:quota=<bytes>]")?;
        let (dir, quota_bytes) = match rest.rsplit_once(":quota=") {
            Some((dir, q)) => (dir, Some(q.parse().context("invalid vault quota")?)),
            None => (rest, None),
        };
        ensure!(valid_id(id), "invalid vault ID {id:?}");
        ensure!(!dir.is_empty(), "vault {id} needs a data directory");
        Ok(Self {
            id: id.to_owned(),
            data_dir: dir.into(),
            quota_bytes,
            tokens_file: None,
            named_tokens_file: None,
            enable_devices: None,
            enable_checkpoint: None,
            enable_gc: None,
            enable_gc_sweep: None,
            enable_replication: None,
        })
    }
}

/// A named vault ready to be served at `/vaults/{id}`.
pub struct VaultConfig {
    pub id: String,
    pub data_dir: PathBuf,
    pub policy: Policy,
    pub storage: StorageConfig,
}

fn valid_id(id: &str) -> bool {
    auth::valid_name(id) && !matches!(id, "v1" | "v2")
}

pub fn load_vaults_config(path: &Path) -> anyhow::Result<Vec<VaultSpec>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Config {
        vaults: Vec<VaultSpec>,
    }
    let bytes = auth::open_private(path, "vaults config", auth::MAX_FILE, false)?;
    let config: Config = serde_json::from_slice(&bytes).context("invalid vaults config")?;
    Ok(config.vaults)
}

/// Resolve symlinks in the part of the path that exists already.
fn canonical(path: &Path) -> anyhow::Result<PathBuf> {
    let path = std::path::absolute(path)?;
    if path.try_exists()? {
        return Ok(path.canonicalize()?);
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => Ok(canonical(parent)?.join(name)),
        _ => Ok(path),
    }
}

pub(crate) fn check(primary: Option<&Path>, named: &[VaultConfig]) -> anyhow::Result<()> {
    if primary.is_none() && named.is_empty() {
        bail!("no vault configured");
    }
    let mut ids = HashSet::new();
    let mut dirs = HashSet::new();
    if let Some(dir) = primary {
        dirs.insert(canonical(dir)?);
    }
    for v in named {
        ensure!(valid_id(&v.id), "invalid vault ID {:?}", v.id);
        ensure!(ids.insert(&v.id), "duplicate vault ID {:?}", v.id);
        ensure!(
            dirs.insert(canonical(&v.data_dir)?),
            "vault {:?} shares its data directory with another vault",
            v.id
        );
    }
    Ok(())
}
