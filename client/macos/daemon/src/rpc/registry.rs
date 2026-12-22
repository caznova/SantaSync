//! Device pairing / device registry and configured sync folder RPCs.
//!
//! All handlers require an unlocked vault (Core enforces this anyway); the QR
//! payload carries the pairing URI and module grid only, never vault secrets.

use super::{Daemon, boolean, browse, explorer};
use crate::{error::invalid, state::State};
use anyhow::Result;
use serde_json::{Value, json};
use ssync_core::{
    ClaimedDeviceCredentials, DevicePairingQr, RegisteredDevice, SsyncError,
    folder_sync::SyncFolder,
};

fn pairing_json(qr: &DevicePairingQr) -> Value {
    json!({"uri":qr.uri,"pairing_id":qr.pairing_id,"pairing_code":qr.pairing_code,
        "expires_at_ms":qr.expires_at_ms,"role":qr.role,"width":qr.width,"modules":qr.modules})
}

fn device_json(d: &RegisteredDevice) -> Value {
    json!({"device_id":d.device_id,"name":d.name,"role":d.role,"created_at_ms":d.created_at_ms,
        "last_sync_at_ms":d.last_sync_at_ms,"is_current":d.is_current,"revocable":d.revocable})
}

/// The claim reply without the per-device token (a secret; it stays in the vault store).
fn joined_json(c: &ClaimedDeviceCredentials) -> Value {
    json!({"server_url":c.server_url,"device_id":c.device_id,"device_name":c.device_name,
        "role":c.role,"created_at_ms":c.created_at_ms})
}

fn folder_json(f: &SyncFolder) -> Value {
    json!({"id":f.id,"local_path":f.local_path,"remote_path":f.remote_path,
        "two_way":f.two_way,"interval_secs":f.interval_secs,"enabled":f.enabled,
        "last_sync_at_ms":f.last_sync_at_ms,"last_status":f.last_status,"last_error":f.last_error})
}

fn folder_from_params(p: &Value) -> Result<SyncFolder> {
    let folder = SyncFolder {
        id: explorer::required(p, "id")?.to_owned(),
        local_path: explorer::required(p, "local_path")?.to_owned(),
        remote_path: explorer::required(p, "remote_path")?.to_owned(),
        two_way: boolean(p, "two_way", true)?,
        interval_secs: browse::number(p, "interval_secs", Some(900))?,
        enabled: boolean(p, "enabled", true)?,
        last_sync_at_ms: None,
        last_status: None,
        last_error: None,
    };
    if folder.interval_secs == 0 {
        return Err(invalid());
    }
    Ok(folder)
}

fn run_result_json(r: ssync_core::folder_sync::TwoWaySyncResult) -> Value {
    json!({"uploaded_added":r.uploaded_added,"uploaded_edited":r.uploaded_edited,
        "downloaded_added":r.downloaded_added,"downloaded_edited":r.downloaded_edited,
        "local_deleted":r.local_deleted,"remote_trashed":r.remote_trashed,
        "conflicts_preserved":r.conflicts_preserved,"unchanged":r.unchanged})
}

/// `join_with_pairing_uri` on a live session re-reads its endpoint like
/// `update_connection`; a setup-time join leaves the vault configured and
/// ready for `unlock_password`.
fn refresh_endpoint_after_join(state: &State) -> Result<Value> {
    let c = state.credentials()?;
    Ok(json!({"server_url":c.url,"device_name":c.device}))
}

impl Daemon {
    pub(super) fn create_device_pairing(&self, p: &Value) -> Result<Value> {
        self.unlocked()?;
        let name_hint = explorer::optional(p, "name_hint")?.map(str::to_owned);
        let role = p
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("rw")
            .to_owned();
        let ttl = browse::number(p, "ttl_seconds", Some(300))? as u32;
        Ok(pairing_json(
            &self
                .state
                .vault
                .create_device_pairing(name_hint, role, ttl)?,
        ))
    }

    pub(super) fn join_with_pairing_uri(&self, p: &Value) -> Result<Value> {
        let pairing_uri = explorer::required(p, "pairing_uri")?.to_owned();
        let device_name = explorer::required(p, "device_name")?.to_owned();
        let claimed = self
            .state
            .vault
            .join_with_pairing_uri(pairing_uri, device_name)?;
        let out = joined_json(&claimed);
        if self.session.lock().unwrap().stage.is_some() {
            let result = refresh_endpoint_after_join(&self.state)?;
            if !self.events.reset(result, true) {
                return Err(SsyncError::Locked.into());
            }
        }
        Ok(out)
    }

    pub(super) fn list_devices(&self) -> Result<Value> {
        self.unlocked()?;
        Ok(json!({
            "devices": self.state.vault.list_devices()?.iter().map(device_json).collect::<Vec<_>>()
        }))
    }

    pub(super) fn revoke_device(&self, p: &Value) -> Result<Value> {
        self.unlocked()?;
        self.state
            .vault
            .revoke_device(explorer::required(p, "device_id")?.to_owned())?;
        Ok(json!({"ok":true}))
    }

    pub(super) fn list_sync_folders(&self) -> Result<Value> {
        self.unlocked()?;
        Ok(json!({
            "folders": self.state.vault.list_sync_folders()?.iter().map(folder_json).collect::<Vec<_>>()
        }))
    }

