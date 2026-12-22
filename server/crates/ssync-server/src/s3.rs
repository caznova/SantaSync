//! Incremental backup to, and restore from, an S3-compatible bucket (AWS S3,
//! Cloudflare R2, Backblaze B2): SHA-256, HMAC, SigV4 and the small HTTP/1.1
//! client shared with `replicate`. Every stored object is already client-side
//! ciphertext. A manifest is written only after every object it names.
use std::{
    collections::{BTreeSet, HashSet},
    fs::{self, File},
    io::{Read, Seek, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use axum::{
    body::{Body, Bytes},
    http::{HeaderMap, Method, Request, StatusCode, Uri, header},
};
use futures_util::{StreamExt, TryStreamExt};
use http_body::Body as _;
use hyper::client::conn::http1::SendRequest;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio_util::sync::CancellationToken;

use crate::{
    blobs::{Blobs, Id, MAX},
    checkpoint,
    db::{Db, MAX_VAULT},
    directory::{create_child, sync_dir},
    journal, parse_id,
    readback::Receipt,
    replication::{Local, stored},
};

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// FIPS 180-4 SHA-256.
struct Sha256 {
    state: [u32; 8],
    block: [u8; 64],
    len: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            block: [0; 64],
            len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let at = (self.len % 64) as usize;
            let n = data.len().min(64 - at);
            self.block[at..at + n].copy_from_slice(&data[..n]);
            self.len += n as u64;
            data = &data[n..];
            if at + n == 64 {
                self.compress();
            }
        }
    }

    fn compress(&mut self) {
        let mut w = [0u32; 64];
        for (w, b) in w.iter_mut().zip(self.block.as_chunks::<4>().0) {
            *w = u32::from_be_bytes(*b);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add((e & f) ^ (!e & g))
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let t2 = s0.wrapping_add((a & b) ^ (a & c) ^ (b & c));
            (h, g, f, e) = (g, f, e, d.wrapping_add(t1));
            (d, c, b, a) = (c, b, a, t1.wrapping_add(t2));
        }
        for (s, v) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *s = s.wrapping_add(v);
        }
    }

    fn finish(mut self) -> [u8; 32] {
        let bits = self.len * 8;
        self.update(&[0x80]);
        while self.len % 64 != 56 {
            self.update(&[0]);
        }
        self.update(&bits.to_be_bytes());
        let mut out = [0; 32];
        for (o, s) in out.as_chunks_mut::<4>().0.iter_mut().zip(self.state) {
            *o = s.to_be_bytes();
        }
        out
    }
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finish()
}

/// RFC 2104 HMAC-SHA256.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&sha256(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(&block.map(|b| b ^ 0x36));
    inner.update(data);
    let mut outer = Sha256::new();
    outer.update(&block.map(|b| b ^ 0x5c));
    outer.update(&inner.finish());
    outer.finish()
}

pub struct Credentials<'a> {
    pub access_key_id: &'a str,
    pub secret_access_key: &'a str,
    pub region: &'a str,
    pub service: &'a str,
}

/// The `Authorization` value of an AWS Signature Version 4 request. `path`
/// and `query` are already canonical; `headers` are all signed, lowercase.
pub fn sign_v4(
    c: &Credentials<'_>,
    method: &str,
    path: &str,
    query: &str,
    headers: &[(&str, &str)],
    payload_sha256: &str,
    amz_date: &str,
) -> String {
    let mut headers = headers.to_vec();
    headers.sort_unstable();
    let signed = headers.iter().map(|h| h.0).collect::<Vec<_>>().join(";");
    let canonical: String = headers
        .iter()
        .map(|(k, v)| {
            format!(
                "{k}:{}\n",
                v.split_whitespace().collect::<Vec<_>>().join(" ")
            )
        })
        .collect();
    let request = format!("{method}\n{path}\n{query}\n{canonical}\n{signed}\n{payload_sha256}");
    let day = amz_date.get(..8).unwrap_or_default();
    let scope = format!("{day}/{}/{}/aws4_request", c.region, c.service);
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex::encode(sha256(request.as_bytes()))
    );
    let mut key = hmac_sha256(
        format!("AWS4{}", c.secret_access_key).as_bytes(),
        day.as_bytes(),
    );
    for part in [c.region, c.service, "aws4_request"] {
        key = hmac_sha256(&key, part.as_bytes());
    }
    format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope},SignedHeaders={signed},Signature={}",
        c.access_key_id,
        hex::encode(hmac_sha256(&key, to_sign.as_bytes()))
    )
}

