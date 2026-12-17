use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::{
    fmt::Debug,
    io::{BufReader, Write},
    net::{TcpStream, ToSocketAddrs},
    time::Duration,
};
use ureq::http::{HeaderMap, Uri, uri::Authority};
#[path = "client/response.rs"]
pub(crate) mod response;

use crate::wire::blob_id;

pub const OCTETS: &str = "application/octet-stream";
pub const JSON: &str = "application/json";
pub const FRAMES: &str = "application/vnd.ssync.log-frames";

pub fn equal<T: Debug + PartialEq>(expected: T, got: T) -> Result<()> {
    ensure!(expected == got, "expected {expected:?}, got {got:?}");
    Ok(())
}

pub fn exact_bytes(expected: &[u8], got: &[u8]) -> Result<()> {
    ensure!(
        expected == got,
        "expected {} bytes BLAKE3 {}, got {} bytes BLAKE3 {}",
        expected.len(),
        blob_id(expected),
        got.len(),
        blob_id(got)
    );
    Ok(())
}

/// Applies to every status, including HEAD and the raw bare-400 exception.
pub(crate) fn reply_codings(headers: &HeaderMap) -> Result<()> {
    ensure!(
        !headers.contains_key("trailer"),
        "response announces trailers"
    );
    for value in headers.get_all("content-encoding") {
        ensure!(
            value
                .to_str()?
                .split(',')
                .all(|v| v.trim().eq_ignore_ascii_case("identity")),
            "unsupported response content coding"
        );
    }
    let mut transfer = headers.get_all("transfer-encoding").iter();
    if let Some(value) = transfer.next() {
        ensure!(
            transfer.next().is_none() && value.to_str()?.trim().eq_ignore_ascii_case("chunked"),
            "unsupported response transfer coding"
        );
    }
    Ok(())
}

pub struct Reply {
    pub status: u16,
    pub(crate) headers: HeaderMap,
    pub body: Vec<u8>,
}

type RawObject<'a> = std::collections::BTreeMap<String, &'a serde_json::value::RawValue>;

fn project(object: &RawObject<'_>, fields: &[&str]) -> Result<Value> {
    let mut selected = serde_json::Map::new();
    for &name in fields {
        if let Some(raw) = object.get(name) {
            selected.insert(name.to_owned(), serde_json::from_str(raw.get())?);
        }
    }
    Ok(Value::Object(selected))
}

impl Reply {
    pub(crate) fn check_put_etag(&self, method: &str, sent: &[u8]) -> Result<()> {
        if method == "PUT" && self.headers.contains_key("etag") {
            ensure!(
                self.headers.get_all("etag").iter().count() == 1,
                "ambiguous PUT ETag"
            );
            equal(
                format!("\"{}\"", blob_id(sent)).as_str(),
                self.header("etag")?,
            )?;
        }
        Ok(())
    }
    pub fn status(&self, expected: u16) -> Result<()> {
        if self.status != expected {
            let code = serde_json::from_slice::<Value>(&self.body)
                .ok()
                .and_then(|j| j.pointer("/error/code")?.as_str().map(str::to_owned));
            bail!(
                "expected HTTP {expected}, got HTTP {} (error code {code:?})",
                self.status
            );
        }
        Ok(())
    }

    pub fn header(&self, name: &str) -> Result<&str> {
        self.headers
            .get(name)
            .with_context(|| format!("expected header {name}, got none"))?
            .to_str()
            .with_context(|| format!("expected ASCII {name}, got invalid header"))
    }

    pub fn media(&self, expected: &str) -> Result<()> {
        ensure!(
            self.headers.get_all("content-type").iter().count() == 1,
            "expected one Content-Type field"
        );
        let got: mime::Mime = self
            .header("content-type")?
            .trim()
            .parse()
            .context("invalid Content-Type")?;
        ensure!(
            got.essence_str().eq_ignore_ascii_case(expected),
            "expected Content-Type {expected}, got {got:?}"
        );
        Ok(())
    }

