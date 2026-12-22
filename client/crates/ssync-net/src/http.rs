use crate::{object::Object, *};
use serde::{Deserialize, de::DeserializeOwned};
use std::{
    io::{self, Read},
    time::Duration,
};
use ureq::{
    Agent,
    http::{HeaderValue, Method, Request, Response, header},
};

mod field;
mod h2;
mod message;
mod socket;
use message::{Body, Framing};
use std::collections::HashMap;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicUsize, Ordering},
};

type Reply<'a> = Response<Body<'a>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation<'a> {
    Read, // stats, vault and log reads
    GetBlob(&'a BlobId),
    HeadBlob,
    Missing,
    BatchPut,
    BatchFetch,
    PutBlob(&'a BlobId),
    CreateVault(&'a [u8]),
    ReplaceVault(&'a [u8]),
    Append(Option<u64>),
    // Storage extensions (wire contract): capability discovery, checkpoint
    // cache, GC plan namespace. No sweep operation exists on the client.
    Features,
    GetCheckpoint,
    PutCheckpoint(&'a [u8]),
    GcCreate,
    GcMarks,
    GcSeal,
    GcStatus,
    GcCandidates,
    GcSweep,
    // Device registry (wire contract): listing, pairing lifecycle and revocation.
    DeviceList,
    DevicePair,
    DeviceClaim,
    DeviceRevoke,
    // Managed store (wire contract §11): staging reservations, the explicit
    // abort, the history log's append and bounded replay, the verified
    // retained read and the sealed sweep. The client never releases a
    // reservation except by its own explicit abort and never seals without
    // the caller's confirmation.
    ManagedStatus,
    ManagedReserve,
    ManagedStage,
    ManagedRenew,
    ManagedAdmit,
    ManagedAbort,
    ManagedAppend,
    /// The retained read carries the content id it must hash to.
    ManagedRetained(&'a BlobId),
    ManagedSweepSeal,
    ManagedSweepReclaim,
}
const BATCH: &str = "application/vnd.ssync.blob-batch";
const JSON: &str = "application/json";
const BINARY: &str = "application/octet-stream";
const FRAMES: &str = "application/vnd.ssync.log-frames";
const JSON_LIMIT: u64 = 1024 * 1024;
/// Upper bound on a `Retry-After` delay the client will honor.
const MAX_RETRY_AFTER_S: u64 = 3600;
const MAX_IDLE_AGE: Duration = Duration::from_secs(15);
// Leave transport headroom beyond the protocol's maximum 60s long poll.
const READ_TIMEOUT: Duration = Duration::from_secs(75);

fn admission_for_scope(base: &str, bearer: &HeaderValue) -> Arc<crate::UploadAdmission> {
    // Strong ownership is intentional: the deadline must survive every
    // HttpRemote/session/transport being dropped. Entries retain only a scope
    // digest and the monotonic deadline, never URL credentials or transports.
    static SCOPES: OnceLock<std::sync::Mutex<HashMap<[u8; 32], Arc<crate::UploadAdmission>>>> =
        OnceLock::new();
    let mut key = blake3::Hasher::new();
    key.update(b"ssync-upload-admission-scope-v1\0");
    key.update(base.as_bytes());
    key.update(b"\0");
    key.update(bearer.as_bytes());
    let id = *key.finalize().as_bytes();
    let scopes = SCOPES.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut scopes = scopes.lock().unwrap();
    scopes.retain(|_, admission| {
        // Keep a shared identity while any remote can publish/observe it, or
        // while its deadline is live after the last remote has gone away.
        admission.retain_in_registry()
    });
    scopes
        .entry(id)
        .or_insert_with(|| Arc::new(crate::UploadAdmission::default()))
        .clone()
}

/// Blocking HTTP client (HTTP/1.1, TLS ALPN, or opt-in prior-knowledge h2c). Clones share a connection pool. Does not follow redirects.
#[derive(Clone)]
pub struct HttpRemote {
    pool: Arc<socket::Pool>,
    base: crate::address::ServerAddress,
    h2c: bool,
    bearer: HeaderValue,
    device: Option<HeaderValue>,
    // Zero until a validated stats response establishes this endpoint's read limit.
    blob_read_limit: Arc<AtomicUsize>,
    upload_admission: Arc<crate::UploadAdmission>,
}

fn invalid(msg: &'static str) -> RemoteError {
    RemoteError::BadRequest(msg.into())
}
fn protocol(msg: &'static str) -> RemoteError {
    RemoteError::Protocol(msg.into())
}

// Never display the URL, request/response headers, body, or nested HTTP errors. In
// particular, an untrusted server could echo Authorization in its JSON error message.
fn transport(err: ureq::Error) -> RemoteError {
    use ureq::Error::*;
    match err {
        Protocol(_)
        | BodyExceedsLimit(_)
        | LargeResponseHeader(..)
        | TooManyRedirects
        | RedirectFailed => protocol("invalid HTTP response"),
        Timeout(_) => RemoteError::Network("request timed out".into()),
        _ => RemoteError::Network("request did not complete".into()),
    }
}

fn read_error(err: io::Error) -> RemoteError {
    if err.kind() == io::ErrorKind::InvalidData {
        protocol("invalid HTTP framing")
    } else {
        transport(err.into())
    }
}

impl HttpRemote {
    /// Records the single-blob ceiling this endpoint advertised. `blob_16m_framed`
    /// selects the revision-3 framed maximum; anything else keeps the legacy cap.
    fn record_caps(&self, caps: &[String]) {
        let limit = if caps.iter().any(|c| c == "blob_16m_framed") {
            MAX_BLOB_BYTES_FRAMED
        } else {
            MAX_BLOB_BYTES
        };
        self.blob_read_limit.store(limit, Ordering::Relaxed);
    }
    /// Largest blob this endpoint accepts or serves. Until a validated stats or
    /// health reply establishes the negotiated limit, the legacy v1 ceiling applies.
    fn max_blob(&self) -> usize {
        match self.blob_read_limit.load(Ordering::Relaxed) {
            0 => MAX_BLOB_BYTES,
            limit => limit,
        }
    }

    /// `server_url` is the server origin (optionally a deployment prefix or the /v1 base).
    pub fn new(server_url: &str, token: &str) -> RemoteResult<Self> {
        Self::with_timeouts(server_url, token, Duration::from_secs(10), READ_TIMEOUT)
    }

    /// `POST /v1/devices/pairings/claim`. The claim is unauthenticated: no
    /// `Authorization` header is ever sent, whatever token this transport holds.
    pub fn claim_device_pairing(
        server_url: &str,
        pairing_code: &str,
        device_name: &str,
    ) -> RemoteResult<ClaimedDeviceCredentials> {
        let http = Self::new(server_url, "ssync-unauthenticated-pairing-claim")?;
        let body = serde_json::json!({"pairing_code": pairing_code, "device_name": device_name})
            .to_string();
        let req = Request::post(http.base.endpoint("/devices/pairings/claim")?)
            .header(header::CONTENT_TYPE, JSON);
        http.run(Operation::DeviceClaim, req, body.as_bytes(), |resp| {
            json_body(resp)
        })
    }
    /// The read timeout also applies while waiting for long-poll response headers.
    pub fn with_timeouts(
        server_url: &str,
        token: &str,
        connect: Duration,
        read: Duration,
    ) -> RemoteResult<Self> {
        Self::with_idle_limit(server_url, token, connect, read, MAX_IDLE_AGE)
    }

    /// Like `with_timeouts`, with an optionally shorter idle limit for transport tests.
    #[doc(hidden)]
    pub fn with_idle_limit(
        server_url: &str,
        token: &str,
        connect: Duration,
        read: Duration,
        idle: Duration,
    ) -> RemoteResult<Self> {
        let base = crate::address::ServerAddress::parse(server_url)?;
        if server_url.contains(token) || base.normalized().contains(token) {
            return Err(invalid("invalid server URL"));
        }
        if token.len() < 32
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err(invalid("invalid bearer token"));
        }
        let mut bearer = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| invalid("invalid bearer token"))?;
        bearer.set_sensitive(true);
        let config = Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .max_idle_age(idle.min(MAX_IDLE_AGE))
            .proxy(None)
            // Includes the body, even if every individual socket operation progresses.
            // Leave room for a full 256 MiB page on a slow mobile connection.
            .timeout_global(Some(Duration::from_secs(60 * 60)))
            .timeout_connect(Some(connect))
            .timeout_resolve(Some(connect))
            .timeout_recv_response(Some(read))
            .timeout_per_read(Some(read))
            .timeout_per_write(Some(read))
            .build();
        let upload_admission = admission_for_scope(&base.admission_scope(), &bearer);
        Ok(Self {
            pool: Arc::new(socket::Pool::new(config)),
            base,
            bearer,
            h2c: false,
            device: None,
            blob_read_limit: Arc::default(),
            upload_admission,
        })
    }
    pub fn with_interrupt(mut self, stop: Arc<crate::TransportInterrupt>) -> Self {
        let existing_mtls = self.pool.mtls_identity();
        let mut pool = socket::Pool::with_mtls(self.pool.config.clone(), existing_mtls)
            .expect("previously validated mTLS identity");
        pool.stop = Some(stop);
        self.pool = Arc::new(pool);
        self
    }

    /// Attach or clear an explicit mTLS client identity on this client pool.
    /// Hosts outside `identity`'s host pattern list (or all non-mTLS / cleartext
    /// HTTP hosts) remain completely accessible via standard no-client-auth transport.
    pub fn with_mtls_identity(
        mut self,
        identity: Option<crate::MtlsClientIdentity>,
    ) -> RemoteResult<Self> {
        let stop = self.pool.stop.clone();
        let mut pool = socket::Pool::with_mtls(self.pool.config.clone(), identity)?;
        pool.stop = stop;
        self.pool = Arc::new(pool);
        Ok(self)
    }
    /// Canonical base (including `/v1`) used to build requests. Persist and display
    /// this validated address rather than the caller's original spelling.
    pub fn normalized_url(&self) -> String {
        self.base.normalized()
    }
    /// Opt in to HTTP/2 prior knowledge on cleartext origins. HTTPS always uses ALPN.
    pub fn with_h2c(mut self, enabled: bool) -> Self {
        self.h2c = enabled;
        self
    }
    /// Test-only observation of whether explicit prior-knowledge HTTP/2 is selected.
    /// Compiled out of production builds unless `async-fixture` is enabled.
    #[cfg(feature = "async-fixture")]
    pub fn strict_h2c(&self) -> bool {
        self.h2c
    }
    pub fn with_device(mut self, device: &str) -> RemoteResult<Self> {
        if !(1..=64).contains(&device.len())
            || !device
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(invalid("invalid device label"));
        }
        self.device =
            Some(HeaderValue::from_str(device).map_err(|_| invalid("invalid device label"))?);
        Ok(self)
    }
    fn request(&self, method: Method, path: &str) -> RemoteResult<ureq::http::request::Builder> {
        let mut req = Request::builder()
            .method(method)
            .uri(self.base.endpoint(path)?)
            .header(header::AUTHORIZATION, self.bearer.clone())
            .header(header::ACCEPT_ENCODING, "identity");
        if let Some(d) = &self.device {
            req = req.header("x-ssync-device", d);
        }
        Ok(req)
    }
    /// Only this boundary turns an HTTP reply into an acknowledgement or a refusal.
    /// A success status is not enough: `decode` must consume and validate its representation.
    fn run<T>(
        &self,
        op: Operation,
        req: ureq::http::request::Builder,
        body: &[u8],
        decode: impl FnOnce(&mut Reply) -> RemoteResult<T>,
    ) -> RemoteResult<T> {
        let req = req
            .body(body)
            .map_err(|_| invalid("invalid HTTP request"))?;
        let unusable = |e| {
            if matches!(op, Operation::CreateVault(_) | Operation::ReplaceVault(_)) {
                RemoteError::Network("vault write not confirmed".into())
            } else {
                e
            }
        };
        let config = &self.pool.config;
        let header_timeout = config
            .timeouts()
            .recv_response
            .expect("configured header timeout");
        loop {
            match self
                .pool
                .route(req.uri(), self.h2c)
                .map_err(transport)
                .map_err(unusable)?
            {
                socket::Route::Two(session) => {
                    let Some(mut resp) = session
                        .exchange(
                            &req,
                            header_timeout,
                            config
                                .timeout_per_write()
                                .unwrap_or(config.timeouts().global.unwrap()),
                            config.timeouts().global.unwrap(),
                        )
                        .map_err(unusable)?
                    else {
                        continue;
                    };
                    return self.classify(op, &mut resp, decode).map_err(unusable)?;
                }
                socket::Route::One(socket) => {
                    let head = message::request_head(&req).map_err(read_error)?;
                    let Some((mut socket, sent)) = self
                        .pool
                        .try_send(*socket, &head, body)
                        .map_err(read_error)
                        .map_err(unusable)?
                    else {
                        continue;
                    };
                    let mut resp = message::receive(
                        &mut socket,
                        req.method() == Method::HEAD,
                        config.max_response_header_size(),
                        header_timeout,
                    )
                    .map_err(unusable)?;
                    if sent.is_err()
                        && !(resp.status().is_client_error() || resp.status().is_server_error())
                    {
                        return Err(unusable(RemoteError::Network(
                            "upload did not finish".into(),
                        )));
                    }
                    let classified = self.classify(op, &mut resp, decode).map_err(unusable)?;
                    if sent.is_ok()
                        && resp.body().framing != Framing::Close
                        && !resp.headers().get_all(header::CONNECTION).iter().any(|v| {
                            v.as_bytes()
                                .split(|&b| b == b',')
                                .any(|t| t.trim_ascii().eq_ignore_ascii_case(b"close"))
                        })
                    {
                        self.pool.recycle(socket)
                    }
                    return classified;
                }
            }
        }
    }
    fn classify<T>(
        &self,
        op: Operation,
        resp: &mut Reply,
        decode: impl FnOnce(&mut Reply) -> RemoteResult<T>,
    ) -> RemoteResult<RemoteResult<T>> {
        use Operation::*;
        validate_put_validator(op, resp)?;
        let status = resp.status().as_u16();
        let classified = match (op, status) {
            (CreateVault(_), 201)
            | (PutBlob(_) | Append(_), 200 | 201)
            |             (BatchPut | BatchFetch, 200)
            | (DeviceList | DeviceClaim | DeviceRevoke, 200)
            | (ReplaceVault(_) | Missing | GetBlob(_) | HeadBlob | Read, 200)
            | (Features | GetCheckpoint | GcStatus | GcCandidates | GcSeal | GcSweep, 200)
            |             (PutCheckpoint(_) | GcCreate | GcMarks | DevicePair, 200 | 201)
            | (ManagedStatus | ManagedRenew | ManagedAbort | ManagedSweepSeal, 200)
            | (
                ManagedReserve | ManagedStage | ManagedAdmit | ManagedAppend
                | ManagedSweepReclaim,
                200 | 201,
            )
            | (ManagedRetained(_), 200) => decode(resp).map(Ok),
            // The managed ledger, sweep and log caps are typed §11 envelopes
            // (507 insufficient_storage / sweep_full / log_full), definite and
            // authenticated — unlike a v1 server's untyped 5xx. Only a write
            // can fill a ledger, a sweep cap or the bounded log: a read's 5xx
            // stays the generic not-usable failure.
            (ManagedReserve | ManagedStage | ManagedRenew | ManagedAdmit | ManagedAppend
                | ManagedSweepSeal | ManagedSweepReclaim, 507) => refusal(resp, op).map(Err),
            (BatchPut, 507) => refusal(resp, op).and_then(|error| {
                if error == RemoteError::InsufficientStorage {
                    Ok(Err(error))
                } else {
                    Err(protocol("invalid batch upload refusal"))
                }
            }),
            (BatchFetch, 429) => refusal(resp, op).and_then(|error| {
                if matches!(
                    &error,
                    RemoteError::RateLimited {
                        code,
                        retry_after: Some(_),
                    } if code == "rate_limited"
                ) {
                    Ok(Err(error))
                } else {
                    Err(protocol("invalid batch fetch refusal"))
                }
            }),
            (_, 500..=599) => Err(RemoteError::Network("server failure".into())),
            (BatchPut, 408 | 411 | 413 | 422) | (BatchFetch, 411 | 413) | (_, 400 | 401 | 404)
            | (_, 403)
            | (_, 429)
            | (
                PutBlob(_) | Append(_) | CreateVault(_) | ReplaceVault(_) | PutCheckpoint(_)
                | GcCreate | GcMarks | GcSweep,
                408,
            )
            | (Append(_), 409)
            | (PutBlob(_) | Missing | Append(_) | CreateVault(_) | ReplaceVault(_), 411 | 413)
            | (CreateVault(_) | ReplaceVault(_) | PutCheckpoint(_) | GcCreate | GcSweep, 412)
            | (PutCheckpoint(_) | GcCreate | GcMarks | GcSeal | GcSweep, 409 | 411 | 413)
            | (PutBlob(_), 422)
            // Every managed write carries a body, so all of them can time out
            // receiving it and hit the upload framing errors; the sweep routes
            // never hash bytes.
            | (
                ManagedReserve | ManagedRenew | ManagedAbort | ManagedSweepSeal
                | ManagedSweepReclaim,
                408 | 409 | 411 | 413,
            )
            // Stage, admit and append verify the staged bytes again (422).
            | (ManagedStage | ManagedAdmit | ManagedAppend, 408 | 409 | 411 | 413 | 422)
            => refusal(resp, op).map(Err),
            _ => Err(protocol("unexpected HTTP status")),
        }
        .and_then(|result| {
            resp.body_mut()
                .complete()
                .then_some(result)
                .ok_or_else(|| protocol("incomplete reply"))
        });
        if let GetBlob(id) | ManagedRetained(id) = op
            && !matches!(classified, Ok(Ok(_)))
        {
            // Successful bytes are counted from the returned Vec outside retries.
            // A lengthless injected/legacy error is not evidence that bytes arrived.
            record_rejected_body(id, resp.body().bytes_read);
        }
        if matches!(op, BatchFetch) && !matches!(classified, Ok(Ok(_))) {
            record_rejected_batch_body(resp.body().bytes_read as u64);
        }
        let classified = classified?;
        // A rate refusal with a declared delay is a complete answer, not a
        // transport fault: it must never be retried on the connection it came on.
        // Every contractual 429 carries Retry-After, including bodyless HEADs.
        let classified = match classified {
            Err(RemoteError::RateLimited {
                retry_after: None, ..
            }) => Err(protocol("missing Retry-After")),
            classified => classified,
        };
        // Publish upload admission only after the status, envelope/code pairing
        // and Retry-After have all passed protocol validation. Clones and
        // disposable transports still share this endpoint/credential floor.
        if matches!(op, PutBlob(_) | BatchPut)
            && let Err(RemoteError::RateLimited {
                code,
                retry_after: Some(delay),
            }) = &classified
        {
            self.upload_admission.record_refusal(code, *delay);
        }
        Ok(classified)
    }
    fn write_vault(&self, op: Operation, b: &[u8], condition: (&str, &str)) -> RemoteResult<()> {
        let req = self
            .request(Method::PUT, "/vault")?
            .header(condition.0, condition.1)
            .header(header::CONTENT_TYPE, BINARY);
        self.run(op, req, b, put_ack)
    }
    fn get<T>(
        &self,
        op: Operation,
        path: &str,
        decode: impl FnOnce(&mut Reply) -> RemoteResult<T>,
    ) -> RemoteResult<T> {
        self.run(op, self.request(Method::GET, path)?, &[], decode)
    }
    fn seq(&self, path: &str) -> RemoteResult<u64> {
        self.get(
            Operation::Read,
            path,
            |resp| Ok(json_body::<Seq>(resp)?.seq),
        )
    }
    /// Same origin, `/v2` namespace (the GC plan routes). A deployment prefix
    /// carries over: only the trailing version segment changes.
    fn request_v2(&self, method: Method, path: &str) -> RemoteResult<ureq::http::request::Builder> {
        let mut req = Request::builder()
            .method(method)
            .uri(self.base.endpoint_v2(path)?)
            .header(header::AUTHORIZATION, self.bearer.clone())
            .header(header::ACCEPT_ENCODING, "identity");
        if let Some(d) = &self.device {
            req = req.header("x-ssync-device", d);
        }
        Ok(req)
    }
}

fn bytes(resp: &mut Reply, limit: u64) -> RemoteResult<Vec<u8>> {
    let mut out = match resp.body().framing {
        Framing::Length(n) => Vec::with_capacity(n.min(limit + 1) as usize),
        _ => Vec::new(),
    };
    resp.body_mut()
        .take(limit + 1)
        .read_to_end(&mut out)
        .map_err(read_error)?;
    if out.len() as u64 > limit {
        return Err(protocol("response too large"));
    }
    Ok(out)
}
fn validate_reply_framing<B>(resp: &Response<B>) -> RemoteResult<Framing> {
    if resp.version() == ureq::http::Version::HTTP_2
        && resp.headers().contains_key(header::TRANSFER_ENCODING)
    {
        return Err(protocol("transfer encoding on HTTP/2"));
    }
    if !matches!(
        resp.version(),
        ureq::http::Version::HTTP_11 | ureq::http::Version::HTTP_2
    ) {
        return Err(protocol("unexpected HTTP version"));
    }
    if resp.headers().contains_key(header::TRAILER) {
        return Err(protocol("unexpected Trailer"));
    }
    if resp.headers().contains_key(header::TRANSFER_ENCODING)
        && (resp.headers().contains_key(header::CONTENT_LENGTH)
            || !header_str(resp, "transfer-encoding")?.eq_ignore_ascii_case("chunked"))
    {
        return Err(protocol("unexpected Transfer-Encoding"));
    }
    if resp.headers().contains_key(header::CONTENT_ENCODING)
        && !header_str(resp, "content-encoding")?.eq_ignore_ascii_case("identity")
    {
        return Err(protocol("unexpected Content-Encoding"));
    }
    if resp.headers().contains_key(header::TRANSFER_ENCODING) {
        return Ok(Framing::Chunked);
    }
    let mut length = None;
    for v in resp.headers().get_all(header::CONTENT_LENGTH) {
        for element in v
            .to_str()
            .map_err(|_| protocol("invalid Content-Length"))?
            .split(',')
        {
            let n = decimal(element.trim_matches([' ', '\t']))?;
            if length.replace(n).is_some_and(|prev| prev != n) {
                return Err(protocol("conflicting Content-Length"));
            }
        }
    }
    Ok(length.map_or(Framing::Close, Framing::Length))
}
fn validate_put_validator(op: Operation, resp: &Reply) -> RemoteResult<()> {
    if resp.headers().contains_key(header::ETAG) {
        let expected = match op {
            Operation::CreateVault(b)
            | Operation::ReplaceVault(b)
            | Operation::PutCheckpoint(b) => blake3::hash(b),
            // check_blob verified the supplied id before dispatch.
            Operation::PutBlob(id) => blake3::Hash::from_bytes(*id),
            _ => return Ok(()),
        };
        if etag(resp)? != expected.to_hex().as_str() {
            return Err(protocol("contradictory PUT validator"));
        }
    }
    Ok(())
}
fn put_ack(resp: &mut Reply) -> RemoteResult<()> {
    if resp.body().framing != Framing::Length(0) || header_str(resp, "content-length")? != "0" {
        return Err(protocol("expected an empty acknowledgement"));
    }
    Ok(())
}
fn content_type(resp: &Reply, expected: &str) -> RemoteResult<()> {
    if field::media_type(single_header(resp, "content-type")?.as_bytes(), expected) {
        Ok(())
    } else {
        Err(protocol("unexpected Content-Type"))
    }
}
fn json_body<T: DeserializeOwned>(resp: &mut Reply) -> RemoteResult<T> {
    content_type(resp, JSON)?;
    decode_json(&bytes(resp, JSON_LIMIT)?)
}
fn decode_json<'a, T: Deserialize<'a>>(body: &'a [u8]) -> RemoteResult<T> {
    let text = std::str::from_utf8(body).map_err(|_| protocol("invalid UTF-8 response"))?;
    serde_json::from_str::<Object<T>>(text)
        .map(|obj| obj.0)
        .map_err(|_| protocol("invalid JSON response"))
}
fn header_str<'a, B>(resp: &'a Response<B>, name: &str) -> RemoteResult<&'a str> {
    single_header(resp, name)?
        .to_str()
        .map_err(|_| protocol("invalid response header"))
}
fn single_header<'a, B>(resp: &'a Response<B>, name: &str) -> RemoteResult<&'a HeaderValue> {
    let mut values = resp.headers().get_all(name).iter();
    let s = values
        .next()
        .ok_or_else(|| protocol("missing or invalid response header"))?;
    if values.next().is_some() {
        return Err(protocol("duplicate response header"));
    }
    Ok(s)
}
fn decimal(s: &str) -> RemoteResult<u64> {
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(protocol("invalid integer header"));
    }
    s.parse().map_err(|_| protocol("invalid integer header"))
}
fn etag<B>(resp: &Response<B>) -> RemoteResult<&str> {
    let value = header_str(resp, "etag")?
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .ok_or_else(|| protocol("expected quoted ETag"))?;
    check_etag(value).map_err(|_| protocol("invalid ETag"))?;
    Ok(value)
}
/// A bare 64-lowercase-hex BLAKE3 header value (the checkpoint prefix).
fn hex64(value: &str) -> RemoteResult<[u8; 32]> {
    let raw = hex::decode(value).map_err(|_| protocol("invalid hex header"))?;
    let raw: [u8; 32] = raw.try_into().map_err(|_| protocol("invalid hex header"))?;
    if value
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(raw)
    } else {
        Err(protocol("invalid hex header"))
    }
}
/// A quoted 64-lowercase-hex ETag payload (checkpoint ETag / publication vault ETag).
fn quoted_hex64(resp: &Reply, name: &str) -> RemoteResult<String> {
    let value = header_str(resp, name)?
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .ok_or_else(|| protocol("expected quoted header"))?;
    check_etag(value).map_err(|_| protocol("invalid header digest"))?;
    Ok(value.to_owned())
}
fn features(resp: &mut Reply) -> RemoteResult<StorageFeatures> {
    let f: FeaturesJson = json_body(resp)?;
    let checkpoint = match f.checkpoint {
        None => false,
        Some(1) => true,
        Some(_) => return Err(protocol("unknown checkpoint feature")),
    };
    let max = f.max_checkpoint_bytes;
    if max.is_some_and(|n| n == 0 || n > MAX_CHECKPOINT_BYTES as u64) {
        return Err(protocol("invalid checkpoint size limit"));
    }
    if !checkpoint && max.is_some() {
        return Err(protocol("checkpoint size limit without checkpoint"));
    }
    let gc = match f.gc.as_deref() {
        None => None,
        Some("plan") => Some(GcMode::Plan),
        Some("sweep") => Some(GcMode::Sweep),
        Some(_) => return Err(protocol("unknown gc feature")),
    };
    Ok(StorageFeatures {
        checkpoint,
        max_checkpoint_bytes: max,
        gc,
    })
}
fn checkpoint_headers(resp: &Reply) -> RemoteResult<(String, u64, String, [u8; 32])> {
    let etag = quoted_hex64(resp, "etag")?;
    let vault_etag = quoted_hex64(resp, "x-ssync-vault-etag")?;
    let seq = decimal(header_str(resp, "x-ssync-checkpoint-seq")?)?;
    if seq == 0 {
        return Err(protocol("invalid checkpoint sequence"));
    }
    let prefix = hex64(header_str(resp, "x-ssync-prefix")?)?;
    Ok((etag, seq, vault_etag, prefix))
}
fn gc_status(resp: &mut Reply, plan: &str) -> RemoteResult<GcStatus> {
    let s: GcStatusJson = json_body(resp)?;
    if let Some(d) = &s.manifest_digest {
        check_etag(d).map_err(|_| protocol("invalid manifest digest"))?;
    }
    Ok(GcStatus {
        plan: plan.to_owned(),
        state: s.state,
        head: s.head,
        epoch: s.epoch,
        marked_ids: s.marked_ids,
        candidate_ids: s.candidate_ids,
        candidate_bytes: s.candidate_bytes,
        sweepable: s.sweepable,
        reason: s.reason,
        not_before: s.not_before,
        expires_at: s.expires_at,
        manifest_digest: s.manifest_digest,
    })
}
fn gc_plan(resp: &mut Reply) -> RemoteResult<GcPlanStarted> {
    let p: GcPlanJson = json_body(resp)?;
    check_plan_id(&p.plan).map_err(|_| protocol("invalid plan id"))?;
    if p.epoch == 0 {
        return Err(protocol("invalid plan epoch"));
    }
    Ok(GcPlanStarted {
        plan: p.plan,
        state: p.state,
        epoch: p.epoch,
        expires_at: p.expires_at,
    })
}
fn gc_candidates(resp: &mut Reply, limit: u32) -> RemoteResult<GcCandidatesPage> {
    let c: GcCandidatesJson = json_body(resp)?;
    if c.items.len() > limit as usize {
        return Err(protocol("candidates page over limit"));
    }
    let mut items = Vec::with_capacity(c.items.len());
    for item in c.items {
        hex64(&item.id).map_err(|_| protocol("invalid candidate id"))?;
        items.push((item.id, item.bytes));
    }
    if let Some(next) = &c.next {
        hex64(next).map_err(|_| protocol("invalid candidate cursor"))?;
    }
    Ok(GcCandidatesPage {
        items,
        next: c.next,
    })
}
fn next_frame_must_fit(
    response_len: usize,
    items: &[BatchFetchItem],
    next: BlobId,
    max: usize,
) -> bool {
    // Only a duplicate has a known payload length (zero for a missing blob).
    let payload_bound = items
        .iter()
        .find(|item| item.id == next)
        .map_or(max, |item| item.bytes.as_ref().map_or(0, Vec::len));
    (MAX_BATCH_FETCH_RESPONSE_BYTES - response_len)
        .checked_sub(BATCH_FETCH_FRAME_BYTES)
        .is_some_and(|room| payload_bound <= room)
}
fn decode_fetch(resp: &mut Reply, ids: &[BlobId], max: usize) -> RemoteResult<BatchFetchResult> {
    content_type(resp, BATCH)?;
    let count = decimal(header_str(resp, "x-ssync-batch-returned")?)?;
    if count == 0 || count > ids.len() as u64 {
        return Err(protocol("invalid returned count"));
    }
    let truncated = count < ids.len() as u64;
    if resp.headers().contains_key("x-ssync-batch-truncated") != truncated
        || (truncated && header_str(resp, "x-ssync-batch-truncated")? != "true")
    {
        return Err(protocol("invalid truncation flag"));
    }
    if !matches!(resp.body().framing,Framing::Length(n) if n<=MAX_BATCH_FETCH_RESPONSE_BYTES as u64)
    {
        return Err(protocol("invalid batch response size"));
    }
    let wire = bytes(resp, MAX_BATCH_FETCH_RESPONSE_BYTES as u64)?;
    let mut remaining = wire.as_slice();
    let mut items = Vec::new();
    for &id in &ids[..count as usize] {
        let (header, rest) = remaining
            .split_at_checked(BATCH_FETCH_FRAME_BYTES)
            .ok_or_else(|| protocol("partial batch frame"))?;
        if header[1..33] != id {
            return Err(protocol("unexpected batch id"));
        }
        let len = u32::from_be_bytes(header[33..].try_into().unwrap()) as usize;
        let (b, rest) = rest
            .split_at_checked(len)
            .ok_or_else(|| protocol("partial batch payload"))?;
        let bytes = match header[0] {
            0 if (1..=max).contains(&len) => {
                check_hash(&id, b)?;
                Some(b.to_vec())
            }
            1 if len == 0 => None,
            _ => return Err(protocol("invalid batch frame")),
        };
        items.push(BatchFetchItem { id, bytes });
        remaining = rest;
    }
    if !remaining.is_empty() {
        return Err(protocol("trailing batch data"));
    }
    if truncated && next_frame_must_fit(wire.len(), &items, ids[count as usize], max) {
        return Err(protocol("batch prefix did not exhaust response budget"));
    }
    Ok(BatchFetchResult { items, truncated })
}
fn blob_metadata(
    remote: &HttpRemote,
    resp: &Reply,
    id: &BlobId,
    needs_probe: Option<&std::cell::Cell<bool>>,
) -> RemoteResult<u64> {
    content_type(resp, BINARY)?;
    if header_str(resp, "content-length")?.contains(',') {
        return Err(protocol("invalid blob metadata"));
    }
    let Framing::Length(len) = resp.body().framing else {
        return Err(protocol("invalid blob metadata"));
    };
    if !(1..=MAX_FRAMED_BLOB_BYTES as u64).contains(&len)
        || etag(resp)? != hex::encode(id)
        || !header_str(resp, "accept-ranges")?.eq_ignore_ascii_case("bytes")
    {
        return Err(protocol("invalid blob metadata"));
    }
    if len > MAX_BLOB_BYTES as u64 && len > remote.blob_read_limit.load(Ordering::Relaxed) as u64 {
        // Some readers open a fresh endpoint without first requesting stats, and a
        // server can gain the optional capability after this client cached a legacy
        // limit. Signal the caller to probe stats() *after* this response stream is
        // dropped so HTTP/2 (including max_concurrent_streams=1) and HTTP/1.1
        // never dispatch a nested request while holding an active response.
        if let Some(flag) = needs_probe {
            flag.set(true);
        }
        return Err(protocol("invalid blob metadata"));
    }
    Ok(len)
}