    pub(super) fn upsert_sync_folder(&self, p: &Value) -> Result<Value> {
        self.unlocked()?;
        let folder = folder_from_params(p)?;
        if folder.id.is_empty()
            || folder.local_path.is_empty()
            || !folder.remote_path.starts_with('/')
            || folder
                .remote_path
                .split('/')
                .any(|part| part == ssync_core::TRASH_DIR_NAME || matches!(part, "." | ".."))
        {
            return Err(invalid());
        }
        let local = std::path::Path::new(&folder.local_path);
        if local.starts_with(&self.state.dir) || self.state.dir.starts_with(local) {
            return Err(invalid());
        }
        let id = folder.id.clone();
        self.state.vault.upsert_sync_folder(folder)?;
        Ok(json!({"ok":true,"id":id}))
    }

    pub(super) fn remove_sync_folder(&self, p: &Value) -> Result<Value> {
        self.unlocked()?;
        self.state
            .vault
            .remove_sync_folder(explorer::required(p, "id")?.to_owned())?;
        Ok(json!({"ok":true}))
    }

    pub(super) fn set_sync_folder_enabled(&self, p: &Value) -> Result<Value> {
        self.unlocked()?;
        let id = explorer::required(p, "id")?.to_owned();
        let enabled = p
            .get("enabled")
            .and_then(Value::as_bool)
            .ok_or_else(invalid)?;
        self.state.vault.set_sync_folder_enabled(id, enabled)?;
        Ok(json!({"ok":true}))
    }

    pub(super) fn run_sync_folder(&self, p: &Value) -> Result<Value> {
        self.unlocked()?;
        let id = explorer::required(p, "id")?.to_owned();
        Ok(run_result_json(
            self.state.vault.run_configured_sync_folder(id)?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_json_carries_registry_fields() {
        let f = SyncFolder {
            id: "f1".into(),
            local_path: "/Users/me/Docs".into(),
            remote_path: "/Docs".into(),
            two_way: true,
            interval_secs: 600,
            enabled: false,
            last_sync_at_ms: Some(1_700_000_000_000),
            last_status: Some("ok".into()),
            last_error: None,
        };
        assert_eq!(
            folder_json(&f),
            json!({"id":"f1","local_path":"/Users/me/Docs","remote_path":"/Docs",
                "two_way":true,"interval_secs":600,"enabled":false,
                "last_sync_at_ms":1_700_000_000_000_i64,"last_status":"ok","last_error":null})
        );
    }

    #[test]
    fn folder_from_params_round_trips_folder_json() {
        let f = SyncFolder {
            id: "f2".into(),
            local_path: "/tmp/a".into(),
            remote_path: "/a".into(),
            two_way: false,
            interval_secs: 60,
            enabled: true,
            last_sync_at_ms: None,
            last_status: None,
            last_error: None,
        };
        assert_eq!(folder_from_params(&folder_json(&f)).unwrap(), f);
        assert!(folder_from_params(&json!({"id":"x"})).is_err());
        assert!(
            folder_from_params(&json!({
                "id":"x","local_path":"/l","remote_path":"/r","interval_secs":0
            }))
            .is_err()
        );
    }

    #[test]
    fn pairing_json_exposes_qr_grid_without_secrets() {
        let qr = DevicePairingQr::new(
            "ssync://pair?u=https%3A%2F%2Fh%2Fv&c=AB12".into(),
            "pid".into(),
            "AB12".into(),
            1_700_000_060_000,
            "rw".into(),
        )
        .unwrap();
        let v = pairing_json(&qr);
        assert_eq!(v["uri"], qr.uri);
        assert_eq!(v["pairing_id"], "pid");
        assert_eq!(v["pairing_code"], "AB12");
        assert_eq!(v["expires_at_ms"], 1_700_000_060_000_i64);
        assert_eq!(v["role"], "rw");
        assert_eq!(v["width"], qr.width);
        assert_eq!(v["modules"].as_array().unwrap().len(), qr.modules.len());
        assert!(qr.width > 0 && qr.modules.iter().any(|&m| m));
    }

    #[test]
    fn device_json_includes_last_sync_and_flags() {
        let d = RegisteredDevice {
            device_id: "d1".into(),
            name: "Mac".into(),
            role: "rw".into(),
            created_at_ms: Some(1_700_000_000_000),
            last_sync_at_ms: Some(1_700_000_001_000),
            is_current: true,
            revocable: false,
        };
        assert_eq!(
            device_json(&d),
            json!({"device_id":"d1","name":"Mac","role":"rw",
                "created_at_ms":1_700_000_000_000_u64,"last_sync_at_ms":1_700_000_001_000_u64,
                "is_current":true,"revocable":false})
        );
        let minimal = serde_json::from_value::<RegisteredDevice>(json!({
            "device_id":"d2","name":"Phone","role":"ro"
        }))
        .unwrap();
        let v = device_json(&minimal);
        assert_eq!(v["last_sync_at_ms"], Value::Null);
        assert_eq!(v["is_current"], false);
    }

    #[test]
    fn joined_json_never_carries_the_token() {
        let c = ClaimedDeviceCredentials {
            server_url: "https://h/v".into(),
            device_id: "d1".into(),
            device_name: "Mac".into(),
            role: "rw".into(),
            token: "super-secret".into(),
            created_at_ms: 1,
        };
        let v = joined_json(&c);
        assert!(v.get("token").is_none());
        assert_eq!(v["device_id"], "d1");
    }
}
