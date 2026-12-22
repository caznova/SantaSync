//! QR device pairing: pairing URI parsing and the device registry vault API.
#![forbid(unsafe_code)]

pub use crate::qr::QrCodeData;
pub use ssync_net::{DevicePairing, RegisteredDevice};

use crate::{Result, SsyncError, Vault};
use ssync_net::HttpRemote;

/// A claimed device identity (claim reply plus its server URL).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimedDeviceCredentials {
    pub server_url: String,
    pub device_id: String,
    pub device_name: String,
    pub role: String,
    pub token: String,
    pub created_at_ms: i64,
}

/// Output of [`Vault::create_device_pairing`].
pub type DevicePairingQr = QrCodeData;

fn argument(message: &str) -> SsyncError {
    SsyncError::InvalidArgument(message.into())
}

/// Percent-decode into strict UTF-8.
fn percent_decode(text: &str) -> Result<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hi = bytes.get(i + 1).and_then(|b| (*b as char).to_digit(16));
                let lo = bytes.get(i + 2).and_then(|b| (*b as char).to_digit(16));
                match (hi, lo) {
                    (Some(h), Some(l)) => {
                        out.push((h * 16 + l) as u8);
                        i += 3;
                    }
                    _ => return Err(argument("invalid percent escape in pairing uri")),
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| argument("pairing uri is not valid UTF-8"))
}

/// Percent-encode everything outside the unreserved set.
fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for &b in text.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Parse `ssync://pair?u=<percent-encoded-base-server-url>&c=<pairing_code>`.
/// The URI never carries the vault password or encryption keys.
pub fn parse_pairing_uri(input: &str) -> Result<(String, String)> {
    let trimmed = input.trim();
    let rest = trimmed
        .strip_prefix("ssync://pair?")
        .ok_or_else(|| argument("pairing uri must start with ssync://pair?"))?;
    let mut url = None;
    let mut code = None;
    for part in rest.split('&') {
        let (key, value) = part
            .split_once('=')
            .ok_or_else(|| argument("invalid pairing uri parameter"))?;
        match key {
            "u" if url.is_none() => url = Some(percent_decode(value)?),
            "c" if code.is_none() => code = Some(percent_decode(value)?),
            _ => return Err(argument("invalid pairing uri parameter")),
        }
    }
    let (Some(url), Some(code)) = (url, code) else {
        return Err(argument("pairing uri needs u and c parameters"));
    };
    if !(url.starts_with("https://") || url.starts_with("http://")) || code.is_empty() {
        return Err(argument("invalid pairing uri"));
    }
    Ok((url, code))
}

fn pairing_uri(server_url: &str, pairing_code: &str) -> String {
    format!(
        "ssync://pair?u={}&c={}",
        percent_encode(server_url),
        percent_encode(pairing_code)
    )
}

impl Vault {
    /// `POST /v1/devices/pairings` plus QR rendering of the pairing URI.
    pub fn create_device_pairing(
        &self,
        name_hint: Option<String>,
        role: String,
        ttl_seconds: u32,
    ) -> Result<DevicePairingQr> {
        if !matches!(role.as_str(), "rw" | "ro") {
            return Err(argument("pairing role must be rw or ro"));
        }
        if !(60..=900).contains(&ttl_seconds) {
            return Err(argument("pairing ttl must be within 60..=900 seconds"));
        }
        let request = self.unlocked()?.request()?;
        let pairing = self.remote_read(
            || self.resume(&request).map(drop),
            || {
                request
                    .remote
                    .create_device_pairing(name_hint.as_deref(), Some(&role), Some(u64::from(ttl_seconds)))
            },
        )??;
        let server_url: String = self
            .resume(&request)?
            .db
            .query_row("SELECT url FROM config", [], |r| r.get(0))?;
        QrCodeData::new(
            pairing_uri(&server_url, &pairing.pairing_code),
            pairing.pairing_id,
            pairing.pairing_code,
            pairing.expires_at_ms as i64,
            pairing.role,
        )
    }

