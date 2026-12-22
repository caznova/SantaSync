//! Folder synchronization between a local directory and a vault directory.
//!
//! [`one_way`] (Unix) tracks local -> vault propagation; [`two_way`] performs
//! portable three-way reconciliation (local <-> vault) with `.ssyncignore`
//! support. Both share the `folder_sync_files` baseline table.
#![forbid(unsafe_code)]
mod select;
pub use select::Selection;
mod ignore;
pub use ignore::IgnoreRules;
#[cfg(unix)]
mod one_way;
#[cfg(unix)]
pub use one_way::{FolderSyncEngine, FolderSyncResult, RootIdentity};
mod two_way;
pub use two_way::{FolderSyncMode, TwoWaySyncResult, sync_two_way};

use crate::{Result, SsyncError, Vault, browse, preflight};
use rusqlite::{OptionalExtension, params};
use ssync_format::Id;

/// One configured persistent sync folder row (`store.db`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncFolder {
    pub id: String,
    pub local_path: String,
    pub remote_path: String,
    pub two_way: bool,
    pub interval_secs: u64,
    pub enabled: bool,
    pub last_sync_at_ms: Option<i64>,
    pub last_status: Option<String>,
    pub last_error: Option<String>,
}

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SyncFolder> {
    Ok(SyncFolder {
        id: r.get(0)?,
        local_path: r.get(1)?,
        remote_path: r.get(2)?,
        two_way: r.get::<_, i64>(3)? != 0,
        interval_secs: r.get::<_, i64>(4)? as u64,
        enabled: r.get::<_, i64>(5)? != 0,
        last_sync_at_ms: r.get(6)?,
        last_status: r.get(7)?,
        last_error: r.get(8)?,
    })
}

const COLS: &str = "id,local_path,remote_path,two_way,interval_secs,enabled,last_sync_at_ms,last_status,last_error";

/// Resolve a vault path (`/`-separated, root-relative) to its node id.
pub fn resolve_remote(vault: &Vault, path: &str) -> Result<Id> {
    vault.with_db(|db| {
        let mut at: Id = ssync_format::ROOT_ID;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            let found = preflight::exact_children(db, at, part, 2)?;
            match found.as_slice() {
                [node] if node.kind == crate::NodeKind::Dir => at = browse::parse(&node.id)?,
                _ => return Err(SsyncError::NotFound),
            }
        }
        Ok(at)
    })
}

impl Vault {
    pub(crate) fn with_db<T>(
        &self,
        use_db: impl FnOnce(&rusqlite::Connection) -> Result<T>,
    ) -> Result<T> {
        let request = self.unlocked()?.request()?;
        let g = self.resume(&request)?;
        use_db(&g.db)
    }

    pub fn list_sync_folders(&self) -> Result<Vec<SyncFolder>> {
        self.with_db(|db| {
            Ok(db
                .prepare_cached(&format!("SELECT {COLS} FROM sync_folders ORDER BY id"))?
                .query_map([], row)?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn upsert_sync_folder(&self, folder: SyncFolder) -> Result<()> {
        if folder.id.is_empty() || folder.interval_secs == 0 {
            return Err(SsyncError::InvalidArgument(
                "sync folder needs an id and a positive interval".into(),
            ));
        }
        self.with_db(|db| {
            db.execute(
                "INSERT INTO sync_folders(id,local_path,remote_path,two_way,interval_secs,enabled)
                 VALUES(?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET
                 local_path=excluded.local_path, remote_path=excluded.remote_path,
                 two_way=excluded.two_way, interval_secs=excluded.interval_secs,
                 enabled=excluded.enabled",
                params![
                    folder.id,
                    folder.local_path,
                    folder.remote_path,
                    folder.two_way as i64,
                    folder.interval_secs as i64,
                    folder.enabled as i64
                ],
            )?;
            Ok(())
        })
    }

    pub fn remove_sync_folder(&self, id: String) -> Result<()> {
        self.with_db(|db| {
            db.execute("DELETE FROM sync_folders WHERE id=?", params![id])?;
            Ok(())
        })
    }

    pub fn set_sync_folder_enabled(&self, id: String, enabled: bool) -> Result<()> {
        self.with_db(|db| {
            db.execute(
                "UPDATE sync_folders SET enabled=?2 WHERE id=?1",
                params![id, enabled as i64],
            )?;
            Ok(())
        })
    }

    /// Run one configured sync folder and record its outcome on the row.
    pub fn run_configured_sync_folder(&self, id: String) -> Result<TwoWaySyncResult> {
        self.run_configured_sync_folder_with_cancel(id, &crate::CancelToken::new())
    }

    /// Run one configured sync folder honoring `cancel` and record its outcome on the row.
    pub fn run_configured_sync_folder_with_cancel(
        &self,
        id: String,
        cancel: &crate::CancelToken,
    ) -> Result<TwoWaySyncResult> {
        let folder = self
            .with_db(|db| {
                Ok(db
                    .prepare_cached(&format!("SELECT {COLS} FROM sync_folders WHERE id=?"))?
                    .query_row(params![id], row)
                    .optional()?)
            })?
            .ok_or(SsyncError::NotFound)?;
        if !folder.enabled {
            return Err(SsyncError::InvalidArgument(
                "sync folder is disabled".into(),
            ));
        }
        let outcome = (|| -> Result<TwoWaySyncResult> {
            let remote = resolve_remote(self, &folder.remote_path)?;
            let selection = Selection::new(&[], &[])?;
            if folder.two_way {
                sync_two_way(
                    self,
                    std::path::Path::new(&folder.local_path),
                    &hex::encode(remote),
                    &selection,
                    cancel,
                )
            } else {
                #[cfg(unix)]
                {
                    let engine = FolderSyncEngine::open(
                        self,
                        std::path::Path::new(&folder.local_path),
                        &hex::encode(remote),
                        selection,
                    )?;
                    engine.sync_once(cancel)?;
                    Ok(TwoWaySyncResult::default())
                }
                #[cfg(not(unix))]
                {
                    Err(SsyncError::InvalidArgument(
                        "one-way folder sync is unix-only; use two_way".into(),
                    ))
                }
            }
        })();
        let (status, error) = match &outcome {
            Ok(r) => (Some(format!("{r:?}")), None),
            Err(e) => (None, Some(e.to_string())),
        };
        self.with_db(|db| {
            db.execute(
                "UPDATE sync_folders SET last_sync_at_ms=?,last_status=?,last_error=? WHERE id=?",
                params![crate::mutations::now_ms(), status, error, folder.id],
            )?;
            Ok(())
        })?;
        outcome
    }
}