    fn object(&self, status: u16) -> Result<RawObject<'_>> {
        self.status(status)?;
        self.media(JSON)?;
        // RawValue validates even deeply nested unused values without converting numbers.
        serde_json::from_str(std::str::from_utf8(&self.body)?).context("expected UTF-8 JSON object")
    }

    pub fn fields(&self, status: u16, fields: &[&str]) -> Result<Value> {
        project(&self.object(status)?, fields)
    }

    pub fn json(&self, status: u16) -> Result<Value> {
        self.fields(status, &["seq"])
    }

    fn error_fields(&self, status: u16) -> Result<Value> {
        let object = self.object(status)?;
        let error: RawObject =
            serde_json::from_str(object.get("error").context("missing error")?.get())?;
        let error = project(&error, &["code", "message"])?;
        let mut j = if status == 409 && error["code"] == "head_mismatch" {
            project(&object, &["head"])?
        } else {
            serde_json::json!({})
        };
        j["error"] = error;
        Ok(j)
    }

    pub fn error(&self, status: u16, code: &str) -> Result<Value> {
        let j = self.error_fields(status)?;
        equal(Some(code), j.pointer("/error/code").and_then(Value::as_str))?;
        Ok(j)
    }

    /// Also validate *unexpected* errors. In particular a 500/507 may occur, but a
    /// URL-only client cannot safely induce one. A valid envelope never turns it into a pass.
    pub(crate) fn validate_envelope(&self, method: &str) -> Result<()> {
        reply_codings(&self.headers)?;
        if method == "PUT" && (200..300).contains(&self.status) {
            ensure!(
                !self.headers.contains_key("transfer-encoding"),
                "successful PUT used a transfer coding"
            );
            ensure!(self.body.is_empty(), "successful PUT returned a body");
            equal("0", self.header("content-length")?)?;
        }
        if (200..300).contains(&self.status) || method == "HEAD" {
            return Ok(());
        }
        let j = self.error_fields(self.status)?;
        let code = j
            .pointer("/error/code")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .context("expected nonempty error.code, got missing or invalid field")?;
        ensure!(
            j.pointer("/error/message")
                .and_then(Value::as_str)
                .is_some_and(|m| !m.trim().is_empty()),
            "expected human-readable error.message, got missing, empty or non-string field"
        );
        let expected = match self.status {
            400 => "bad_request",
            401 => "unauthorized",
            404 => "not_found",
            409 if code == "head_mismatch" => {
                number(&j, "head")?;
                "head_mismatch"
            }
            409 => "record_id_conflict",
            411 => "length_required",
            412 => "precondition_failed",
            413 => "too_large",
            416 => "range_not_satisfiable",
            422 => "hash_mismatch",
            500 => "internal",
            507 => "insufficient_storage",
            _ => return Ok(()), // Still require an envelope, e.g. for a 405 on DELETE.
        };
        equal(expected, code)
    }
}

pub fn number(j: &Value, field: &str) -> Result<u64> {
    j[field]
        .as_u64()
        .with_context(|| format!("expected unsigned integer {field}, got {:?}", j.get(field)))
}

pub struct Client {
    pub authority: Authority,
    pub token: String,
}

