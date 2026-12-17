use serde_json::{Value, json};
use ssync_core::SsyncError as E;
use ssync_writer::Error as W;
use std::fmt;
#[derive(Debug)]
pub struct Code(pub &'static str);
impl Code {
    pub const FORBIDDEN: Self = Self("forbidden");
    /// Returned or emitted when a previously enrolled folder-sync root's
    /// filesystem identity (`dev`/`ino`) no longer matches at unlock or
    /// same-path reconfigure/start.
    pub const FOLDER_SYNC_ROOT_REPLACED: Self = Self("folder_sync_root_replaced");
}
impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for Code {}
pub fn invalid() -> anyhow::Error {
    Code("invalid_argument").into()
}
fn core(e: &E) -> &'static str {
    match e {
        E::NotConfigured => "not_configured",
        E::Locked => "locked",
        E::WrongPassword => "wrong_password",
        E::Network(_) => "network",
        E::Unauthorized => "unauthorized",
        E::Protocol(_) => "protocol",
        E::NotFound => "not_found",
        E::InvalidArgument(_) => "invalid_argument",
        E::Corrupt(_) => "corrupt",
        E::NoSpace => "no_space",
        E::Io(_) => "io",
        E::Cancelled => "cancelled",
        E::PolicyBlocked => "policy_blocked",
        E::AlreadyInitialized => "invalid_argument",
        E::Conflict(_) => "conflict",
        // A typed `429 upload_busy`: the server refused the write before storing anything.
        // It is not a network failure, not this Mac's transfer policy and not a cancellation;
        // the durable row stays Queued and the caller backs off for `retry_after`.
        E::UploadBusy { .. } => "upload_busy",
        // A typed `429 rate_limited`: generic server rate limit distinct from `upload_busy`.
        E::RateLimited { .. } => "rate_limited",
    }
}
/// The `Retry-After` the server stated for an `upload_busy` or `rate_limited` denial, in whole
/// milliseconds. Only those typed denials carry one across the IPC boundary (a generic `rate_limited`
/// refusal is not an upload-slot cooldown); `None` omits the field so every other error envelope stays
/// byte for byte what it was.
fn retry_after_ms(err: &anyhow::Error) -> Option<u64> {
    let ms = |d: std::time::Duration| Some(u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let remote = |r: &ssync_net::RemoteError| match r {
        ssync_net::RemoteError::RateLimited {
            code,
            retry_after: Some(d),
        } if code == "upload_busy" || code == "rate_limited" => ms(*d),
        _ => None,
    };
    if let Some(
        E::UploadBusy {
            retry_after: Some(d),
        }
        | E::RateLimited {
            retry_after: Some(d),
        },
    ) = err.downcast_ref::<E>()
    {
        return ms(*d);
    }
    match err.downcast_ref::<W>() {
        Some(W::Remote(r)) | Some(W::UnconfirmedCreate { cause: r, .. }) => remote(r),
        _ => err
            .downcast_ref::<ssync_net::RemoteError>()
            .and_then(remote),
    }
}
fn format(e: &ssync_format::Error) -> &'static str {
    use ssync_format::Error::*;
    match e {
        WrongPassword | WrongRecoveryKey => core(&E::WrongPassword),
        InvalidRecoveryText => "invalid_argument",
        _ => "corrupt",
    }
}
fn remote(e: &ssync_net::RemoteError) -> &'static str {
    match e {
        ssync_net::RemoteError::PreconditionFailed => core(&E::Cancelled),
        _ => core(&e.clone().into()),
    }
}
fn io(e: &std::io::Error) -> &'static str {
    match e.kind() {
        std::io::ErrorKind::NotFound => "not_found",
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded => "no_space",
        _ => "io",
    }
}
pub fn forbidden(err: &anyhow::Error) -> bool {
    use ssync_net::RemoteError::Forbidden;
    err.chain().any(|e| {
        matches!(e.downcast_ref::<ssync_net::RemoteError>(), Some(Forbidden))
            || matches!(e.downcast_ref::<W>(), Some(W::Remote(Forbidden)))
            || matches!(e.downcast_ref::<E>(), Some(E::Protocol(m)) if m.eq_ignore_ascii_case("forbidden"))
            || matches!(e.downcast_ref::<Code>(), Some(Code("forbidden")))
    })
}
pub fn safe(err: &anyhow::Error) -> Value {
    if forbidden(err) {
        return json!({"code":Code::FORBIDDEN.0,"message":"This token is read-only; write operations are not permitted."});
    }
    let code = if let Some(e) = err.downcast_ref::<Code>() {
        e.0
    } else if let Some(e) = err.downcast_ref::<E>() {
        core(e)
    } else if let Some(e) = err.downcast_ref::<ssync_format::Error>() {
        format(e)
    } else if let Some(e) = err.downcast_ref::<ssync_net::RemoteError>() {
        remote(e)
    } else if let Some(e) = err.downcast_ref::<W>() {
        match e {
            W::Corrupt => "corrupt",
            W::AlreadyInitialized | W::NotEmpty | W::Argument(_) => "invalid_argument",
            W::NotInitialized => "not_found",
            W::Remote(e) | W::UnconfirmedCreate { cause: e, .. } => remote(e),
            W::Format(e) => format(e),
            W::Io(e) => io(e),
            _ => "io",
        }
    } else if let Some(e) = err.downcast_ref::<std::io::Error>() {
        io(e)
    } else {
        "internal"
    };
    let mut out = json!({"code":code,"message":code.replace('_'," ")});
    if let Some(ms) = retry_after_ms(err) {
        out["retry_after_ms"] = json!(ms);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forbidden_across_error_boundaries() {
        use ssync_net::RemoteError::Forbidden;
        for err in [
            anyhow::Error::from(Forbidden),
            W::Remote(Forbidden).into(),
            E::Protocol("ForBidDen".into()).into(),
            Code::FORBIDDEN.into(),
        ] {
            let err = err.context("sensitive context must not reach IPC");
            assert_eq!(
                safe(&err),
                json!({"code":"forbidden","message":"This token is read-only; write operations are not permitted."})
            );
        }
        assert!(!forbidden(
            &E::Protocol("unexpected forbidden response".into()).into()
        ));
    }

    #[test]
    fn upload_busy_is_typed_and_carries_retry_after() {
        use std::time::Duration;
        // The durable driver hands the Core error straight to the IPC boundary.
        assert_eq!(
            safe(
                &E::UploadBusy {
                    retry_after: Some(Duration::from_millis(1500))
                }
                .into()
            ),
            json!({"code":"upload_busy","message":"upload busy","retry_after_ms":1500})
        );
        // No Retry-After on the wire: typed code, no field, no invented delay.
        assert_eq!(
            safe(&E::UploadBusy { retry_after: None }.into()),
            json!({"code":"upload_busy","message":"upload busy"})
        );
        // Context on the way up must neither hide the typed code nor leak into the envelope.
        let err: anyhow::Error = E::UploadBusy {
            retry_after: Some(Duration::from_secs(2)),
        }
        .into();
        let err = err.context("sensitive context must not reach IPC");
        assert_eq!(
            safe(&err),
            json!({"code":"upload_busy","message":"upload busy","retry_after_ms":2000})
        );
    }

    #[test]
    fn retry_after_milliseconds_saturate_instead_of_wrapping() {
        let e: anyhow::Error = E::UploadBusy {
            retry_after: Some(std::time::Duration::MAX),
        }
        .into();
        assert_eq!(safe(&e)["retry_after_ms"], u64::MAX);
    }

    #[test]
    fn upload_busy_crosses_the_writer_and_remote_boundaries() {
        use ssync_net::RemoteError::RateLimited;
        use std::time::Duration;
        let busy = RateLimited {
            code: "upload_busy".into(),
            retry_after: Some(Duration::from_secs(1)),
        };
        let expected = json!({"code":"upload_busy","message":"upload busy","retry_after_ms":1000});
        // Legacy one-shot uploads surface the writer's remote error.
        assert_eq!(safe(&W::Remote(busy.clone()).into()), expected);
        assert_eq!(safe(&busy.clone().into()), expected);
        assert_eq!(safe(&E::from(busy.clone()).into()), expected);
        // A plain `429 rate_limited` (request budget) maps to its own typed error with Retry-After.
        let limited = RateLimited {
            code: "rate_limited".into(),
            retry_after: Some(Duration::from_secs(1)),
        };
        assert_eq!(
            safe(&W::Remote(limited).into()),
            json!({"code":"rate_limited","message":"rate limited","retry_after_ms":1000})
        );
        let limited_no_delay = RateLimited {
            code: "rate_limited".into(),
            retry_after: None,
        };
        assert_eq!(
            safe(&W::Remote(limited_no_delay).into()),
            json!({"code":"rate_limited","message":"rate limited"})
        );
    }
}
