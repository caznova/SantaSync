use crate::{RemoteError, RemoteResult};
use std::net::Ipv6Addr;
use ureq::http::{
    Uri,
    uri::{Authority, Scheme},
};

#[derive(Clone)]
pub(super) struct ServerAddress {
    scheme: Scheme,
    authority: Authority,
    prefix: String,
}

fn invalid() -> RemoteError {
    RemoteError::BadRequest("invalid server URL".into())
}

// RFC 3986 pchar, without pct-encoded (deployment prefixes are literal).
fn literal_pchar(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@".contains(&b)
}

impl ServerAddress {
    pub(super) fn parse(raw: &str) -> RemoteResult<Self> {
        // Uri discards fragments, and Authority::port() treats an invalid port like
        // an omitted one. Neither normalization is safe for a credential destination.
        if raw.contains(['#', '?', '\\']) {
            return Err(invalid());
        }
        let uri: Uri = raw.parse().map_err(|_| invalid())?;
        let scheme = match uri.scheme_str() {
            Some("http") => Scheme::HTTP,
            Some("https") => Scheme::HTTPS,
            _ => return Err(invalid()),
        };
        let authority = uri.authority().ok_or_else(invalid)?.as_str();
        let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
            let (literal, suffix) = bracketed.split_once(']').ok_or_else(invalid)?;
            let ip = literal.parse::<Ipv6Addr>().map_err(|_| invalid())?;
            let port = if suffix.is_empty() {
                None
            } else {
                Some(suffix.strip_prefix(':').ok_or_else(invalid)?)
            };
            (format!("[{ip}]"), port)
        } else {
            let (name, port) = authority
                .split_once(':')
                .map_or((authority, None), |(h, p)| (h, Some(p)));
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
                || name.trim_end_matches('.').split('.').any(str::is_empty)
                || name.ends_with("..")
            {
                return Err(invalid());
            }
            (normalize_host(name)?, port)
        };
        let authority = match port {
            None => host,
            Some(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
                let n = s.parse::<std::num::NonZeroU16>().map_err(|_| invalid())?;
                format!("{host}:{n}")
            }
            _ => return Err(invalid()),
        }
        .parse()
        .map_err(|_| invalid())?;
        let path = uri.path().strip_prefix('/').unwrap_or(uri.path());
        if !path.is_empty()
            && path
                .split('/')
                .any(|s| matches!(s, "" | "." | "..") || !s.bytes().all(literal_pchar))
        {
            return Err(invalid());
        }
        let mut prefix = uri.path().trim_end_matches('/').to_owned();
        if !prefix.ends_with("/v1") {
            prefix.push_str("/v1");
        }
        let base = Self {
            scheme,
            authority,
            prefix,
        };
        base.endpoint("/stats")?;
        Ok(base)
    }

    pub(super) fn normalized(&self) -> String {
        format!("{}://{}{}", self.scheme, self.authority, self.prefix)
    }

    /// Admission identity: same HTTP origin despite an omitted/default port,
    /// while preserving scheme and deployment prefix as isolation boundaries.
    pub(super) fn admission_scope(&self) -> String {
        let authority = self.authority.as_str();
        let (host, explicit_port) = if authority.starts_with('[') {
            let end = authority.find(']').expect("validated IPv6 authority");
            let host = &authority[..=end];
            let port = authority[end + 1..].strip_prefix(':');
            (host, port)
        } else {
            match authority.rsplit_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (authority, None),
            }
        };
        let port = explicit_port.unwrap_or(if self.scheme == Scheme::HTTPS {
            "443"
        } else {
            "80"
        });
        format!(
            "{}://{}:{}{}",
            self.scheme,
            host.to_ascii_lowercase(),
            port,
            self.prefix
        )
    }

    pub(super) fn endpoint(&self, path: &str) -> RemoteResult<Uri> {
        Uri::builder()
            .scheme(self.scheme.clone())
            .authority(self.authority.clone())
            .path_and_query(format!("{}{path}", self.prefix))
            .build()
            .map_err(|_| invalid())
    }

    /// The `/v2` namespace lives beside `/v1` at the same origin (and under the
    /// same deployment prefix, whose trailing version segment is replaced).
    pub(super) fn endpoint_v2(&self, path: &str) -> RemoteResult<Uri> {
        let prefix = self
            .prefix
            .strip_suffix("/v1")
            .unwrap_or(&self.prefix)
            .to_owned()
            + "/v2";
        Uri::builder()
            .scheme(self.scheme.clone())
            .authority(self.authority.clone())
            .path_and_query(format!("{prefix}{path}"))
            .build()
            .map_err(|_| invalid())
    }
}

// Do not pass a resolver a legacy numeric spelling: some treat a leading 0
// as octal, or expand a single number or abbreviated address themselves.
fn normalize_host(name: &str) -> RemoteResult<String> {
    let numeric = name.trim_end_matches('.').split('.').all(|part| {
        part.bytes().all(|b| b.is_ascii_digit())
            || part
                .strip_prefix("0x")
                .or_else(|| part.strip_prefix("0X"))
                .is_some_and(|s| s.bytes().all(|b| b.is_ascii_hexdigit()))
    });
    if !numeric {
        return Ok(name.to_owned());
    }
    let mut octets = [0; 4];
    let mut parts = name.split('.');
    for byte in &mut octets {
        *byte = parts
            .next()
            .and_then(|v| v.parse::<u8>().ok())
            .ok_or_else(invalid)?;
    }
    if parts.next().is_some() {
        return Err(invalid());
    }
    Ok(std::net::Ipv4Addr::from(octets).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn admission_scope_normalizes_only_effective_port_and_host_case() {
        let a = ServerAddress::parse("https://EXAMPLE.test").unwrap();
        let b = ServerAddress::parse("https://example.test:443/v1").unwrap();
        assert_eq!(a.admission_scope(), b.admission_scope());
        assert_ne!(
            a.admission_scope(),
            ServerAddress::parse("http://example.test:443")
                .unwrap()
                .admission_scope()
        );
        assert_ne!(
            a.admission_scope(),
            ServerAddress::parse("https://example.test:444")
                .unwrap()
                .admission_scope()
        );
        assert_ne!(
            a.admission_scope(),
            ServerAddress::parse("https://example.test/deploy")
                .unwrap()
                .admission_scope()
        );
    }

    #[test]
    fn prefix_cannot_replace_authority() {
        for (input, expect) in [
            ("http://v1", "http://v1/v1/stats"),
            (
                "http://010.000.000.001:00081/other.example/a@b",
                "http://10.0.0.1:81/other.example/a@b/v1/stats",
            ),
            (
                "https://[::1]:0443/prefix/v1",
                "https://[::1]:443/prefix/v1/stats",
            ),
        ] {
            assert_eq!(
                ServerAddress::parse(input)
                    .unwrap()
                    .endpoint("/stats")
                    .unwrap()
                    .to_string(),
                expect
            );
        }
    }
}