impl Client {
    pub fn new(url: &str, token: String) -> Result<Self> {
        let uri: Uri = url.parse()?;
        ensure!(
            uri.scheme_str() == Some("http") && uri.path() == "/" && uri.query().is_none(),
            "expected --url http://host[:port]"
        );
        let authority = uri.authority().context("missing URL host")?.clone();
        ensure!(
            !authority.as_str().contains('@'),
            "unexpected URL credentials"
        );
        ensure!(
            token.len() >= 32
                && token
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c)),
            "expected protocol-v1 token"
        );
        Ok(Self { authority, token })
    }

    pub fn send(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        bearer: Option<&str>,
        bytes: &[u8],
    ) -> Result<Reply> {
        let socket = self.socket()?;
        socket.set_read_timeout(Some(Duration::from_secs(75)))?;
        let mut r = BufReader::new(socket);
        let mut request = format!(
            "{method} /v1{path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n",
            self.authority
        );
        if let Some(token) = bearer {
            request.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        for (k, v) in headers {
            request.push_str(&format!("{k}: {v}\r\n"));
        }
        let chunked = headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("transfer-encoding"));
        if matches!(method, "PUT" | "POST")
            && !chunked
            && !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        {
            request.push_str(&format!("Content-Length: {}\r\n", bytes.len()));
        }
        request.push_str("\r\n");
        r.get_mut().write_all(request.as_bytes())?;
        let expect = headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("expect"));
        let mut pending = if expect {
            Some(response::head(&mut r)?)
        } else {
            None
        };
        if pending.as_ref().is_none_or(|p| p.status == 100) {
            pending = None;
            if chunked {
                if !bytes.is_empty() {
                    write!(r.get_mut(), "{:x}\r\n", bytes.len())?;
                    r.get_mut().write_all(bytes)?;
                    r.get_mut().write_all(b"\r\n")?;
                }
                r.get_mut().write_all(b"0\r\n\r\n")?;
            } else {
                r.get_mut().write_all(bytes)?;
            }
        }
        let head = match pending {
            Some(h) => h,
            None => response::head(&mut r)?,
        };
        let reply = response::body(&mut r, head, method, 40 << 20)?;
        reply.check_put_etag(method, bytes)?;
        reply
            .validate_envelope(method)
            .with_context(|| format!("{method} {path} HTTP {} error envelope", reply.status))?;
        Ok(reply)
    }

    pub fn get(&self, path: &str) -> Result<Reply> {
        self.read("GET", path, &[])
    }

    pub fn read(&self, method: &str, path: &str, headers: &[(&str, &str)]) -> Result<Reply> {
        self.send(method, path, headers, Some(&self.token), &[])
    }

    pub fn upload(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        media: &str,
        bytes: &[u8],
    ) -> Result<Reply> {
        let len = bytes.len().to_string();
        let mut h = headers.to_vec();
        h.extend([("content-length", len.as_str()), ("content-type", media)]);
        if bytes.len() >= 1024 * 1024 {
            h.push(("expect", "100-continue"));
        }
        self.send(method, path, &h, Some(&self.token), bytes)
    }

    pub fn socket(&self) -> Result<TcpStream> {
        let host = self
            .authority
            .host()
            .trim_start_matches('[')
            .trim_end_matches(']');
        let addresses = (host, self.authority.port_u16().unwrap_or(80)).to_socket_addrs()?;
        let mut last_error = None;
        for addr in addresses {
            match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
                Ok(stream) => {
                    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
                    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
                    return Ok(stream);
                }
                Err(e) => last_error = Some(e),
            }
        }
        bail!("expected raw HTTP connection, got {last_error:?}");
    }

    pub fn stats(&self) -> Result<Value> {
        self.get("/stats")?.fields(
            200,
            &[
                "protocol",
                "server_version",
                "vault_initialized",
                "log_bytes",
                "log_head",
                "blob_bytes",
                "blob_count",
            ],
        )
    }
    pub fn head(&self) -> Result<u64> {
        number(&self.get("/log/head")?.json(200)?, "seq")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use ureq::http::HeaderValue;

    fn reply(status: u16, body: Value) -> Reply {
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-type",
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        headers.insert("x-future-header", HeaderValue::from_static("unexpected"));
        Reply {
            status,
            headers,
            body: serde_json::to_vec(&body).unwrap(),
        }
    }

    #[test]
    fn additive_fields_and_headers_are_ignored() {
        let r = reply(201, json!({"seq":123,"future":{"nested":true}}));
        assert_eq!(number(&r.json(201).unwrap(), "seq").unwrap(), 123);
        let r = reply(
            409,
            json!({"head":9,"future":[],"error":{"code":"head_mismatch","message":"behind","extra":false}}),
        );
        r.validate_envelope("POST").unwrap();
        assert_eq!(r.error(409, "head_mismatch").unwrap()["head"], 9);
    }

    #[test]
    fn unused_values_are_syntax_only_even_in_error_objects() {
        let nested = format!("{}1e9999{}", "[".repeat(300), "]".repeat(300));
        let mut r = reply(404, Value::Null);
        let body = format!(
            r#"{{"head":{nested},"head":1e400,"error":{{"code":"not_found","message":"missing","new":{nested}}}}}"#
        );
        r.body = body.clone().into_bytes();
        r.validate_envelope("POST").unwrap();
        r.body = body.replace("1e9999", "01").into_bytes();
        assert!(r.validate_envelope("POST").is_err());
        r.status = 409;
        r.body = body.replace("not_found", "head_mismatch").into_bytes();
        assert!(r.validate_envelope("POST").is_err());
    }

    #[test]
    fn fault_envelopes_must_match_status_and_include_message() {
        for (status, code) in [(500, "internal"), (507, "insufficient_storage")] {
            let valid = reply(
                status,
                json!({"error":{"code":code,"message":"write failed"}}),
            );
            valid.validate_envelope("PUT").unwrap();
            assert!(valid.status(201).is_err());
            for error in [
                json!({"code":"wrong","message":"failed"}),
                json!({"code":code,"message":" "}),
                json!({"code":code}),
            ] {
                assert!(
                    reply(status, json!({"error":error}))
                        .validate_envelope("PUT")
                        .is_err()
                );
            }
        }
    }

    #[test]
    fn empty_success_still_requires_an_explicit_length() {
        let mut r = reply(200, Value::Null);
        r.body.clear();
        assert!(r.validate_envelope("PUT").is_err());
        r.headers
            .insert("content-length", HeaderValue::from_static("0"));
        r.validate_envelope("PUT").unwrap();
    }

    #[test]
    fn head_mismatch_requires_top_level_u64() {
        for head in [Value::Null, json!(-1), json!("3")] {
            let r = reply(
                409,
                json!({"head":head,"error":{"code":"head_mismatch","message":"stale","head":3}}),
            );
            assert!(r.validate_envelope("POST").is_err());
        }
    }
}