/// Parse exactly one whole-second Retry-After value. Invalid or duplicate
/// values are protocol errors, never unlimited or partial backoff hints.
fn retry_after_header(resp: &Reply) -> RemoteResult<Option<Duration>> {
    let mut values = resp.headers().get_all(header::RETRY_AFTER).iter();
    match values.next() {
        None => Ok(None),
        Some(value) => {
            if values.next().is_some() {
                return Err(protocol("duplicate Retry-After"));
            }
            let text = value
                .to_str()
                .map_err(|_| protocol("invalid Retry-After"))?
                .trim_matches([' ', '\t']);
            let seconds: u64 = text
                .bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| text.parse().ok())
                .flatten()
                .ok_or_else(|| protocol("invalid Retry-After"))?;
            Ok(Some(Duration::from_secs(seconds.min(MAX_RETRY_AFTER_S))))
        }
    }
}
fn rate_limited(resp: &Reply, code: &str) -> RemoteResult<RemoteError> {
    Ok(RemoteError::RateLimited {
        code: code.to_owned(),
        retry_after: retry_after_header(resp)?,
    })
}

#[derive(Deserialize)]
struct Envelope {
    error: Object<ErrorCode>,
}
#[derive(Deserialize)]
struct ConflictHead {
    head: u64,
}
#[derive(Deserialize)]
struct ErrorCode {
    code: String,
    #[serde(rename = "message")]
    _message: String,
}
fn refusal(resp: &mut Reply, op: Operation) -> RemoteResult<RemoteError> {
    let status = resp.status().as_u16();
    if op == Operation::HeadBlob {
        return match status {
            400 => Ok(invalid("invalid request")),
            401 => Ok(RemoteError::Unauthorized),
            // A rate refusal on a bodyless HEAD carries the status (and Retry-After) only.
            429 => Ok(rate_limited(resp, "rate_limited")?),
            404 => Ok(RemoteError::NotFound),
            _ => Err(protocol("unexpected HEAD status")),
        };
    }
    // A close-delimited silence may itself be a bare 400. Otherwise let
    // framing establish whether the message is empty on the normal budget.
    let unframed = resp.body().framing == Framing::Close;
    if status == 400 && unframed {
        resp.body_mut().probe_input()?;
    }
    let body = bytes(resp, JSON_LIMIT)?;
    if status == 400 && body.is_empty() {
        return if unframed || resp.body_mut().peer_eof() {
            Ok(invalid("bad request"))
        } else {
            Err(protocol("persistent bare 400"))
        };
    }
    content_type(resp, JSON)?;
    let env: Envelope = decode_json(&body)?;
    Ok(match (status, env.error.0.code.as_str()) {
        (400, "bad_request") => invalid("bad request"),
        (401, "unauthorized") => RemoteError::Unauthorized,
        (403, "forbidden") => RemoteError::Forbidden,
        // A read-only credential's refusal of the checkpoint publication may
        // spell its role in the code; it is the same definite 403.
        (403, "read_only") if matches!(op, Operation::PutCheckpoint(_)) => RemoteError::Forbidden,
        (408, "request_timeout") => RemoteError::RequestTimeout,
        (429, "rate_limited") => rate_limited(resp, "rate_limited")?,
        (429, "upload_busy")
            if matches!(
                op,
                Operation::PutBlob(_)
                    | Operation::BatchPut
                    | Operation::Append(_)
                    | Operation::CreateVault(_)
                    | Operation::ReplaceVault(_)
                    | Operation::PutCheckpoint(_)
                    | Operation::GcCreate
                    | Operation::GcMarks
                    | Operation::GcSeal
                    | Operation::GcSweep
                    | Operation::ManagedReserve
                    | Operation::ManagedStage
                    | Operation::ManagedRenew
                    | Operation::ManagedAdmit
                    | Operation::ManagedAbort
                    | Operation::ManagedAppend
                    | Operation::ManagedSweepSeal
                    | Operation::ManagedSweepReclaim
            ) =>
        {
            rate_limited(resp, "upload_busy")?
        }
        (404, "not_found" | "unknown_plan") => RemoteError::NotFound,
        (409, "record_id_conflict") => RemoteError::RecordIdConflict,
        (409, "head_mismatch") => {
            // Only this envelope knows `head`; all others ignore even repetitions.
            let ConflictHead { head } = decode_json(&body)?;
            // An append that expected exactly the reported head cannot have
            // been refused for head movement: the answer contradicts itself.
            // A plan creation always names the head it asked for, so the
            // server's differing head is the whole content of the reply.
            let trusted = match op {
                Operation::Append(Some(n)) => head != n,
                Operation::GcCreate => true,
                _ => false,
            };
            if !trusted {
                return Err(protocol("contradictory append precondition"));
            }
            RemoteError::HeadMismatch { head }
        }
        (
            409,
            code @ ("page_conflict" | "request_conflict" | "busy" | "sweep_disabled"
            | "unsafe_coverage" | "stale" | "expired" | "incomplete" | "seal_conflict"),
        ) => RemoteError::Conflict(code.to_string()),
        // Typed §11 namespaces: a definite absence under an id (never the
        // legacy unknown-route signal) and the reservation/sweep conflicts.
        // The revised vault adds the history, retained and root namespaces:
        // an unknown entry, request or content id is the same kind of
        // definite, authenticated answer.
        (
            404,
            code @ ("unknown_reservation"
            | "unknown_sweep"
            | "unknown_object"
            | "unknown_entry"
            | "unknown_request"),
        ) => RemoteError::Absent(code.to_string()),
        (
            409,
            code @ ("generation_stale" | "wrong_state" | "target_taken" | "length_mismatch"
            | "retained_conflict" | "sweep_conflict" | "sweep_drift" | "grace_pending"
            | "sweep_expired"),
        ) => RemoteError::Conflict(code.to_string()),
        (507, "insufficient_storage") => RemoteError::InsufficientStorage,
        (507, "sweep_full") => RemoteError::Conflict("sweep_full".to_string()),
        // The bounded history log fails new appends closed at its entry cap
        // and preserves every existing entry — a definite, authenticated
        // refusal that changes nothing.
        (507, "log_full") => RemoteError::Conflict("log_full".to_string()),
        (411, "length_required") => invalid("length required"),
        (412, "precondition_failed") => RemoteError::PreconditionFailed,
        (413, "too_large") => RemoteError::TooLarge,
        (422, "hash_mismatch") => RemoteError::HashMismatch,
        _ => return Err(protocol("unexpected HTTP error code")),
    })
}
#[cfg(test)]
mod batch_boundary_tests {
    use super::*;
    #[test]
    fn duplicate_prefix_bounds_the_next_frame_length() {
        let items = [
            BatchFetchItem {
                id: [1; 32],
                bytes: Some(vec![0]),
            },
            BatchFetchItem {
                id: [2; 32],
                bytes: None,
            },
        ];
        let fits =
            |room, id| next_frame_must_fit(MAX_BATCH_FETCH_RESPONSE_BYTES - room, &items, id, 1024);
        assert!(fits(38, items[0].id));
        assert!(!fits(37, items[0].id));
        assert!(fits(37, items[1].id));
        assert!(!fits(36, items[1].id));
    }