/// `YYYYMMDDTHHMMSS` in UTC and the millisecond remainder.
fn utc(now: SystemTime) -> (String, u32) {
    let t = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let (days, s) = (t.as_secs() / 86_400, t.as_secs() % 86_400);
    // Civil-from-days over 400-year eras starting on 1 March.
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (
        format!(
            "{year:04}{month:02}{day:02}T{:02}{:02}{:02}",
            s / 3600,
            s / 60 % 60,
            s % 60
        ),
        t.subsec_millis(),
    )
}

fn uri_encode(path: &str) -> String {
    let mut out = String::new();
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Read a small secret file through one checked no-follow handle.
pub(crate) fn read_private(path: &Path, what: &str) -> Result<String> {
    let read = || -> Result<String> {
        let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
        let file = File::options()
            .read(true)
            .custom_flags(flags.bits() as i32)
            .open(path)?;
        let m = file.metadata()?;
        ensure!(m.is_file() && m.nlink() == 1, "not a plain regular file");
        ensure!(
            m.uid() == crate::ownership::trusted_uid() || m.uid() == 0,
            "must be owned by the service account or root"
        );
        ensure!(
            matches!(m.mode() & 0o7777, 0o400 | 0o600),
            "must have mode 0600 or 0400"
        );
        ssync_ownership::verify_descriptor(&file).map_err(anyhow::Error::msg)?;
        ensure!(m.len() <= 64 * 1024, "larger than 64 KiB");
        let mut text = String::new();
        file.take(64 * 1024).read_to_string(&mut text)?;
        Ok(text)
    };
    read().with_context(|| format!("{what} {}", path.display()))
}

#[derive(Clone)]
pub(crate) enum Payload {
    Bytes(Bytes),
    /// The first bytes of an append-only file, streamed.
    File(PathBuf, u64),
}

impl Payload {
    pub(crate) fn empty() -> Self {
        Self::Bytes(Bytes::new())
    }
    fn len(&self) -> u64 {
        match self {
            Self::Bytes(b) => b.len() as u64,
            Self::File(_, len) => *len,
        }
    }
    fn sha256(&self) -> Result<String> {
        let mut h = Sha256::new();
        match self {
            Self::Bytes(b) => h.update(b),
            Self::File(path, len) => {
                let mut r = File::open(path)?.take(*len);
                let mut buf = [0; 32768];
                loop {
                    let n = r.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    h.update(&buf[..n]);
                }
            }
        }
        Ok(hex::encode(h.finish()))
    }
    async fn body(&self) -> Result<Body> {
        Ok(match self {
            Self::Bytes(b) => Body::from(b.clone()),
            Self::File(path, len) => Body::from_stream(tokio_util::io::ReaderStream::new(
                tokio::fs::File::open(path).await?.take(*len),
            )),
        })
    }
}

const IDLE: Duration = Duration::from_secs(60);

pub(crate) struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

/// HTTP/1.1 over TCP or TLS to one origin, reusing idle connections.
pub(crate) struct Client {
    tls: Option<tokio_rustls::TlsConnector>,
    host: String,
    port: u16,
    authority: String,
    base: String,
    idle: Mutex<Vec<SendRequest<Body>>>,
}

fn tls_connector(ca: Option<&Path>) -> Result<tokio_rustls::TlsConnector> {
    let path = match ca {
        Some(ca) => ca.to_owned(),
        None => std::env::var_os("SSL_CERT_FILE")
            .map(PathBuf::from)
            .into_iter()
            .chain(
                [
                    "/etc/ssl/certs/ca-certificates.crt",
                    "/etc/pki/tls/certs/ca-bundle.crt",
                    "/etc/ssl/cert.pem",
                ]
                .map(PathBuf::from),
            )
            .find(|p| p.is_file())
            .context("no system CA bundle found; configure a CA file")?,
    };
    let pem = fs::read(&path).with_context(|| format!("CA bundle {}", path.display()))?;
    let certs = rustls_pemfile::certs(&mut pem.as_slice()).collect::<std::io::Result<Vec<_>>>()?;
    let mut roots = rustls::RootCertStore::empty();
    let (added, _) = roots.add_parsable_certificates(certs);
    ensure!(added > 0, "no usable CA certificate in {}", path.display());
    Ok(Arc::new(
        rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
    .into())
}

async fn handshake<S>(io: S) -> Result<SendRequest<Body>>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(io)).await?;
    tokio::spawn(conn);
    Ok(send)
}