    /// `POST /v1/devices/pairings/claim` (unauthenticated claim side).
    pub fn claim_device_pairing(
        &self,
        pairing_uri: String,
        device_name: String,
    ) -> Result<ClaimedDeviceCredentials> {
        let (server_url, pairing_code) = parse_pairing_uri(&pairing_uri)?;
        if device_name.is_empty() || device_name.len() > 64 {
            return Err(argument("device name must be 1..=64 characters"));
        }
        let claimed =
            HttpRemote::claim_device_pairing(&server_url, &pairing_code, &device_name)?;
        Ok(ClaimedDeviceCredentials {
            server_url,
            device_id: claimed.device_id,
            device_name: claimed.device_name,
            role: claimed.role,
            token: claimed.token,
            created_at_ms: claimed.created_at_ms as i64,
        })
    }

    /// Claim a pairing and attach this vault to its server with the claimed
    /// per-device token.
    pub fn join_with_pairing_uri(
        &self,
        pairing_uri: String,
        device_name: String,
    ) -> Result<ClaimedDeviceCredentials> {
        let claimed = self.claim_device_pairing(pairing_uri, device_name.clone())?;
        self.configure(claimed.server_url.clone(), claimed.token.clone(), device_name)?;
        Ok(claimed)
    }

    /// `GET /v1/devices`.
    pub fn list_devices(&self) -> Result<Vec<RegisteredDevice>> {
        let request = self.unlocked()?.request()?;
        Ok(self.remote_read(
            || self.resume(&request).map(drop),
            || request.remote.list_devices(),
        )??)
    }

    /// `DELETE /v1/devices/{id}`.
    pub fn revoke_device(&self, device_id: String) -> Result<()> {
        if device_id.is_empty() {
            return Err(argument("device id must not be empty"));
        }
        let request = self.unlocked()?.request()?;
        Ok(self.remote_read(
            || self.resume(&request).map(drop),
            || request.remote.revoke_device(&device_id),
        )??)
    }

    /// Local status, including the last successful sync time.
    pub fn vault_status(&self) -> Result<crate::VaultStatus> {
        let request = self.unlocked()?.request()?;
        let last_sync_at_ms = self
            .resume(&request)?
            .db
            .query_row("SELECT last_sync_at_ms FROM config", [], |r| r.get(0))?;
        Ok(crate::VaultStatus { last_sync_at_ms })
    }

    pub fn last_sync_at_ms(&self) -> Result<Option<i64>> {
        Ok(self.vault_status()?.last_sync_at_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_uri_round_trip() {
        let uri = pairing_uri("https://host:8787/vaults/work", "AB12-CD34");
        assert_eq!(
            uri,
            "ssync://pair?u=https%3A%2F%2Fhost%3A8787%2Fvaults%2Fwork&c=AB12-CD34"
        );
        assert_eq!(
            parse_pairing_uri(&uri).unwrap(),
            (
                "https://host:8787/vaults/work".to_string(),
                "AB12-CD34".to_string()
            )
        );
        assert_eq!(
            parse_pairing_uri("  ssync://pair?c=x&u=https%3A%2F%2Fh%2Fv  ").unwrap(),
            ("https://h/v".to_string(), "x".to_string())
        );
    }

    #[test]
    fn pairing_uri_rejects_garbage() {
        for bad in [
            "",
            "ssync://pair",
            "ssync://pair?u=https%3A%2F%2Fx",
            "ssync://pair?u=https%3A%2F%2Fx&c=",
            "ssync://pair?u=ftp%3A%2F%2Fx&c=y",
            "ssync://pair?u=https%3A%2F%2Fx&c=y&z=1",
            "http://pair?u=x&c=y",
            "ssync://pair?u=https%3A%2Fx&c=%ZZ",
        ] {
            assert!(parse_pairing_uri(bad).is_err(), "{bad}");
        }
    }
}