    #[test]
    fn distinct_next_frame_may_use_the_full_blob_limit() {
        let items = [BatchFetchItem {
            id: [0; 32],
            bytes: None,
        }];
        let fits = |room| {
            next_frame_must_fit(MAX_BATCH_FETCH_RESPONSE_BYTES - room, &items, [1; 32], 1024)
        };
        assert!(!fits(37 + 1023));
        assert!(fits(37 + 1024));
    }
}

#[derive(Deserialize)]
struct Seq {
    seq: u64,
}
#[derive(Deserialize)]
struct FeaturesJson {
    checkpoint: Option<u32>,
    #[serde(default)]
    max_checkpoint_bytes: Option<u64>,
    #[serde(default)]
    gc: Option<String>,
}
#[derive(Deserialize)]
struct GcPlanJson {
    plan: String,
    state: String,
    epoch: u64,
    expires_at: u64,
}
#[derive(Deserialize)]
struct GcStatusJson {
    state: String,
    head: u64,
    epoch: u64,
    marked_ids: u64,
    #[serde(default)]
    candidate_ids: Option<u64>,
    #[serde(default)]
    candidate_bytes: Option<u64>,
    sweepable: bool,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    not_before: Option<u64>,
    #[serde(default)]
    expires_at: Option<u64>,
    #[serde(default)]
    manifest_digest: Option<String>,
    #[serde(default)]
    reclaimed_ids: Option<u64>,
    #[serde(default)]
    reclaimed_bytes: Option<u64>,
}
#[derive(Deserialize)]
struct GcCandidatesJson {
    items: Vec<GcCandidateJson>,
    #[serde(default)]
    next: Option<String>,
}
#[derive(Deserialize)]
struct GcCandidateJson {
    id: String,
    bytes: u64,
}
#[derive(Deserialize)]
struct ManagedSummaryJson {
    id: String,
    seq: u64,
    target: String,
    length: u64,
    generation: u64,
    state: String,
    lease: ManagedLeaseJson,
    lease_term_s: u64,
    grace_term_s: u64,
}
#[derive(Deserialize)]
struct ManagedLeaseJson {
    state: String,
    #[serde(default)]
    remaining_s: Option<u64>,
}
#[derive(Deserialize)]
struct ManagedAdmissionJson {
    id: String,
    target: String,
    length: u64,
    generation: u64,
}
#[derive(Deserialize)]
struct ManagedManifestJson {
    manifest: String,
    sealed_at: u64,
    entries: Vec<ManagedManifestEntryJson>,
}
#[derive(Deserialize)]
struct ManagedManifestEntryJson {
    id: String,
    generation: u64,
    state: String,
    length: u64,
}
#[derive(Deserialize)]
struct ManagedReceiptJson {
    manifest: String,
    request: String,
    reclaimed_at: u64,
    entries: Vec<ManagedReceiptEntryJson>,
}
#[derive(Deserialize)]
struct ManagedReceiptEntryJson {
    id: String,
    target: String,
    length: u64,
    generation: u64,
}
#[derive(Deserialize)]
struct ManagedEntryJson {
    seq: u64,
    request: String,
    reservation: String,
    target: String,
    length: u64,
    generation: u64,
    frame_len: u64,
    unix_micros: u64,
    #[serde(default)]
    frame: Option<String>,
}
#[derive(Deserialize)]
struct ManagedPageJson {
    head: u64,
    entries: Vec<ManagedEntryJson>,
}
#[derive(Deserialize)]
struct ManagedAppendedJson {
    created: bool,
    entry: ManagedEntryJson,
    admission: ManagedAdmissionJson,
}
#[derive(Deserialize)]
struct ManagedHeadJson {
    head: u64,
}

