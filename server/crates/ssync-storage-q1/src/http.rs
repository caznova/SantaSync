//! Minimal blocking HTTP/1.1 client over loopback TCP. One keep-alive
//! connection per worker; no proxy, TLS or compression.
use anyhow::{Context, Result, bail};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    time::Duration,
};

pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn json(&self) -> Result<serde_json::Value> {
        serde_json::from_slice(&self.body).context("reply is not JSON")
    }

    pub fn expect(self, status: u16) -> Result<Self> {
        if self.status != status {
            bail!(
                "expected HTTP {status}, got {}: {}",
                self.status,
                String::from_utf8_lossy(&self.body[..self.body.len().min(300)])
            );
        }
        Ok(self)
    }
}

pub struct Conn {
    addr: SocketAddr,
    token: String,
    timeout: Duration,
    stream: Option<BufReader<TcpStream>>,
}

impl Conn {
    pub fn new(addr: SocketAddr, token: &str, timeout: Duration) -> Self {
        Self {
            addr,
            token: token.to_owned(),
            timeout,
            stream: None,
        }
    }

    fn connect(&mut self) -> Result<&mut BufReader<TcpStream>> {
        if self.stream.is_none() {
            let s = TcpStream::connect_timeout(&self.addr, self.timeout)?;
            s.set_nodelay(true)?;
            s.set_read_timeout(Some(self.timeout))?;
            s.set_write_timeout(Some(self.timeout))?;
            self.stream = Some(BufReader::new(s));
        }
        Ok(self.stream.as_mut().expect("connected"))
    }

    /// Send one request. Every request the harness sends is idempotent by
    /// content id or request id, so a reused connection that the server
    /// already closed is retried once on a fresh connection.
    pub fn request(
        &mut self,
        method: &str,
        path: &str,
        content_type: Option<&str>,
        body: &[u8],
        extra: &[(&str, &str)],
    ) -> Result<Reply> {
        let reused = self.stream.is_some();
        match self.once(method, path, content_type, body, extra) {
            Ok(r) => Ok(r),
            Err(e) if reused && e.downcast_ref::<Stale>().is_some() => {
                self.stream = None;
                self.once(method, path, content_type, body, extra)
            }
            Err(e) => {
                self.stream = None;
                Err(e)
            }
        }
    }

    fn once(
        &mut self,
        method: &str,
        path: &str,
        content_type: Option<&str>,
        body: &[u8],
        extra: &[(&str, &str)],
    ) -> Result<Reply> {
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n",
            self.addr, self.token
        );
        if let Some(ct) = content_type {
            head.push_str(&format!("Content-Type: {ct}\r\n"));
        }
        if method != "GET" && method != "HEAD" {
            head.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        for (k, v) in extra {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        let stream = self.connect()?;
        let sent = stream
            .get_mut()
            .write_all(head.as_bytes())
            .and_then(|()| stream.get_mut().write_all(body));
        if sent.is_err() {
            return Err(Stale.into());
        }
        let mut line = String::new();
        if stream.read_line(&mut line).unwrap_or(0) == 0 {
            return Err(Stale.into());
        }
        let status: u16 = line
            .split_whitespace()
            .nth(1)
            .context("malformed status line")?
            .parse()?;
        let mut headers = Vec::new();
        loop {
            line.clear();
            stream.read_line(&mut line)?;
            let l = line.trim_end();
            if l.is_empty() {
                break;
            }
            let (k, v) = l.split_once(':').context("malformed header")?;
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
        }
        let find = |n: &str| headers.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
        let close = find("connection").is_some_and(|v| v.eq_ignore_ascii_case("close"));
        let mut out = Vec::new();
        if method == "HEAD" || status == 204 || status == 304 {
        } else if let Some(len) = find("content-length") {
            out.resize(len.parse()?, 0);
            stream.read_exact(&mut out)?;
        } else if find("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
            loop {
                line.clear();
                stream.read_line(&mut line)?;
                let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or(""), 16)?;
                let start = out.len();
                out.resize(start + size, 0);
                stream.read_exact(&mut out[start..])?;
                line.clear();
                stream.read_line(&mut line)?;
                if size == 0 {
                    break;
                }
            }
        } else {
            stream.read_to_end(&mut out)?;
            self.stream = None;
        }
        if close {
            self.stream = None;
        }
        Ok(Reply {
            status,
            headers,
            body: out,
        })
    }
}

#[derive(Debug)]
struct Stale;
impl std::fmt::Display for Stale {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("connection closed before a reply")
    }
}
impl std::error::Error for Stale {}
