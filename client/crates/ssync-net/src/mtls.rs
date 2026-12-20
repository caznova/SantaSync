//! Optional compile-time and runtime Private mTLS client identity support.
//!
//! When built with `SSYNC_PRIVATE_MTLS_CERT_FILE` + `SSYNC_PRIVATE_MTLS_KEY_FILE`
//! (and optional `SSYNC_PRIVATE_MTLS_HOSTS` / `SSYNC_PRIVATE_DEFAULT_URL`), the
//! client presents its mTLS certificate to matching HTTPS origins while still
//! allowing the user to freely enter and connect to any non-mTLS HTTPS or HTTP
//! host without host-lock refusal or leaking the client certificate.

use crate::{RemoteError, RemoteResult};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use std::sync::OnceLock;
use ureq::http::Uri;

mod generated {
    include!(concat!(env!("OUT_DIR"), "/private_mtls_generated.rs"));
}

/// Optional compile-time convenience Server URL prefill for Setup screens.
/// Never locks the host input: users can always edit or replace it freely.
pub fn private_mtls_default_url() -> Option<&'static str> {
    generated::EMBEDDED_DEFAULT_URL
}

/// Whether this binary was built with an embedded private mTLS client identity.
pub fn has_embedded_private_mtls() -> bool {
    generated::EMBEDDED_CERT_PEM.is_some() && generated::EMBEDDED_KEY_PEM.is_some()
}

/// Configured host patterns for the embedded private mTLS identity (empty = any HTTPS host).
pub fn private_mtls_hosts() -> Vec<String> {
    parse_host_patterns(generated::EMBEDDED_MTLS_HOSTS.unwrap_or(""))
}

fn parse_host_patterns(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim().trim_end_matches('.').to_ascii_lowercase())
        .filter(|s| !s.is_empty() && s != "*")
        .collect()
}

/// Parsed client certificate chain, private key, optional extra root CAs, and
/// optional host allowlist determining which HTTPS hosts receive the client cert.
pub struct MtlsClientIdentity {
    pub(crate) certs: Vec<CertificateDer<'static>>,
    pub(crate) key: PrivateKeyDer<'static>,
    pub(crate) extra_roots: Vec<CertificateDer<'static>>,
    /// Empty means unrestricted (any HTTPS host requesting client auth, with
    /// automatic no-client-auth fallback if a non-mTLS host rejects it).
    /// Non-empty scopes client-certificate presentation strictly to matching
    /// hosts while allowing all other hosts to connect via standard no-auth TLS
    /// or HTTP.
    pub(crate) hosts: Vec<String>,
}

impl Clone for MtlsClientIdentity {
    fn clone(&self) -> Self {
        Self {
            certs: self.certs.clone(),
            key: self.key.clone_key(),
            extra_roots: self.extra_roots.clone(),
            hosts: self.hosts.clone(),
        }
    }
}

impl MtlsClientIdentity {
    /// Parse a PEM client certificate chain, PEM private key, optional extra CA
    /// PEM bundle, and comma-separated host patterns (empty or `"*"` = unrestricted).
    pub fn from_pem(
        cert_pem: &[u8],
        key_pem: &[u8],
        extra_ca_pem: Option<&[u8]>,
        hosts_csv: Option<&str>,
    ) -> RemoteResult<Self> {
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| RemoteError::BadRequest("invalid mTLS client certificate PEM".into()))?;
        if certs.is_empty() {
            return Err(RemoteError::BadRequest(
                "empty mTLS client certificate PEM".into(),
            ));
        }
        let key = PrivateKeyDer::from_pem_slice(key_pem)
            .map_err(|_| RemoteError::BadRequest("invalid mTLS client private key PEM".into()))?;
        let extra_roots = match extra_ca_pem {
            Some(ca) if !ca.is_empty() => CertificateDer::pem_slice_iter(ca)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| RemoteError::BadRequest("invalid mTLS CA PEM".into()))?,
            _ => Vec::new(),
        };
        let hosts = parse_host_patterns(hosts_csv.unwrap_or(""));
        Ok(Self {
            certs,
            key,
            extra_roots,
            hosts,
        })
    }

    /// Construct directly from DER certificates and key (useful for native/test callers).
    pub fn from_der(
        certs: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
        extra_roots: Vec<CertificateDer<'static>>,
        hosts: Vec<String>,
    ) -> RemoteResult<Self> {
        if certs.is_empty() {
            return Err(RemoteError::BadRequest(
                "empty mTLS client certificate chain".into(),
            ));
        }
        let normalized_hosts = hosts
            .into_iter()
            .map(|h| h.trim().trim_end_matches('.').to_ascii_lowercase())
            .filter(|h| !h.is_empty() && h != "*")
            .collect();
        Ok(Self {
            certs,
            key,
            extra_roots,
            hosts: normalized_hosts,
        })
    }

    /// Load the compile-time embedded private mTLS identity, if present.
    pub fn embedded() -> Option<Self> {
        static EMBEDDED: OnceLock<Option<MtlsClientIdentity>> = OnceLock::new();
        EMBEDDED
            .get_or_init(|| {
                let cert = generated::EMBEDDED_CERT_PEM?;
                let key = generated::EMBEDDED_KEY_PEM?;
                Some(
                    Self::from_pem(
                        cert,
                        key,
                        generated::EMBEDDED_CA_PEM,
                        generated::EMBEDDED_MTLS_HOSTS,
                    )
                    .expect("valid embedded mTLS client identity"),
                )
            })
            .clone()
    }

    /// Whether `uri` is an HTTPS origin that should receive this mTLS client identity.
    /// Non-matching hosts are NEVER blocked — they simply connect with standard
    /// `with_no_client_auth()` TLS (or cleartext HTTP when `http://`).
    pub fn matches_uri(&self, uri: &Uri) -> bool {
        if uri.scheme_str() != Some("https") {
            return false;
        }
        if self.hosts.is_empty() {
            return true;
        }
        let Some(raw_host) = uri.host() else {
            return false;
        };
        let host = raw_host
            .trim_matches(['[', ']'])
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let port = uri.port_u16().unwrap_or(443);
        let host_with_port = format!("{host}:{port}");
        self.hosts.iter().any(|pattern| {
            if let Some(suffix) = pattern.strip_prefix("*.") {
                if let Some((dom_suffix, pat_port)) = suffix.rsplit_once(':') {
                    pat_port.parse::<u16>().ok() == Some(port)
                        && (host == dom_suffix || host.ends_with(&format!(".{dom_suffix}")))
                } else {
                    host == suffix || host.ends_with(&format!(".{suffix}"))
                }
            } else if pattern.contains(':') && !pattern.starts_with('[') {
                host_with_port == *pattern
            } else if let Some(rest) = pattern.strip_prefix('[') {
                // Bracketed IPv6 pattern `[::1]` or `[::1]:8443`
                match rest.split_once(']') {
                    Some((ip, "")) => host == ip,
                    Some((ip, port_part)) => {
                        port_part.strip_prefix(':') == Some(&port.to_string()) && host == ip
                    }
                    None => false,
                }
            } else {
                host == *pattern
            }
        })
    }

    /// True when no explicit host restriction was set, meaning an mTLS handshake
    /// failure against a foreign server may safely retry once without client auth.
    pub fn is_unrestricted(&self) -> bool {
        self.hosts.is_empty()
    }
}