/// Managed ids are server-derived 64-lowercase-hex values; the client never
/// chooses one.
fn managed_id(value: &str, what: &'static str) -> RemoteResult<()> {
    let ok = value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if ok { Ok(()) } else { Err(protocol(what)) }
}
const MANAGED_STATES: [&str; 4] = ["reserved", "staged", "admitted", "released"];
fn managed_state(value: &str) -> RemoteResult<&'static str> {
    MANAGED_STATES
        .iter()
        .find(|candidate| **candidate == value)
        .copied()
        .ok_or_else(|| protocol("invalid reservation state"))
}
fn managed_lease(lease: ManagedLeaseJson) -> RemoteResult<ManagedLease> {
    let state = match lease.state.as_str() {
        "active" => ManagedLeaseState::Active,
        "grace" => ManagedLeaseState::Grace,
        "abandoned" => ManagedLeaseState::Abandoned,
        _ => return Err(protocol("invalid lease state")),
    };
    let remaining = match (state, lease.remaining_s) {
        (ManagedLeaseState::Abandoned, None) => None,
        (ManagedLeaseState::Abandoned, Some(_)) => {
            return Err(protocol("invalid lease remaining"));
        }
        (_, Some(s)) => Some(s),
        (_, None) => return Err(protocol("missing lease remaining")),
    };
    Ok(ManagedLease {
        state,
        remaining_s: remaining,
    })
}
fn managed_summary(resp: &mut Reply) -> RemoteResult<ManagedSummary> {
    let s: ManagedSummaryJson = json_body(resp)?;
    managed_id(&s.id, "invalid reservation id")?;
    managed_id(&s.target, "invalid content id")?;
    if s.seq == 0 || s.generation == 0 || s.length == 0 {
        return Err(protocol("invalid reservation summary"));
    }
    // The ledger never holds a reservation outside the content bound.
    if s.length > MAX_MANAGED_CONTENT as u64 {
        return Err(protocol("invalid reservation summary"));
    }
    Ok(ManagedSummary {
        id: s.id,
        seq: s.seq,
        target: s.target,
        length: s.length,
        generation: s.generation,
        state: managed_state(&s.state)?.to_owned(),
        lease: managed_lease(s.lease)?,
        lease_term_s: s.lease_term_s,
        grace_term_s: s.grace_term_s,
    })
}
fn managed_admission(resp: &mut Reply) -> RemoteResult<ManagedAdmission> {
    let a: ManagedAdmissionJson = json_body(resp)?;
    managed_id(&a.id, "invalid reservation id")?;
    managed_id(&a.target, "invalid content id")?;
    if a.generation == 0 || a.length == 0 {
        return Err(protocol("invalid admission"));
    }
    Ok(ManagedAdmission {
        id: a.id,
        target: a.target,
        length: a.length,
        generation: a.generation,
    })
}
fn managed_manifest(resp: &mut Reply) -> RemoteResult<ManagedSweepManifest> {
    let m: ManagedManifestJson = json_body(resp)?;
    managed_id(&m.manifest, "invalid manifest id")?;
    if m.entries.len() > MAX_MANAGED_SWEEP_ENTRIES {
        return Err(protocol("sweep manifest over limit"));
    }
    let mut entries = Vec::with_capacity(m.entries.len());
    let mut previous = String::new();
    for entry in m.entries {
        managed_id(&entry.id, "invalid reservation id")?;
        if entry.generation == 0 || entry.length == 0 {
            return Err(protocol("invalid sweep entry"));
        }
        managed_state(&entry.state)?;
        if !previous.is_empty() && previous >= entry.id {
            return Err(protocol("sweep entries out of order"));
        }
        previous = entry.id.clone();
        entries.push(ManagedSweepEntry {
            id: entry.id,
            generation: entry.generation,
            state: entry.state,
            length: entry.length,
        });
    }
    Ok(ManagedSweepManifest {
        manifest: m.manifest,
        sealed_at: m.sealed_at,
        entries,
    })
}
fn managed_receipt(resp: &mut Reply) -> RemoteResult<ManagedSweepReceipt> {
    let r: ManagedReceiptJson = json_body(resp)?;
    managed_id(&r.manifest, "invalid manifest id")?;
    managed_id(&r.request, "invalid request id")?;
    if r.entries.len() > MAX_MANAGED_SWEEP_ENTRIES {
        return Err(protocol("sweep receipt over limit"));
    }
    let mut entries = Vec::with_capacity(r.entries.len());
    for entry in r.entries {
        managed_id(&entry.id, "invalid reservation id")?;
        managed_id(&entry.target, "invalid content id")?;
        if entry.generation == 0 || entry.length == 0 {
            return Err(protocol("invalid receipt entry"));
        }
        entries.push(ManagedReceiptEntry {
            id: entry.id,
            target: entry.target,
            length: entry.length,
            generation: entry.generation,
        });
    }
    Ok(ManagedSweepReceipt {
        manifest: r.manifest,
        request: r.request,
        reclaimed_at: r.reclaimed_at,
        entries,
    })
}
/// The raw content id of a managed target already validated as
/// 64-lowercase-hex before dispatch.
fn managed_target_id(target: &str) -> BlobId {
    hex::decode(target)
        .ok()
        .and_then(|raw| raw.try_into().ok())
        .expect("validated managed content id")
}
/// One committed history entry's header, checked against the vault's own
/// bounds (§11.2). `frame` is the page's hex frame, present only where the
/// route serves it.
fn managed_entry(entry: ManagedEntryJson) -> RemoteResult<(ManagedEntry, Option<String>)> {
    let ManagedEntryJson {
        seq,
        request,
        reservation,
        target,
        length,
        generation,
        frame_len,
        unix_micros,
        frame,
    } = entry;
    managed_id(&request, "invalid append request id")?;
    managed_id(&reservation, "invalid reservation id")?;
    managed_id(&target, "invalid content id")?;
    // The entry number is the committed position in the bounded log, the
    // length the admitted content and the frame length the exact frame the
    // entry binds — every one of them bounded by the vault module.
    if seq == 0
        || seq > MAX_MANAGED_LOG_ENTRIES
        || length == 0
        || length > MAX_MANAGED_CONTENT as u64
        || generation < 2
        || frame_len == 0
        || frame_len > MAX_MANAGED_FRAME as u64
    {
        return Err(protocol("invalid history entry"));
    }
    Ok((
        ManagedEntry {
            seq,
            request,
            reservation,
            target,
            length,
            generation,
            frame_len,
            unix_micros,
        },
        frame,
    ))
}
/// The paginated replay page: entries strictly ascending from `after + 1`
/// with no gaps, bounded by the page rules, the first available entry
/// always included, and every frame exactly as long as its header says.
fn managed_page(resp: &mut Reply, after: u64) -> RemoteResult<ManagedLogPage> {
    let p: ManagedPageJson = json_body(resp)?;
    if p.head > MAX_MANAGED_LOG_ENTRIES || p.head < after {
        return Err(protocol("invalid log head"));
    }
    if p.entries.len() > MAX_MANAGED_PAGE_ENTRIES {
        return Err(protocol("page over entry bound"));
    }
    let mut entries = Vec::with_capacity(p.entries.len());
    let mut frame_bytes = 0u64;
    let mut expected = after
        .checked_add(1)
        .ok_or_else(|| protocol("invalid log head"))?;
    for raw in p.entries {
        let (header, frame) = managed_entry(raw)?;
        // Only committed history is replayable, in ascending order with no
        // gaps: a page that skips, repeats or rewinds is not a replay.
        if header.seq != expected {
            return Err(protocol("page entries out of order"));
        }
        let frame_hex = frame.ok_or_else(|| protocol("page entry without frame"))?;
        let bytes = hex::decode(&frame_hex)
            .ok()
            .filter(|bytes| bytes.len() as u64 == header.frame_len)
            .ok_or_else(|| protocol("frame does not match its header"))?;
        frame_bytes += bytes.len() as u64;
        if entries.is_empty() {
            // The first available entry is always included, so a page behind
            // the head always progresses.
        } else if frame_bytes > MAX_MANAGED_PAGE_FRAME_BYTES {
            return Err(protocol("page over frame bound"));
        }
        expected = header.seq + 1;
        entries.push(ManagedLogEntry {
            header,
            frame: bytes,
        });
    }
    if entries.is_empty() && after < p.head {
        return Err(protocol("empty page behind head"));
    }
    Ok(ManagedLogPage {
        after,
        head: p.head,
        entries,
    })
}
/// The recorded outcome of one append: the entry must be exactly the one
/// this request id committed (same id, same reservation, exactly the frame
/// bytes we sent) and the admission must convert the same reservation.
fn managed_appended(
    resp: &mut Reply,
    status_created: bool,
    request: &str,
    reservation: &str,
    frame: &[u8],
) -> RemoteResult<ManagedAppended> {
    let a: ManagedAppendedJson = json_body(resp)?;
    if a.created != status_created {
        return Err(protocol("append outcome contradicts its status"));
    }
    let (entry, frame_sent) = managed_entry(a.entry)?;
    // The entry object of an append reply never carries the frame bytes:
    // the caller already holds them.
    if frame_sent.is_some() {
        return Err(protocol("unexpected frame in append reply"));
    }
    if entry.request != request
        || entry.reservation != reservation
        || entry.frame_len != frame.len() as u64
    {
        return Err(protocol("entry of another append"));
    }
    // The recorded admission converts exactly this reservation to exactly
    // the content id the entry binds.
    if a.admission.id != reservation || a.admission.target != entry.target {
        return Err(protocol("admission of another reservation"));
    }
    let admission = a.admission;
    managed_id(&admission.id, "invalid reservation id")?;
    managed_id(&admission.target, "invalid content id")?;
    // The admission and the entry are the same commit point: one post-append
    // generation for the reservation both name.
    if admission.generation == 0
        || admission.length == 0
        || admission.generation != entry.generation
    {
        return Err(protocol("invalid admission"));
    }
    Ok(ManagedAppended {
        created: a.created,
        entry,
        admission: ManagedAdmission {
            id: admission.id,
            target: admission.target,
            length: admission.length,
            generation: admission.generation,
        },
    })
}
#[derive(Deserialize)]
struct Missing {
    #[serde(deserialize_with = "deserialize_id_list")]
    missing: Option<Vec<BlobId>>,
}
#[derive(Deserialize)]
struct Stats {
    protocol_revision: Option<u32>,
    #[serde(default)]
    capabilities: Vec<String>,
    ops: Option<Object<OperationsStats>>,
    waiting_polls: Option<u64>,
    protocol: u32,
    server_version: String,
    vault_initialized: bool,
    blob_count: u64,
    blob_bytes: u64,
    log_head: u64,
    log_bytes: u64,
    disk_free_bytes: Option<u64>,
    disk_total_bytes: Option<u64>,
    disk_warning: Option<bool>,
    last_scrub_ms: Option<i64>,
    scrub_corrupt_count: Option<u64>,
    quota_bytes: Option<u64>,
    used_bytes: Option<u64>,
}