impl Client {
    /// `bucket` becomes the leading host label (virtual-hosted S3).
    pub(crate) fn new(url: &str, ca: Option<&Path>, bucket: Option<&str>) -> Result<Self> {
        let uri: Uri = url.parse().context("invalid URL")?;
        let tls = match uri.scheme_str() {
            Some("https") => Some(tls_connector(ca)?),
            Some("http") => None,
            _ => bail!("URL must start with http:// or https://"),
        };
        let authority = uri.authority().context("URL has no host")?;
        ensure!(
            !authority.as_str().contains('@') && uri.query().is_none(),
            "URL must not contain credentials or a query"
        );
        let dot = bucket.map(|b| format!("{b}.")).unwrap_or_default();
        Ok(Self {
            host: format!("{dot}{}", authority.host().trim_matches(['[', ']'])),
            port: authority
                .port_u16()
                .unwrap_or(if tls.is_some() { 443 } else { 80 }),
            authority: format!("{dot}{authority}"),
            base: uri.path().trim_end_matches('/').to_owned(),
            tls,
            idle: Mutex::default(),
        })
    }

    async fn connect(&self) -> Result<SendRequest<Body>> {
        let tcp = tokio::net::TcpStream::connect((self.host.as_str(), self.port)).await?;
        tcp.set_nodelay(true)?;
        match &self.tls {
            None => handshake(tcp).await,
            Some(tls) => {
                let name = rustls::pki_types::ServerName::try_from(self.host.clone())?;
                handshake(tls.connect(name, tcp).await?).await
            }
        }
    }

    /// Send one idempotent request. A 200 body goes to `sink` when given.
    pub(crate) async fn send(
        &self,
        method: &Method,
        target: &str,
        headers: &[(&str, &str)],
        payload: &Payload,
        limit: u64,
        mut sink: Option<&File>,
    ) -> Result<Reply> {
        // The answer follows the whole upload: allow for a 128 KiB/s link.
        let answer = IDLE + Duration::from_secs(payload.len() / (128 * 1024));
        let exchange = async {
            let request = || async {
                let mut r = Request::builder()
                    .method(method)
                    .uri(format!("{}{target}", self.base))
                    .header(header::HOST, &self.authority)
                    .header(header::CONTENT_LENGTH, payload.len());
                for (k, v) in headers {
                    r = r.header(*k, *v);
                }
                anyhow::Ok(r.body(payload.body().await?)?)
            };
            let pooled = self.idle.lock().unwrap().pop();
            let mut reused = None;
            if let Some(mut conn) = pooled
                && conn.ready().await.is_ok()
                && let Ok(r) = within(answer, conn.send_request(request().await?)).await
            {
                reused = Some((conn, r));
            }
            // A pooled connection may have been closed by the peer meanwhile.
            let (conn, response) = match reused {
                Some(r) => r,
                None => {
                    let mut conn = within(IDLE, self.connect()).await?;
                    let r = within(answer, conn.send_request(request().await?)).await?;
                    (conn, r)
                }
            };
            let (parts, mut body) = response.into_parts();
            let mut out = Vec::new();
            let mut total = 0u64;
            while let Some(frame) = within(IDLE, async {
                std::future::poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx))
                    .await
                    .transpose()
            })
            .await?
            {
                let Ok(data) = frame.into_data() else {
                    continue;
                };
                total += data.len() as u64;
                ensure!(total <= limit, "response larger than {limit} bytes");
                match &mut sink {
                    Some(file) if parts.status == StatusCode::OK => file.write_all(&data)?,
                    _ => out.extend_from_slice(&data),
                }
            }
            self.idle.lock().unwrap().push(conn);
            Ok(Reply {
                status: parts.status,
                headers: parts.headers,
                body: out.into(),
            })
        };
        exchange
            .await
            .with_context(|| format!("{method} {}{target}", self.authority))
    }
}

