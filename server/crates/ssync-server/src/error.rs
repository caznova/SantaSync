use std::io;

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;

pub(crate) type Result<T> = std::result::Result<T, Error>;

#[derive(Clone)]
pub(crate) struct FaultCause(pub String);

#[derive(Clone)]
pub(crate) struct RateLimitFault;

#[derive(Debug)]
pub(crate) enum Error {
    Bad(&'static str),
    Unauthorized,
    Forbidden,
    NotFound,
    Conflict,
    HeadMismatch(u64),
    LengthRequired,
    Precondition,
    TooLarge,
    Range(u64),
    /// Pre-decision overload reply: the request never entered a storage
    /// decision. `close` marks denial-budget exhaustion (connection close).
    RateLimited {
        retry_after: u64,
        close: bool,
    },
    /// In-flight mutation-body budget exhausted.
    UploadBusy,
    /// The vault's logical quota would be exceeded.
    InsufficientStorage,
    /// Mutation-body receive wall clock exceeded (limits enabled).
    RequestTimeout,
    HashMismatch,
    DamagedHeader(u64),
    JournalFenced(u64),
    JournalRead {
        offset: u64,
        kind: io::ErrorKind,
    },
    BlobMark(io::ErrorKind),
    Internal,
    Io(io::ErrorKind),
    /// Flexible strict envelope: `(status, code, message)` for GC/checkpoint.
    Envelope(StatusCode, &'static str, &'static str),
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e.kind())
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        use StatusCode as S;
        // Only enum discriminants, never Display strings from external errors
        // (which may contain SQL arguments, paths or request data).
        let cause = match &self {
            Self::BlobMark(k) => Some(format!("cannot mark damaged blob: {k}")),
            Self::Io(k) => Some(format!("I/O: {k}")),
            Self::JournalRead { offset, kind } => {
                Some(format!("journal at offset {offset}: {kind}"))
            }
            Self::DamagedHeader(offset) => Some(format!(
                "stored vault header ETag mismatch: journal at offset {offset}"
            )),
            Self::JournalFenced(offset) => Some(format!(
                "journal at offset {offset} is damaged; stop and check the service"
            )),
            Self::InsufficientStorage => Some("quota".to_owned()),
            Self::Internal => Some("internal worker or storage invariant failure".to_owned()),
            _ => None,
        };
        let (status, code, msg) = match self {
            Self::Bad(msg) => (S::BAD_REQUEST, "bad_request", msg),
            Self::RateLimited { .. } => (
                S::TOO_MANY_REQUESTS,
                "rate_limited",
                "Request budget exhausted; retry later",
            ),
            Self::UploadBusy => (
                S::TOO_MANY_REQUESTS,
                "upload_busy",
                "Too many concurrent uploads; retry later",
            ),
            Self::RequestTimeout => (
                S::REQUEST_TIMEOUT,
                "request_timeout",
                "Mutation body receive window exceeded",
            ),
            Self::Unauthorized => (
                S::UNAUTHORIZED,
                "unauthorized",
                "Valid bearer token required",
            ),
            Self::Forbidden => (
                S::FORBIDDEN,
                "forbidden",
                "Credential is not permitted for this operation",
            ),
            Self::NotFound => (S::NOT_FOUND, "not_found", "Resource not found"),
            Self::Conflict => (
                S::CONFLICT,
                "record_id_conflict",
                "Record ID already has different bytes",
            ),
            Self::HeadMismatch(_) => (S::CONFLICT, "head_mismatch", "Log head changed"),
            Self::LengthRequired => (
                S::LENGTH_REQUIRED,
                "length_required",
                "Content-Length required",
            ),
            Self::Precondition => (
                S::PRECONDITION_FAILED,
                "precondition_failed",
                "Vault header precondition failed",
            ),
            Self::TooLarge => (
                S::PAYLOAD_TOO_LARGE,
                "too_large",
                "Request exceeds endpoint size limit",
            ),
            Self::Range(_) => (
                S::RANGE_NOT_SATISFIABLE,
                "range_not_satisfiable",
                "Invalid or unsatisfiable byte range",
            ),
            Self::HashMismatch => (
                S::UNPROCESSABLE_ENTITY,
                "hash_mismatch",
                "Blob hash does not match its ID",
            ),
            Self::Io(io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded) => (
                S::INSUFFICIENT_STORAGE,
                "insufficient_storage",
                "Storage full",
            ),
            Self::InsufficientStorage => (
                S::INSUFFICIENT_STORAGE,
                "insufficient_storage",
                "Vault quota exceeded",
            ),
            Self::Envelope(status, code, msg) => (status, code, msg),
            Self::BlobMark(_)
            | Self::DamagedHeader(_)
            | Self::JournalFenced(_)
            | Self::JournalRead { .. }
            | Self::Internal
            | Self::Io(_) => (
                S::INTERNAL_SERVER_ERROR,
                "internal",
                "Storage or server error",
            ),
        };
        let mut body = json!({"error":{"code":code,"message":msg}});
        if let Self::HeadMismatch(head) = self {
            body["head"] = head.into();
        }
        let mut response = (status, Json(body)).into_response();
        if let Self::RateLimited { retry_after, close } = &self {
            response.headers_mut().insert(
                "retry-after",
                retry_after.max(&1).to_string().parse().expect("numeric"),
            );
            if *close {
                response
                    .headers_mut()
                    .insert("connection", "close".parse().expect("static"));
            }
        }
        if let Self::UploadBusy = &self {
            response
                .headers_mut()
                .insert("retry-after", "1".parse().expect("numeric"));
            response
                .headers_mut()
                .insert("connection", "close".parse().expect("static"));
        }
        if let Self::RequestTimeout = &self {
            // The body was not fully received; the connection cannot be
            // reused, so signal close explicitly.
            response
                .headers_mut()
                .insert("connection", "close".parse().expect("static"));
        }
        if matches!(self, Self::JournalFenced(_)) {
            response.extensions_mut().insert(RateLimitFault);
        }
        if let Some(cause) = cause {
            response.extensions_mut().insert(FaultCause(cause));
        }
        if let Self::Range(len) = self {
            response.headers_mut().insert(
                "content-range",
                format!("bytes */{len}").parse().expect("numeric range"),
            );
        }
        response
    }
}
