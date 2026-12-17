use super::{Code, Daemon, invalid, safe};
use crate::state::install_header;
use anyhow::Result;
use serde_json::{Value, json};
use ssync_core::SsyncError;
use ssync_format::{RecoveryKey, VaultHeader};
use ssync_writer::WriterTransport;
use zeroize::Zeroizing;

fn take_secret(p: &mut Value, name: &str) -> Result<Option<Zeroizing<String>>> {
    match p.get_mut(name) {
        Some(Value::String(s)) if !s.is_empty() => Ok(Some(Zeroizing::new(std::mem::take(s)))),
        None => Ok(None),
        _ => Err(invalid()),
    }
}

impl Daemon {
    pub(super) fn change_password(&self, p: &mut Value) -> Result<Value> {
        self.unlocked()?;
        let [new, current, recovery] =
            ["new_password", "current_password", "recovery_key"].map(|name| take_secret(p, name));
        let new = new?.ok_or_else(invalid)?;
        let c = self.state.credentials()?;
        let remote = c.remote.requests();
        let bytes = match (current?, recovery?) {
            (Some(old), None) => {
                ssync_writer::change_unlocked_password(remote, old, new, c.master, &c.id)?
            }
            (None, Some(text)) => {
                let key = RecoveryKey::parse(&text)?;
                drop(text);
                let wire = remote.get_vault()?.ok_or(SsyncError::NotFound)?;
                let header = VaultHeader::from_json(&wire.bytes)?;
                header.verify_with_master_key(&c.master, &c.id)?;
                let bytes = header.reset_password(&key, &new)?.to_json()?;
                drop(key);
                drop(new);
                if let Err(e) = remote.replace_vault(&bytes, &wire.etag)
                    && !remote.get_vault()?.is_some_and(|h| h.bytes == bytes)
                {
                    return Err(e.into());
                }
                bytes
            }
            _ => return Err(invalid()),
        };
        // Refresh core's live unlock header as well as the on-disk copy. If sync
        // is unavailable, at least persist the exact header the server accepted.
        match self.state.sync_now() {
            Ok(r) => self.events.synced(&r),
            Err(_) => install_header(&self.state.dir, &bytes)?,
        }
        Ok(json!({"ok":true}))
    }

    pub(super) fn rotate_recovery_key(&self, p: &mut Value) -> Result<Value> {
        self.unlocked()?;
        let [current, recovery] =
            ["current_password", "recovery_key"].map(|name| take_secret(p, name));
        let c = self.state.credentials()?;
        let remote = c.remote.requests();
        let rotated = match (current?, recovery?) {
            (Some(pw), None) => {
                ssync_writer::rotate_unlocked_recovery_key(remote, pw, c.master, &c.id)
            }
            (None, Some(rk)) => ssync_writer::rotate_unlocked_recovery_key_with_recovery(
                remote, rk, c.master, &c.id,
            ),
            _ => return Err(invalid()),
        };
        let (bytes, key) = match rotated {
            Ok(ok) => ok,
            Err(
                ssync_writer::Error::Remote(ssync_net::RemoteError::Forbidden)
                | ssync_writer::Error::UnconfirmedRecoveryRotate {
                    cause: ssync_net::RemoteError::Forbidden,
                    ..
                },
            ) => return Err(Code::FORBIDDEN.into()),
            Err(ssync_writer::Error::UnconfirmedRecoveryRotate { vault, key, cause }) => {
                let mut out = json!({
                    "vault_id": hex::encode(vault),
                    "unconfirmed": true,
                    "warning": safe(&cause.into())["message"],
                });
                out["recovery_key"] = Value::String(std::mem::take(&mut *key.to_text()));
                return Ok(out);
            }
            Err(e) => return Err(e.into()),
        };
        // Never lose a remotely committed one-time recovery key to a local refresh error.
        match self.state.sync_now() {
            Ok(r) => self.events.synced(&r),
            Err(_) => {
                let _ = install_header(&self.state.dir, &bytes);
            }
        }
        let mut out = json!({
            "vault_id": hex::encode(c.id),
            "unconfirmed": false,
        });
        out["recovery_key"] = Value::String(std::mem::take(&mut *key.to_text()));
        Ok(out)
    }
}