/// Fail a stalled peer instead of hanging a backup or replica forever.
async fn within<T, E: Into<anyhow::Error>>(
    time: Duration,
    work: impl Future<Output = std::result::Result<T, E>>,
) -> Result<T> {
    match tokio::time::timeout(time, work).await {
        Ok(result) => result.map_err(Into::into),
        Err(_) => bail!("timed out"),
    }
}

fn yes() -> bool {
    true
}

/// Private JSON file (mode 0600/0400). Deliberately not `Debug`.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    endpoint: String,
    region: String,
    bucket: String,
    #[serde(default)]
    prefix: String,
    access_key_id: String,
    secret_access_key: String,
    #[serde(default = "yes")]
    path_style: bool,
    /// PEM CA bundle to trust instead of the system roots.
    #[serde(default)]
    ca_file: Option<PathBuf>,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        // A serde error can quote a value, so only its position is reported.
        let mut c: Self = serde_json::from_str(&read_private(path, "S3 config")?).map_err(|e| {
            anyhow!(
                "invalid S3 config at line {} column {}",
                e.line(),
                e.column()
            )
        })?;
        c.prefix = c.prefix.trim_matches('/').to_owned();
        ensure!(
            !c.bucket.is_empty()
                && c.bucket
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b)),
            "invalid S3 bucket name"
        );
        for v in [&c.region, &c.access_key_id, &c.secret_access_key] {
            ensure!(
                !v.is_empty() && v.bytes().all(|b| b.is_ascii_graphic()),
                "empty or invalid S3 region or credential"
            );
        }
        Bucket::new(&c)?;
        Ok(c)
    }
}

struct Bucket<'a> {
    client: Client,
    config: &'a Config,
}

impl<'a> Bucket<'a> {
    fn new(config: &'a Config) -> Result<Self> {
        let client = Client::new(
            &config.endpoint,
            config.ca_file.as_deref(),
            (!config.path_style).then_some(config.bucket.as_str()),
        )
        .context("S3 endpoint")?;
        ensure!(client.base.is_empty(), "S3 endpoint must not have a path");
        Ok(Self { client, config })
    }

    async fn call(
        &self,
        method: Method,
        key: &str,
        payload: Payload,
        limit: u64,
        sink: Option<&File>,
    ) -> Result<Reply> {
        let c = self.config;
        let mut path = String::from("/");
        for part in [if c.path_style { &c.bucket } else { "" }, &c.prefix] {
            if !part.is_empty() {
                path.push_str(part);
                path.push('/');
            }
        }
        let path = uri_encode(&(path + key));
        let hashed = payload.clone();
        let sha = crate::storage_job(move || hashed.sha256()).await??;
        let mut attempt = 0;
        loop {
            let date = utc(SystemTime::now()).0 + "Z";
            let mut headers = vec![
                ("host", self.client.authority.as_str()),
                ("x-amz-content-sha256", &sha),
                ("x-amz-date", &date),
            ];
            let authorization = sign_v4(
                &Credentials {
                    access_key_id: &c.access_key_id,
                    secret_access_key: &c.secret_access_key,
                    region: &c.region,
                    service: "s3",
                },
                method.as_str(),
                &path,
                "",
                &headers,
                &sha,
                &date,
            );
            headers[0] = ("authorization", &authorization);
            if let Some(mut file) = sink {
                file.set_len(0)?;
                file.rewind()?;
            }
            let reply = self
                .client
                .send(&method, &path, &headers, &payload, limit, sink)
                .await;
            let transient = match &reply {
                Ok(r) => r.status.is_server_error() || r.status == StatusCode::TOO_MANY_REQUESTS,
                Err(_) => true,
            };
            if !transient || attempt == 2 {
                return reply;
            }
            attempt += 1;
            tokio::time::sleep(Duration::from_millis(250 << (2 * attempt))).await;
        }
    }

    fn check(reply: Reply, key: &str) -> Result<Reply> {
        if reply.status == StatusCode::OK {
            return Ok(reply);
        }
        let text = String::from_utf8_lossy(&reply.body);
        let code = text
            .split_once("<Code>")
            .and_then(|(_, t)| t.split_once("</Code>"))
            .map_or("no error code", |(code, _)| code);
        bail!("S3 {key}: HTTP {} ({})", reply.status, code.escape_debug())
    }

