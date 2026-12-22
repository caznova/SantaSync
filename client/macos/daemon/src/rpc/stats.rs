use super::{Daemon, check_cancel};
use crate::{error::Code, state::Endpoint};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use ssync_core::CancelToken;
use ssync_writer::WriterTransport;
use std::time::Duration;
use ureq::{Agent, http::HeaderValue};
use zeroize::Zeroizing;

#[derive(Serialize, Deserialize)]
struct Ops {
    schema: u32,
    active_uploads: u64,
    upload_limit: Option<u64>,
    rate_rejections_total: u64,
    upload_rejections_total: u64,
    audit_dropped_total: u64,
    disk_state: String,
    disk_available_bytes: Option<u64>,
    disk_warning_bytes: u64,
    disk_sample_age_s: Option<u64>,
    scrub_enabled: bool,
}

// Optional diagnostics must not break stats on a legacy or temporarily unhealthy server.
fn snapshot(agent: &Agent, c: &Endpoint, route: &str, auth: &HeaderValue) -> Result<Value> {
    let Ok(mut response) = agent
        .get(format!("{}/{route}", c.url.as_str()))
        .header("Authorization", auth.clone())
        .call()
    else {
        return Ok(Value::Null);
    };
    match response.status().as_u16() {
        403 => return Err(Code::FORBIDDEN.into()),
        401 => return Err(ssync_core::SsyncError::Unauthorized.into()),
        200 => (),
        503 if route == "health" => (),
        _ => return Ok(Value::Null),
    }
    Ok(response
        .body_mut()
        .with_config()
        .limit(1 << 20)
        .read_to_vec()
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default())
}

impl Daemon {
    pub(super) fn server_stats(&self, cancel: &CancelToken) -> Result<Value> {
        let c = self.state.endpoint()?;
        let s = c.remote.requests().stats()?;
        let mut out = json!({"protocol":s.protocol,"server_version":s.server_version,"vault_initialized":s.vault_initialized,
            "blob_count":s.blob_count,"blob_bytes":s.blob_bytes,"log_head":s.log_head,"log_bytes":s.log_bytes,
            "disk_free_bytes":s.disk_free_bytes,"disk_total_bytes":s.disk_total_bytes,"disk_warning":s.disk_warning,
            "last_scrub_ms":s.last_scrub_ms,"scrub_corrupt_count":s.scrub_corrupt_count});
        if let Some(quota) = s.quota_bytes {
            out["quota_bytes"] = json!(quota);
        }
        if let Some(used) = s.used_bytes {
            out["used_bytes"] = json!(used);
        }
        if let Ok(Some(last_sync)) = self.state.vault.last_sync_at_ms() {
            out["last_sync_at_ms"] = json!(last_sync);
        }
        let agent: Agent = Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .max_redirects(0)
            .proxy(None)
            .http_status_as_error(false)
            .build()
            .into();
        let bearer = Zeroizing::new(format!("Bearer {}", c.token.as_str()));
        let mut auth = HeaderValue::from_str(&bearer)?;
        auth.set_sensitive(true);
        check_cancel(cancel)?;
        let extra = snapshot(&agent, &c, "stats", &auth)?;
        if let Some(n) = extra["waiting_polls"].as_u64() {
            out["waiting_polls"] = json!(n);
        }
        if let Some(ops) = extra.get("ops").and_then(|v| Ops::deserialize(v).ok()) {
            out["ops"] = json!(ops);
        }
        check_cancel(cancel)?;
        if let Some(live) = snapshot(&agent, &c, "health", &auth)?["live"].as_bool() {
            out["health_live"] = json!(live);
        }
        Ok(out)
    }
}
