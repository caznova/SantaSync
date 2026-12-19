use super::{Daemon, check_cancel, explorer::required, invalid};
use anyhow::Result;
use serde_json::{Value, json};
use ssync_core::{CancelToken, ManagedPreview, ManagedSweepOutcome, ManagedVault};

impl Daemon {
    pub(super) fn managed_sweep(
        &self,
        method: &str,
        params: &Value,
        cancel: &CancelToken,
    ) -> Result<Value> {
        let vault = {
            let mut c = self.state.endpoint()?;
            let dir = self.state.dir.to_str().ok_or_else(invalid)?.to_owned();
            ManagedVault::open(
                dir,
                std::mem::take(&mut *c.url),
                std::mem::take(&mut *c.token),
            )?
        };
        check_cancel(cancel)?;
        Ok(match method {
            "managed_sweep_pending" => json!({"items":vault.list_sweep_pending()?.iter().map(|p|
                json!({"manifest":p.manifest,"request_id":p.request_id,"created_s":p.created_s})).collect::<Vec<_>>() }),
            "managed_sweep_preview" => match vault.preview_cancellable(cancel)? {
                ManagedPreview::Unsupported => json!({"supported":false}),
                ManagedPreview::Done(m) => {
                    json!({"supported":true,"manifest":m.manifest,"sealed_at":m.sealed_at,
                    "total_bytes":m.entries.iter().map(|e| e.length).sum::<u64>(),
                    "entries":m.entries.iter().map(|e|json!({"id":e.id,"generation":e.generation,"state":e.state,"length":e.length})).collect::<Vec<_>>() })
                }
            },
            "managed_sweep_cancel" => {
                let p = vault.sweep_cancel(required(params, "manifest")?)?;
                json!({"cancelled":true,"manifest":p.manifest,"request_id":p.request_id})
            }
            "managed_sweep_confirm" => {
                match vault.sweep_confirm(required(params, "manifest")?, cancel)? {
                    ManagedSweepOutcome::Done(r) => {
                        // `reclaimed_bytes` is declared (logical) bytes: Core's receipt has no
                        // physical byte count. The key is frozen IPC; clients must not label it physical.
                        json!({"outcome":"done","receipt":{"manifest":r.manifest,"request":r.request,
                    "reclaimed_at":r.reclaimed_at,"reclaimed_bytes":r.entries.iter().map(|e| e.length).sum::<u64>(),
                    "entries":r.entries.iter().map(|e|json!({"id":e.id,"target":e.target,"length":e.length,"generation":e.generation})).collect::<Vec<_>>() }})
                    }
                    ManagedSweepOutcome::Absent => json!({"outcome":"absent"}),
                    ManagedSweepOutcome::Executed => json!({"outcome":"executed"}),
                    ManagedSweepOutcome::GracePending => json!({"outcome":"grace_pending"}),
                    ManagedSweepOutcome::Unsupported => json!({"outcome":"unsupported"}),
                    ManagedSweepOutcome::Retired => json!({"outcome":"retired"}),
                }
            }
            _ => return Err(invalid()),
        })
    }
}