    async fn put(&self, key: &str, payload: Payload) -> Result<()> {
        // ponytail: one PUT per object (S3 caps it at 5 GiB); add multipart
        // when a journal gets there.
        let r = self.call(Method::PUT, key, payload, 1 << 20, None).await?;
        Self::check(r, key).map(drop)
    }

    /// The object, or `None` when it does not exist.
    async fn get(&self, key: &str, limit: u64) -> Result<Option<Bytes>> {
        let r = self
            .call(Method::GET, key, Payload::empty(), limit.max(1 << 16), None)
            .await?;
        if r.status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(Self::check(r, key)?.body))
    }

    async fn get_exact(&self, key: &str, size: u64, hash: &str) -> Result<Bytes> {
        let body = self
            .get(key, size)
            .await?
            .with_context(|| format!("S3 {key}: missing object"))?;
        ensure!(
            body.len() as u64 == size && blake3::hash(&body).to_hex().as_str() == hash,
            "S3 {key}: size or BLAKE3 mismatch"
        );
        Ok(body)
    }

    async fn has(&self, key: &str, size: u64) -> Result<bool> {
        let r = self
            .call(Method::HEAD, key, Payload::empty(), 0, None)
            .await?;
        if r.status == StatusCode::NOT_FOUND {
            return Ok(false);
        }
        let r = Self::check(r, key)?;
        let length = r.headers.get(header::CONTENT_LENGTH);
        Ok(length.is_some_and(|v| v.as_bytes() == size.to_string().as_bytes()))
    }
}

#[derive(Serialize, Deserialize)]
struct Object {
    size: u64,
    blake3: String,
}