/// Conditional header writes are never safe to replay. After sending, only a validated
/// 400/401/404/411/412/413 is a definite refusal. A lost, malformed, or unexpected reply is
/// `Network`: the caller must read back and compare the header, not repeat the PUT.
/// Local argument validation precedes dispatch.
impl Remote for HttpRemote {
    fn upload_admission(&self) -> Option<Arc<crate::UploadAdmission>> {
        Some(self.upload_admission.clone())
    }
    fn disposable(&self, stop: Arc<crate::TransportInterrupt>) -> Option<Arc<dyn Remote>> {
        Some(Arc::new(self.clone().with_interrupt(stop)))
    }
    fn health(&self) -> RemoteResult<ServerHealth> {
        let req = Request::get(self.base.endpoint("/health")?)
            .header(header::ACCEPT_ENCODING, "identity");
        let health = self.run(Operation::Read, req, &[], |resp| {
            let h: ServerHealth = json_body(resp)?;
            if h.protocol != 1 || h.status != "ok" {
                return Err(protocol("invalid health"));
            }
            Ok(h)
        })?;
        self.record_caps(&health.capabilities);
        Ok(health)
    }
    fn put_blobs_batch(&self, blobs: &[(BlobId, &[u8])]) -> RemoteResult<BatchPutResult> {
        let mut wire = Vec::with_capacity(upload_size(blobs, self.max_blob())?);
        for &(id, b) in blobs {
            check_hash(&id, b)?;
            wire.extend_from_slice(&id);
            wire.extend_from_slice(&(b.len() as u32).to_be_bytes());
            wire.extend_from_slice(b);
        }
        let req = self
            .request(Method::POST, "/blobs/batch")?
            .header(header::CONTENT_TYPE, BATCH);
        self.run(Operation::BatchPut, req, &wire, |resp| {
            let r: BatchPutResult = json_body(resp)?;
            let distinct: std::collections::HashMap<_, _> =
                blobs.iter().map(|(id, b)| (id, b.len() as u64)).collect();
            // Creations count distinct IDs, not duplicate input frames. Even
            // without knowing which IDs existed, the stored bytes must fit the
            // smallest/largest possible set of `created` distinct payloads.
            let mut sizes: Vec<_> = distinct.into_values().collect();
            sizes.sort_unstable();
            let created = r.created as usize;
            let exact_zero = created != 0 || r.bytes_stored == 0;
            let exact_one = created != 1 || sizes.contains(&r.bytes_stored);
            let exact_all = created != sizes.len() || r.bytes_stored == sizes.iter().sum::<u64>();
            if r.created.checked_add(r.existing) != Some(blobs.len() as u32)
                || created > sizes.len()
                || r.bytes_stored < sizes[..created].iter().sum()
                || r.bytes_stored > sizes[sizes.len() - created..].iter().sum()
                || !exact_zero
                || !exact_one
                || !exact_all
            {
                return Err(protocol("invalid batch counts"));
            }
            Ok(r)
        })
    }
    fn fetch_blobs_batch(&self, ids: &[BlobId]) -> RemoteResult<BatchFetchResult> {
        if ids.len() > MAX_BATCH_FETCH_IDS {
            return Err(RemoteError::TooLarge);
        }
        if ids.is_empty() {
            return Ok(BatchFetchResult {
                items: vec![],
                truncated: false,
            });
        }
        let body =
            serde_json::json!({"ids":ids.iter().map(hex::encode).collect::<Vec<_>>()}).to_string();
        let req = self
            .request(Method::POST, "/blobs/fetch-batch")?
            .header(header::CONTENT_TYPE, JSON);
        self.run(Operation::BatchFetch, req, body.as_bytes(), |resp| {
            decode_fetch(resp, ids, self.max_blob())
        })
    }

    fn stats(&self) -> RemoteResult<ServerStats> {
        let stats = self.get(Operation::Read, "/stats", |resp| {
            let s: Stats = json_body(resp)?;
            if s.protocol != 1 {
                return Err(protocol("unsupported protocol version"));
            }
            // A proxy may echo our credential in an otherwise displayable version field.
            let bearer = self.bearer.to_str().expect("validated ASCII bearer");
            if s.server_version
                .contains(bearer.strip_prefix("Bearer ").expect("constructed bearer"))
            {
                return Err(protocol("invalid server version"));
            }
            Ok(ServerStats {
                protocol_revision: s.protocol_revision,
                capabilities: s.capabilities,
                ops: s.ops.map(|o| o.0),
                waiting_polls: s.waiting_polls,
                protocol: s.protocol,
                server_version: s.server_version,
                vault_initialized: s.vault_initialized,
                blob_count: s.blob_count,
                blob_bytes: s.blob_bytes,
                log_head: s.log_head,
                log_bytes: s.log_bytes,
                disk_free_bytes: s.disk_free_bytes,
                disk_total_bytes: s.disk_total_bytes,
                disk_warning: s.disk_warning,
                last_scrub_ms: s.last_scrub_ms,
                scrub_corrupt_count: s.scrub_corrupt_count,
                quota_bytes: s.quota_bytes,
                used_bytes: s.used_bytes,
            })
        })?;
        self.record_caps(&stats.capabilities);
        Ok(stats)
    }
    fn list_devices(&self) -> RemoteResult<Vec<RegisteredDevice>> {
        #[derive(serde::Deserialize)]
        struct Reply {
            devices: Vec<RegisteredDevice>,
        }
        self.get(Operation::DeviceList, "/devices", |resp| {
            Ok(json_body::<Reply>(resp)?.devices)
        })
    }
    fn create_device_pairing(
        &self,
        name_hint: Option<&str>,
        role: Option<&str>,
        ttl_seconds: Option<u64>,
    ) -> RemoteResult<DevicePairing> {
        let body = serde_json::json!({
            "name_hint": name_hint,
            "role": role,
            "ttl_seconds": ttl_seconds,
        })
        .to_string();
        let req = self
            .request(Method::POST, "/devices/pairings")?
            .header(header::CONTENT_TYPE, JSON);
        self.run(Operation::DevicePair, req, body.as_bytes(), |resp| {
            json_body(resp)
        })
    }
    fn revoke_device(&self, device_id: &str) -> RemoteResult<()> {
        if device_id.is_empty()
            || device_id.len() > 64
            || !device_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':'))
        {
            return Err(RemoteError::BadRequest("invalid device id".into()));
        }
        #[derive(serde::Deserialize)]
        struct Reply {
            revoked: bool,
            #[allow(dead_code)]
            device_id: String,
        }
        let req = self.request(Method::DELETE, &format!("/devices/{device_id}"))?;
        self.run(Operation::DeviceRevoke, req, &[], |resp| {
            let r: Reply = json_body(resp)?;
            if r.revoked {
                Ok(())
            } else {
                Err(protocol("invalid device revocation reply"))
            }
        })
    }
    fn put_blob(&self, id: &BlobId, b: &[u8]) -> RemoteResult<PutOutcome> {
        check_blob(id, b, self.max_blob())?;
        let req = self
            .request(Method::PUT, &format!("/blobs/{}", hex::encode(id)))?
            .header(header::CONTENT_TYPE, BINARY);
        self.run(Operation::PutBlob(id), req, b, |resp| {
            put_ack(resp)?;
            Ok(if resp.status() == 201 {
                PutOutcome::Created
            } else {
                PutOutcome::AlreadyPresent
            })
        })
    }
    fn get_blob(&self, id: &BlobId) -> RemoteResult<Vec<u8>> {
        let mut probed = false;
        loop {
            let needs_probe = std::cell::Cell::new(false);
            let res = self.get(
                Operation::GetBlob(id),
                &format!("/blobs/{}", hex::encode(id)),
                |resp| {
                    let len = blob_metadata(self, resp, id, Some(&needs_probe))?;
                    let b = bytes(resp, len)?;
                    check_hash(id, &b)?;
                    Ok(b)
                },
            );
            if needs_probe.get() && !probed {
                probed = true;
                self.stats()?;
                continue;
            }
            return res;
        }
    }
    fn has_blob(&self, id: &BlobId) -> RemoteResult<bool> {
        let mut probed = false;
        loop {
            let needs_probe = std::cell::Cell::new(false);
            let res = match self.run(
                Operation::HeadBlob,
                self.request(Method::HEAD, &format!("/blobs/{}", hex::encode(id)))?,
                &[],
                |resp| blob_metadata(self, resp, id, Some(&needs_probe)).map(|_| true),
            ) {
                Err(RemoteError::NotFound) => Ok(false),
                result => result,
            };
            if needs_probe.get() && !probed {
                probed = true;
                self.stats()?;
                continue;
            }
            return res;
        }
    }
    fn missing_blobs(&self, ids: &[BlobId]) -> RemoteResult<Vec<BlobId>> {
        let mut missing = Vec::new();
        for batch in ids.chunks(MAX_MISSING_IDS) {
            let names: Vec<_> = batch.iter().map(hex::encode).collect();
            let req = self
                .request(Method::POST, "/blobs/missing")?
                .header(header::CONTENT_TYPE, JSON);
            let body = serde_json::to_vec(&serde_json::json!({"ids":names}))
                .map_err(|_| invalid("invalid missing request"))?;
            self.run(Operation::Missing, req, body.as_slice(), |resp| {
                let result: Missing = json_body(resp)?;
                let reported = result
                    .missing
                    .ok_or_else(|| protocol("too many missing ids"))?;
                // One membership observation per ID in this batch. Project that
                // membership back onto the request, preserving order and repeats.
                let absent: std::collections::HashSet<_> = reported.iter().collect();
                if batch.iter().filter(|id| absent.contains(*id)).ne(&reported) {
                    return Err(protocol("invalid missing subset"));
                }
                missing.extend(reported);
                Ok(())
            })?;
        }
        Ok(missing)
    }
    fn get_vault(&self) -> RemoteResult<Option<VaultHeader>> {
        match self.get(Operation::Read, "/vault", |resp| {
            content_type(resp, BINARY)?;
            let tag = etag(resp)?.to_owned();
            let bytes = bytes(resp, MAX_VAULT_HEADER_BYTES as u64)?;
            if bytes.is_empty() {
                return Err(protocol("empty vault header"));
            }
            if blake3::hash(&bytes).to_hex().as_str() != tag {
                return Err(RemoteError::HashMismatch);
            }
            Ok(Some(VaultHeader { bytes, etag: tag }))
        }) {
            Err(RemoteError::NotFound) => Ok(None),
            result => result,
        }
    }
    fn create_vault(&self, b: &[u8]) -> RemoteResult<()> {
        check_size(b.len(), MAX_VAULT_HEADER_BYTES)?;
        self.write_vault(Operation::CreateVault(b), b, ("if-none-match", "*"))
    }
    fn replace_vault(&self, b: &[u8], tag: &str) -> RemoteResult<()> {
        check_size(b.len(), MAX_VAULT_HEADER_BYTES)?;
        check_etag(tag)?;
        self.write_vault(
            Operation::ReplaceVault(b),
            b,
            ("if-match", &format!("\"{tag}\"")),
        )
    }
    fn append_log(&self, id: &RecordId, b: &[u8], expect: Option<u64>) -> RemoteResult<u64> {
        check_size(b.len(), MAX_RECORD_BYTES)?;
        let mut req = self
            .request(Method::POST, "/log")?
            .header(header::CONTENT_TYPE, BINARY)
            .header("x-ssync-record-id", hex::encode(id));
        if let Some(n) = expect {
            req = req.header("x-ssync-expect-head", n);
        }
        self.run(Operation::Append(expect), req, b, |resp| {
            let created = resp.status() == 201;
            let seq = json_body::<Seq>(resp)?.seq;
            if seq == 0 || (created && expect.is_some_and(|v| v.checked_add(1) != Some(seq))) {
                return Err(protocol("invalid append sequence"));
            }
            Ok(seq)
        })
    }
    fn read_log(&self, after: u64, limit: u32, max_bytes: u64) -> RemoteResult<LogPage> {
        check_page(limit, max_bytes)?;
        self.get(
            Operation::Read,
            &format!("/log?after={after}&limit={limit}&max_bytes={max_bytes}"),
            |resp| {
                content_type(resp, FRAMES)?;
                let head = decimal(header_str(resp, "x-ssync-head-seq")?)?;
                parse_frames(resp.body_mut(), after, head, limit, max_bytes)
            },
        )
    }
    fn log_head(&self) -> RemoteResult<u64> {
        self.seq("/log/head")
    }
    fn wait_log(&self, after: u64, timeout_s: u32) -> RemoteResult<u64> {
        check_timeout(timeout_s)?;
        self.seq(&format!("/log/wait?after={after}&timeout_s={timeout_s}"))
    }
    fn storage_features(&self) -> RemoteResult<StorageFeatures> {
        self.get(Operation::Features, "/storage/features", features)
    }
    fn get_checkpoint(&self) -> RemoteResult<Option<CheckpointTuple>> {
        match self.get(Operation::GetCheckpoint, "/checkpoint", |resp| {
            content_type(resp, BINARY)?;
            let (etag, seq, vault_etag, prefix) = checkpoint_headers(resp)?;
            let Framing::Length(len) = resp.body().framing else {
                return Err(protocol("invalid checkpoint framing"));
            };
            if !(1..=MAX_CHECKPOINT_BYTES as u64).contains(&len) {
                return Err(protocol("invalid checkpoint size"));
            }
            let bytes = bytes(resp, len)?;
            if bytes.len() as u64 != len {
                return Err(protocol("incomplete checkpoint body"));
            }
            // The ETag is the digest of the exact ciphertext served. Like a
            // blob GET, bytes that do not hash to their validator are a hash
            // mismatch, never an unchecked representation.
            if blake3::hash(&bytes).to_hex().as_str() != etag {
                return Err(RemoteError::HashMismatch);
            }
            Ok(Some(CheckpointTuple {
                etag,
                seq,
                vault_etag,
                prefix,
                bytes,
            }))
        }) {
            Err(RemoteError::NotFound) => Ok(None),
            result => result,
        }
    }
    fn put_checkpoint(
        &self,
        b: &[u8],
        seq: u64,
        vault_etag: &str,
        prefix_hex: &str,
        replace: Option<&str>,
    ) -> RemoteResult<String> {
        check_size(b.len(), MAX_CHECKPOINT_BYTES)?;
        check_etag(vault_etag).map_err(|_| invalid("invalid vault etag"))?;
        hex64(prefix_hex).map_err(|_| invalid("invalid prefix digest"))?;
        if seq == 0 {
            return Err(invalid("invalid checkpoint sequence"));
        }
        let mut req = self
            .request(Method::PUT, "/checkpoint")?
            .header(header::CONTENT_TYPE, BINARY)
            .header("x-ssync-checkpoint-seq", seq.to_string())
            .header("x-ssync-vault-etag", format!("\"{vault_etag}\""))
            .header("x-ssync-prefix", prefix_hex);
        req = match replace {
            None => req.header(header::IF_NONE_MATCH, "*"),
            Some(etag) => {
                check_etag(etag).map_err(|_| invalid("invalid checkpoint etag"))?;
                req.header(header::IF_MATCH, format!("\"{etag}\""))
            }
        };
        self.run(Operation::PutCheckpoint(b), req, b, |resp| {
            put_ack(resp)?;
            Ok(etag(resp)?.to_owned())
        })
    }
    fn gc_create_plan(
        &self,
        request_id: &str,
        head: u64,
        vault_etag: &str,
        coverage: &str,
    ) -> RemoteResult<GcPlanStarted> {
        check_plan_id(request_id)?;
        check_etag(vault_etag).map_err(|_| invalid("invalid vault etag"))?;
        if head == 0 || !matches!(coverage, "current-only" | "history-and-reservations") {
            return Err(invalid("invalid plan head or coverage"));
        }
        let req = self
            .request_v2(Method::POST, "/gc/plans")?
            .header(header::CONTENT_TYPE, JSON);
        let body = serde_json::to_vec(&serde_json::json!({
            "request_id": request_id,
            "head": head,
            "vault_etag": vault_etag,
            "coverage": coverage,
        }))
        .map_err(|_| invalid("invalid plan request"))?;
        self.run(Operation::GcCreate, req, body.as_slice(), gc_plan)
    }
    fn gc_put_marks(&self, plan: &str, page: u64, ids: &[BlobId]) -> RemoteResult<()> {
        check_plan_id(plan)?;
        if !(1..=MAX_GC_MARK_IDS).contains(&ids.len()) {
            return Err(invalid("invalid marks page size"));
        }
        if ids.windows(2).any(|w| w[0] >= w[1]) {
            return Err(invalid("marks are not strictly increasing"));
        }
        let mut body = Vec::with_capacity(ids.len() * 32);
        for id in ids {
            body.extend_from_slice(id);
        }
        let req = self
            .request_v2(Method::PUT, &format!("/gc/plans/{plan}/marks/{page}"))?
            .header(header::CONTENT_TYPE, BINARY);
        self.run(Operation::GcMarks, req, &body, put_ack)
    }
    fn gc_seal_plan(
        &self,
        plan: &str,
        pages: u64,
        ids: u64,
        digest_hex: &str,
    ) -> RemoteResult<GcStatus> {
        check_plan_id(plan)?;
        check_etag(digest_hex).map_err(|_| invalid("invalid seal digest"))?;
        let req = self
            .request_v2(Method::POST, &format!("/gc/plans/{plan}/seal"))?
            .header(header::CONTENT_TYPE, JSON);
        let body = serde_json::to_vec(&serde_json::json!({
            "pages": pages,
            "ids": ids,
            "digest": digest_hex,
        }))
        .map_err(|_| invalid("invalid seal request"))?;
        self.run(Operation::GcSeal, req, body.as_slice(), |resp| {
            gc_status(resp, plan)
        })
    }
    fn gc_plan_status(&self, plan: &str) -> RemoteResult<GcStatus> {
        crate::check_plan_id(plan)?;
        self.run(
            Operation::GcStatus,
            self.request_v2(Method::GET, &format!("/gc/plans/{plan}"))?,
            &[],
            |resp| gc_status(resp, plan),
        )
    }
    fn gc_plan_status_with_etag(&self, plan: &str) -> RemoteResult<(GcStatus, String)> {
        crate::check_plan_id(plan)?;
        self.run(
            Operation::GcStatus,
            self.request_v2(Method::GET, &format!("/gc/plans/{plan}"))?,
            &[],
            |resp| {
                let tag = etag(resp)?.to_owned();
                let status = gc_status(resp, plan)?;
                Ok((status, tag))
            },
        )
    }
    fn gc_sweep_plan(
        &self,
        plan: &str,
        if_match_etag: &str,
        manifest_digest: &str,
        request_id: &str,
    ) -> RemoteResult<GcSweepReceipt> {
        crate::check_plan_id(plan)?;
        crate::check_plan_id(request_id)?;
        check_etag(if_match_etag).map_err(|_| invalid("invalid sweep If-Match ETag"))?;
        check_etag(manifest_digest).map_err(|_| invalid("invalid manifest digest"))?;
        let req = self
            .request_v2(Method::POST, &format!("/gc/plans/{plan}/sweep"))?
            .header(header::CONTENT_TYPE, JSON)
            .header(header::IF_MATCH, format!("\"{if_match_etag}\""));
        let body = serde_json::to_vec(&serde_json::json!({
            "manifest_digest": manifest_digest,
            "request_id": request_id,
        }))
        .map_err(|_| invalid("invalid sweep request"))?;
        self.run(Operation::GcSweep, req, body.as_slice(), |resp| {
            let tag = etag(resp)?.to_owned();
            let s: GcStatusJson = json_body(resp)?;
            if let Some(d) = &s.manifest_digest {
                check_etag(d).map_err(|_| protocol("invalid manifest digest"))?;
            }
            if s.state != "done" {
                return Err(protocol("sweep reply state is not done"));
            }
            let reclaimed_ids = s.reclaimed_ids.unwrap_or(0);
            let reclaimed_bytes = s.reclaimed_bytes.unwrap_or(0);
            Ok(GcSweepReceipt {
                status: GcStatus {
                    plan: plan.to_owned(),
                    state: s.state,
                    head: s.head,
                    epoch: s.epoch,
                    marked_ids: s.marked_ids,
                    candidate_ids: s.candidate_ids,
                    candidate_bytes: s.candidate_bytes,
                    sweepable: s.sweepable,
                    reason: s.reason,
                    not_before: s.not_before,
                    expires_at: s.expires_at,
                    manifest_digest: s.manifest_digest,
                },
                etag: tag,
                reclaimed_ids,
                reclaimed_bytes,
            })
        })
    }
    fn gc_candidates(
        &self,
        plan: &str,
        after: Option<&str>,
        limit: u32,
    ) -> RemoteResult<GcCandidatesPage> {
        crate::check_plan_id(plan)?;
        if !(1..=MAX_GC_CANDIDATE_LIMIT).contains(&limit) {
            return Err(invalid("invalid candidates page size"));
        }
        let mut path = format!("/gc/plans/{plan}/candidates?limit={limit}");
        if let Some(after) = after {
            hex64(after).map_err(|_| invalid("invalid candidates cursor"))?;
            path.push_str(&format!("&after={after}"));
        }
        self.run(
            Operation::GcCandidates,
            self.request_v2(Method::GET, &path)?,
            &[],
            |resp| gc_candidates(resp, limit),
        )
    }

    fn managed_reserve(&self, target: &str, length: u64) -> RemoteResult<ManagedSummary> {
        managed_id(target, "invalid content id").map_err(|_| invalid("invalid content id"))?;
        if !(1..=MAX_MANAGED_CONTENT as u64).contains(&length) {
            return Err(invalid("invalid reservation length"));
        }
        let req = self
            .request_v2(Method::POST, "/managed/reservations")?
            .header(header::CONTENT_TYPE, JSON);
        let body = serde_json::to_vec(&serde_json::json!({"target": target, "length": length}))
            .map_err(|_| invalid("invalid reservation request"))?;
        self.run(Operation::ManagedReserve, req, body.as_slice(), |resp| {
            let s = managed_summary(resp)?;
            // The reply holds this content id, live or replayed: a summary of
            // another reservation is not an answer to this reserve.
            if s.target != target {
                return Err(protocol("reservation names another content id"));
            }
            Ok(s)
        })
    }

    fn managed_reservation(&self, id: &str) -> RemoteResult<ManagedSummary> {
        managed_id(id, "invalid reservation id").map_err(|_| invalid("invalid reservation id"))?;
        self.run(
            Operation::ManagedStatus,
            self.request_v2(Method::GET, &format!("/managed/reservations/{id}"))?,
            &[],
            |resp| {
                let s = managed_summary(resp)?;
                // A summary of another reservation is not an answer to this id.
                if s.id != id {
                    return Err(protocol("summary of another reservation"));
                }
                Ok(s)
            },
        )
    }

    fn managed_stage(
        &self,
        id: &str,
        generation: u64,
        bytes: &[u8],
    ) -> RemoteResult<ManagedSummary> {
        managed_id(id, "invalid reservation id").map_err(|_| invalid("invalid reservation id"))?;
        if generation == 0 {
            return Err(invalid("invalid generation"));
        }
        check_size(bytes.len(), MAX_MANAGED_CONTENT)?;
        let req = self
            .request_v2(Method::PUT, &format!("/managed/reservations/{id}/stage"))?
            .header(header::CONTENT_TYPE, BINARY)
            .header("x-ssync-generation", generation.to_string());
        self.run(Operation::ManagedStage, req, bytes, |resp| {
            let s = managed_summary(resp)?;
            if s.id != id {
                return Err(protocol("summary of another reservation"));
            }
            Ok(s)
        })
    }

    fn managed_renew(&self, id: &str, generation: u64) -> RemoteResult<ManagedSummary> {
        managed_id(id, "invalid reservation id").map_err(|_| invalid("invalid reservation id"))?;
        if generation == 0 {
            return Err(invalid("invalid generation"));
        }
        let req = self
            .request_v2(Method::POST, &format!("/managed/reservations/{id}/renew"))?
            .header(header::CONTENT_TYPE, JSON);
        let body = serde_json::to_vec(&serde_json::json!({"generation": generation}))
            .map_err(|_| invalid("invalid renew request"))?;
        self.run(Operation::ManagedRenew, req, body.as_slice(), |resp| {
            let s = managed_summary(resp)?;
            if s.id != id {
                return Err(protocol("summary of another reservation"));
            }
            Ok(s)
        })
    }

    fn managed_admit(&self, id: &str, generation: u64) -> RemoteResult<ManagedAdmission> {
        managed_id(id, "invalid reservation id").map_err(|_| invalid("invalid reservation id"))?;
        if generation == 0 {
            return Err(invalid("invalid generation"));
        }
        let req = self
            .request_v2(Method::POST, &format!("/managed/reservations/{id}/admit"))?
            .header(header::CONTENT_TYPE, JSON);
        let body = serde_json::to_vec(&serde_json::json!({"generation": generation}))
            .map_err(|_| invalid("invalid admit request"))?;
        self.run(Operation::ManagedAdmit, req, body.as_slice(), |resp| {
            let a = managed_admission(resp)?;
            // The recorded outcome names the reservation it promoted.
            if a.id != id {
                return Err(protocol("admission of another reservation"));
            }
            Ok(a)
        })
    }

    fn managed_abort(&self, id: &str, generation: u64) -> RemoteResult<ManagedSummary> {
        managed_id(id, "invalid reservation id").map_err(|_| invalid("invalid reservation id"))?;
        if generation == 0 {
            return Err(invalid("invalid generation"));
        }
        let req = self
            .request_v2(Method::POST, &format!("/managed/reservations/{id}/abort"))?
            .header(header::CONTENT_TYPE, JSON);
        let body = serde_json::to_vec(&serde_json::json!({"generation": generation}))
            .map_err(|_| invalid("invalid abort request"))?;
        self.run(Operation::ManagedAbort, req, body.as_slice(), |resp| {
            let s = managed_summary(resp)?;
            // A summary of another reservation is not an answer to this
            // abort, and only the recorded released summary is: a lost reply
            // replays the recorded fact at any generation (§11.1).
            if s.id != id {
                return Err(protocol("summary of another reservation"));
            }
            if s.state != "released" || s.generation < 2 {
                return Err(protocol("abort without a released summary"));
            }
            Ok(s)
        })
    }

    fn managed_append(
        &self,
        request: &str,
        reservation: &str,
        generation: u64,
        frame: &[u8],
    ) -> RemoteResult<ManagedAppended> {
        managed_id(request, "invalid request id").map_err(|_| invalid("invalid request id"))?;
        managed_id(reservation, "invalid reservation id")
            .map_err(|_| invalid("invalid reservation id"))?;
        if generation == 0 {
            return Err(invalid("invalid generation"));
        }
        if frame.is_empty() || frame.len() > MAX_MANAGED_FRAME {
            return Err(invalid("invalid frame size"));
        }
        let req = self
            .request_v2(Method::POST, "/managed/log")?
            .header(header::CONTENT_TYPE, BINARY)
            .header("x-ssync-request", request)
            .header("x-ssync-reservation", reservation)
            .header("x-ssync-generation", generation.to_string());
        self.run(Operation::ManagedAppend, req, frame, |resp| {
            managed_appended(resp, resp.status() == 201, request, reservation, frame)
        })
    }

    fn managed_log_head(&self) -> RemoteResult<u64> {
        self.run(
            Operation::Read,
            self.request_v2(Method::GET, "/managed/log/head")?,
            &[],
            |resp| {
                let h: ManagedHeadJson = json_body(resp)?;
                if h.head > MAX_MANAGED_LOG_ENTRIES {
                    return Err(protocol("invalid log head"));
                }
                Ok(h.head)
            },
        )
    }

    fn managed_log_page(&self, after: u64) -> RemoteResult<ManagedLogPage> {
        // The route's cursor is 0 to 20 ASCII digits: exactly every u64.
        self.run(
            Operation::Read,
            self.request_v2(Method::GET, &format!("/managed/log/page/{after}"))?,
            &[],
            |resp| managed_page(resp, after),
        )
    }

    fn managed_retained(&self, target: &str) -> RemoteResult<Vec<u8>> {
        managed_id(target, "invalid content id").map_err(|_| invalid("invalid content id"))?;
        let id = managed_target_id(target);
        let target = target.to_owned();
        self.run(
            Operation::ManagedRetained(&id),
            self.request_v2(Method::GET, &format!("/managed/retained/{target}"))?,
            &[],
            |resp| {
                content_type(resp, BINARY)?;
                let Framing::Length(len) = resp.body().framing else {
                    return Err(protocol("invalid retained metadata"));
                };
                if !(1..=MAX_MANAGED_CONTENT as u64).contains(&len) || etag(resp)? != target {
                    return Err(protocol("invalid retained metadata"));
                }
                let bytes = bytes(resp, len)?;
                // Only a byte-exact retained entry is usable: the read is
                // verified in full before any byte is accepted, like a blob GET.
                match check_hash(&id, &bytes) {
                    Ok(()) => Ok(bytes),
                    Err(_) => Err(RemoteError::downloaded_hash_mismatch(&id, bytes.len())),
                }
            },
        )
    }

    fn managed_seal_sweep(&self) -> RemoteResult<ManagedSweepManifest> {
        let req = self
            .request_v2(Method::POST, "/managed/sweeps")?
            .header(header::CONTENT_TYPE, JSON);
        self.run(Operation::ManagedSweepSeal, req, b"{}", managed_manifest)
    }

    fn managed_reclaim(
        &self,
        manifest: &str,
        request_id: &str,
    ) -> RemoteResult<ManagedSweepReceipt> {
        managed_id(manifest, "invalid manifest id").map_err(|_| invalid("invalid manifest id"))?;
        managed_id(request_id, "invalid request id").map_err(|_| invalid("invalid request id"))?;
        let req = self
            .request_v2(Method::POST, &format!("/managed/sweeps/{manifest}/reclaim"))?
            .header(header::CONTENT_TYPE, JSON);
        let body = serde_json::to_vec(&serde_json::json!({"request_id": request_id}))
            .map_err(|_| invalid("invalid reclaim request"))?;
        self.run(
            Operation::ManagedSweepReclaim,
            req,
            body.as_slice(),
            |resp| {
                let r = managed_receipt(resp)?;
                // Receipt retry identity: the receipt is the completion proof of
                // exactly this request. A replay answers the byte-identical
                // receipt naming our manifest and our request id — a receipt for
                // anything else does not reclaim what we asked about, and
                // accepting it would corrupt exactly-once bookkeeping.
                if r.manifest != manifest || r.request != request_id {
                    return Err(protocol("receipt of another sweep or request"));
                }
                Ok(r)
            },
        )
    }
}