impl Object {
    fn of(bytes: &[u8]) -> Self {
        Self {
            size: bytes.len() as u64,
            blake3: blake3::hash(bytes).to_hex().to_string(),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Entry {
    id: String,
    size: u64,
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    version: u32,
    /// Names `snapshots/<snapshot>/{journal,vault,checkpoint}`.
    snapshot: String,
    log_head: u64,
    journal: Object,
    vault: Option<Object>,
    checkpoint: Option<Object>,
    blobs: Vec<Entry>,
}

const LATEST: &str = "manifests/latest.json";
const MAX_MANIFEST: u64 = 1 << 30;
const PARALLEL: usize = 4;

fn blob_key(id: &str) -> String {
    format!("blobs/{}/{}/{id}", &id[..2], &id[2..4])
}

/// Read side of an open v1 store.
#[derive(Clone)]
pub(crate) struct Source {
    blobs: Arc<Blobs>,
    db: Db,
}

impl Source {
    pub(crate) fn new(blobs: Arc<Blobs>, db: Db) -> Self {
        Self { blobs, db }
    }

    async fn read_blob(&self, id: Id, size: u64) -> Result<Bytes> {
        let (_, mut file) = stored(self.blobs.open_read(id).await)?;
        let bytes = crate::storage_job(move || {
            let mut bytes = Vec::with_capacity(size as usize);
            file.read_to_end(&mut bytes).map(|_| bytes)
        })
        .await??;
        ensure!(
            bytes.len() as u64 == size && blake3::hash(&bytes).as_bytes() == &id,
            "local blob {} is damaged; not backed up",
            hex::encode(id)
        );
        Ok(bytes.into())
    }

    async fn backup(&self, config: &Config) -> Result<String> {
        let s3 = &Bucket::new(config)?;
        let root = self.blobs.directory().root.clone();
        // Capture in dependency order: the journal covers the checkpoint's
        // seq, and the later blob listing covers the journal's references.
        let data = root.clone();
        let slot = crate::storage_job(move || checkpoint::current(&data))
            .await?
            .unwrap_or_else(|e| {
                diagnostic!("S3 backup omits the damaged checkpoint: {e:#}");
                None
            })
            .map(|(slot, body)| checkpoint::encode(&slot.bindings, &body));
        let state = stored(self.db.committed().await)?;
        let blobs = self.blobs.clone();
        let (blobs, _) = stored(crate::storage_job(move || blobs.list(None, usize::MAX)).await?)?;

        let known: HashSet<(String, u64)> = match s3.get(LATEST, MAX_MANIFEST).await? {
            Some(json) => match serde_json::from_slice::<Manifest>(&json) {
                Ok(m) => m.blobs.into_iter().map(|b| (b.id, b.size)).collect(),
                Err(_) => {
                    diagnostic!("S3 latest manifest is unreadable; checking every blob");
                    HashSet::new()
                }
            },
            None => HashSet::new(),
        };
        let entries: Vec<_> = blobs
            .iter()
            .map(|(id, size)| Entry {
                id: hex::encode(id),
                size: *size,
            })
            .collect();
        let absent: Vec<(Id, u64)> = blobs
            .into_iter()
            .filter(|(id, size)| !known.contains(&(hex::encode(id), *size)))
            .collect();
        let uploaded = futures_util::stream::iter(absent)
            .map(|(id, size)| async move {
                let key = blob_key(&hex::encode(id));
                if s3.has(&key, size).await? {
                    return Ok(0);
                }
                let bytes = self.read_blob(id, size).await?;
                s3.put(&key, Payload::Bytes(bytes)).await?;
                anyhow::Ok(1u64)
            })
            .buffer_unordered(PARALLEL)
            .try_fold(0, |a, b| async move { Ok(a + b) })
            .await?;

        let (date, ms) = utc(SystemTime::now());
        let snapshot = format!("{date}{ms:03}Z-head-{}", state.head);
        let at = |name: &str| format!("snapshots/{snapshot}/{name}");
        let path = root.join("journal");
        let mut reader = File::open(&path)?.take(state.bytes);
        let receipt =
            crate::storage_job(move || Receipt::copy(&mut reader, std::io::sink())).await??;
        ensure!(
            receipt.length == state.bytes,
            "journal shorter than its index"
        );
        s3.put(&at("journal"), Payload::File(path, state.bytes))
            .await?;
        let mut vault = None;
        if let Some((_, body)) = state.vault {
            vault = Some(Object::of(&body));
            s3.put(&at("vault"), Payload::Bytes(body.into())).await?;
        }
        let mut checkpoint = None;
        if let Some(object) = slot {
            checkpoint = Some(Object::of(&object));
            s3.put(&at("checkpoint"), Payload::Bytes(object.into()))
                .await?;
        }
        let count = entries.len();
        let manifest: Bytes = serde_json::to_vec(&Manifest {
            version: 1,
            snapshot: snapshot.clone(),
            log_head: state.head,
            journal: Object {
                size: receipt.length,
                blake3: receipt.hash.to_hex().to_string(),
            },
            vault,
            checkpoint,
            blobs: entries,
        })?
        .into();
        let key = format!("manifests/{snapshot}.json");
        s3.put(&key, Payload::Bytes(manifest.clone())).await?;
        s3.put(LATEST, Payload::Bytes(manifest)).await?;
        Ok(format!(
            "s3 backup manifest={key} log_head={} blobs={count} uploaded={uploaded}",
            state.head
        ))
    }
}

/// The background backup of a serving process; a failed pass is reported and
/// retried at the next interval, resuming from the blobs already stored.
pub(crate) async fn drive(
    source: Source,
    config: Config,
    interval: Duration,
    stop: CancellationToken,
) {
    let work = async {
        loop {
            match source.backup(&config).await {
                Ok(done) => diagnostic!("{done}"),
                Err(e) => diagnostic!("S3 backup failed: {e:#}"),
            }
            tokio::time::sleep(interval).await;
        }
    };
    tokio::select! {
        _ = stop.cancelled() => (),
        () = work => (),
    }
}

/// Back up a stopped directory, opened under its LOCK as a server start would.
pub async fn backup(root: &Path, config: &Config, source_stopped: bool) -> Result<String> {
    ensure!(root.join("journal").try_exists()?, "no journal to back up");
    let lock = root.join("LOCK");
    if source_stopped && !lock.try_exists()? {
        File::create_new(lock)?;
    }
    let local = Local::open(root)?;
    let result = Source::new(local.blobs.clone(), local.db.clone())
        .backup(config)
        .await;
    local.close().await?;
    result
}

/// Restore into an absent or empty directory. The journal is installed last:
/// until then no server start accepts the directory.
pub async fn restore(root: &Path, config: &Config, manifest: Option<&str>) -> Result<()> {
    let s3 = &Bucket::new(config)?;
    let key = manifest.unwrap_or(LATEST);
    let key = key
        .strip_prefix(&config.prefix)
        .and_then(|k| k.strip_prefix('/'))
        .unwrap_or(key);
    let json = s3
        .get(key, MAX_MANIFEST)
        .await?
        .with_context(|| format!("S3 {key}: no such manifest"))?;
    let m: Manifest = serde_json::from_slice(&json).context("invalid backup manifest")?;
    ensure!(m.version == 1, "unsupported backup manifest version");
    for b in &m.blobs {
        ensure!(
            parse_id::<32>(&b.id).is_ok() && (1..=MAX).contains(&b.size),
            "invalid blob entry in backup manifest"
        );
    }

    if !root.try_exists()? {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(root)
            .with_context(|| format!("create {}", root.display()))?;
    }
    ensure!(
        fs::read_dir(root)?.next().is_none(),
        "restore destination {} is not empty",
        root.display()
    );
    fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    let root = &root.canonicalize()?;
    let blobs = &create_child(root, "blobs")?;
    let tmp = create_child(root, "tmp")?;
    // ponytail: small blobs are restored loose, one fsync each; append them
    // to packs if restoring very many of them is too slow.
    let leaves: BTreeSet<PathBuf> = futures_util::stream::iter(m.blobs)
        .map(|b| async move {
            let body = s3.get_exact(&blob_key(&b.id), b.size, &b.id).await?;
            let blobs = blobs.clone();
            crate::storage_job(move || {
                let leaf = create_child(&create_child(&blobs, &b.id[..2])?, &b.id[2..4])?;
                let mut file = File::create_new(leaf.join(&b.id))?;
                file.write_all(&body)?;
                file.sync_all()?;
                anyhow::Ok(leaf)
            })
            .await?
        })
        .buffer_unordered(PARALLEL)
        .try_collect()
        .await?;
    let shards: BTreeSet<_> = leaves.iter().filter_map(|l| l.parent()).collect();
    for dir in leaves.iter().map(PathBuf::as_path).chain(shards) {
        sync_dir(dir)?;
    }
    sync_dir(blobs)?;

    let at = |name: &str| format!("snapshots/{}/{name}", m.snapshot);
    let staged = tempfile::Builder::new()
        .prefix(".ssync-")
        .tempfile_in(tmp)?;
    let r = s3
        .call(
            Method::GET,
            &at("journal"),
            Payload::empty(),
            m.journal.size.max(1 << 16),
            Some(staged.as_file()),
        )
        .await?;
    Bucket::check(r, "journal")?;
    staged.as_file().sync_all()?;
    let receipt = Receipt::copy(File::open(staged.path())?, std::io::sink())?;
    ensure!(
        receipt.length == m.journal.size && receipt.hash.to_hex().as_str() == m.journal.blake3,
        "S3 journal: size or BLAKE3 mismatch"
    );
    let scan = journal::scan(&File::open(staged.path())?)?;
    ensure!(
        scan.end == journal::End::Clean && scan.index.head() == m.log_head,
        "S3 journal is not the complete prefix its manifest describes"
    );
    let etag = scan.index.vault.map(|(_, e)| hex::encode(e));
    ensure!(
        etag.as_deref() == m.vault.as_ref().map(|v| v.blake3.as_str()),
        "S3 vault header differs from the journal"
    );
    if let Some(v) = &m.vault {
        ensure!(v.size <= MAX_VAULT as u64, "invalid vault size");
        s3.get_exact(&at("vault"), v.size, &v.blake3).await?;
    }
    if let Some(c) = &m.checkpoint {
        ensure!(c.size <= checkpoint::MAX + 4096, "invalid checkpoint size");
        let object = s3.get_exact(&at("checkpoint"), c.size, &c.blake3).await?;
        checkpoint::install(root, &object)?;
    }
    File::create_new(root.join("LOCK"))?.sync_all()?;
    staged.persist_noclobber(root.join("journal"))?;
    sync_dir(root)?;
    let root = root.clone();
    tokio::task::spawn_blocking(move || {
        crate::finish_restore(&root)?;
        ensure!(crate::verify(&root), "restored directory failed verify");
        Ok(())
    })
    .await?
}

#[test]
fn utc_handles_leap_days_and_year_ends() {
    for (secs, text) in [
        (0, "19700101T000000"),
        (951_782_400, "20000229T000000"),
        (1_440_938_160, "20150830T123600"),
        (1_735_689_599, "20241231T235959"),
    ] {
        assert_eq!(utc(UNIX_EPOCH + Duration::from_secs(secs)).0, text);
    }
}