// Only a clean end of the HTTP body in the middle of a frame is a bad page.
// An error from the HTTP reader (including a truncated transfer) retains its cause.
fn fill_frame(reader: &mut impl Read, mut buf: &mut [u8]) -> RemoteResult<()> {
    while !buf.is_empty() {
        match reader.read(buf) {
            Ok(0) => return Err(protocol("truncated frame stream")),
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(read_error(e)),
        }
    }
    Ok(())
}
fn parse_frames(
    mut reader: impl Read,
    after: u64,
    head: u64,
    limit: u32,
    max_bytes: u64,
) -> RemoteResult<LogPage> {
    let mut entries = Vec::new();
    let mut previous = after;
    let mut total = 0;
    loop {
        let mut hdr = [0u8; 28];
        match reader.read(&mut hdr[..1]) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(read_error(e)),
        }
        fill_frame(&mut reader, &mut hdr[1..])?;
        let seq = u64::from_be_bytes(hdr[0..8].try_into().unwrap());
        let len = u32::from_be_bytes(hdr[8..12].try_into().unwrap()) as usize;
        if previous.checked_add(1) != Some(seq) || seq > head {
            return Err(protocol("unexpected frame sequence"));
        }
        total += len as u64;
        if !(1..=MAX_RECORD_BYTES).contains(&len)
            || entries.len() >= limit as usize
            || (!entries.is_empty() && total > max_bytes)
        {
            return Err(protocol("invalid frame or page size"));
        }
        let mut payload = vec![0; len];
        fill_frame(&mut reader, &mut payload)?;
        entries.push(LogEntry {
            seq,
            record_id: hdr[12..28].try_into().unwrap(),
            payload,
        });
        previous = seq;
    }
    if entries.is_empty() && after < head {
        return Err(protocol("empty page behind head"));
    }
    Ok(LogPage {
        entries,
        head_seq: head,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_retains_only_floor_and_reclaims_expired_entry() {
        let token = "registry-release-test-credential-0001";
        let remote = Arc::new(HttpRemote::new("http://registry-release.test", token).unwrap());
        let pool = Arc::downgrade(&remote.pool);
        let owner = Arc::downgrade(&remote);
        let interrupt = Arc::new(crate::TransportInterrupt::default());
        let weak_interrupt = Arc::downgrade(&interrupt);
        let disposable = remote.disposable(interrupt.clone()).unwrap();
        let weak_disposable = Arc::downgrade(&disposable);
        let floor = remote.upload_admission().unwrap();
        let weak_floor = Arc::downgrade(&floor);
        floor.record(Some(Duration::from_secs(60)));
        drop(disposable);
        drop(interrupt);
        drop(remote);
        assert!(owner.upgrade().is_none());
        assert!(pool.upgrade().is_none());
        assert!(weak_disposable.upgrade().is_none());
        assert!(weak_interrupt.upgrade().is_none());
        assert_eq!(
            Arc::strong_count(&floor),
            2,
            "only registry and probe own floor"
        );
        drop(floor);
        let successor = HttpRemote::new("http://registry-release.test:80/v1", token).unwrap();
        assert!(Arc::ptr_eq(
            &weak_floor.upgrade().unwrap(),
            &successor.upload_admission
        ));
        assert!(!successor.upload_admission.remaining().is_zero());

        // A separate already-expired floor is removed by the actual registry
        // lookup, not just by testing the predicate in isolation.
        let expired = HttpRemote::new("http://registry-expiry.test", token).unwrap();
        let weak_expired = Arc::downgrade(&expired.upload_admission);
        expired.upload_admission.record(Some(Duration::ZERO));
        drop(expired);
        let fresh = HttpRemote::new("http://registry-expiry.test:80", token).unwrap();
        assert!(weak_expired.upgrade().is_none());
        assert!(fresh.upload_admission.remaining().is_zero());
    }

    #[test]
    fn chunked_and_content_length_are_not_usable_framing_together() {
        let reply = Response::builder()
            .header(header::TRANSFER_ENCODING, "chunked")
            .header(header::CONTENT_LENGTH, "0")
            .body(())
            .unwrap();
        assert!(validate_reply_framing(&reply).is_err());
    }

    #[test]
    fn production_agent_allows_maximum_long_poll() {
        let client = HttpRemote::new("http://localhost", &"a".repeat(32)).unwrap();
        let config = &client.pool.config;
        assert_eq!(config.max_idle_age(), Duration::from_secs(15));
        let wait = Duration::from_secs(MAX_WAIT_SECONDS.into());
        let budgets = config.timeouts();
        assert!(
            budgets.global.is_some(),
            "progress alone cannot extend the call forever"
        );
        for budget in [
            budgets.recv_response,
            config.timeout_per_read(),
            budgets.per_call,
            budgets.global,
        ] {
            assert!(budget.is_none_or(|t| t > wait));
        }
    }
}
