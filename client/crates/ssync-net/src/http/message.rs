//! Parse one reply head, then construct the only reader allowed to consume its body.
use super::{socket::Socket, *};
use std::io::{BufRead, Write};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Framing {
    Length(u64),
    Chunked,
    Close,
}

pub(super) fn request_head(req: &Request<&[u8]>) -> io::Result<Vec<u8>> {
    let uri = req.uri();
    let mut head = Vec::new();
    write!(
        head,
        "{} {} HTTP/1.1\r\nHost: {}\r\n",
        req.method(),
        uri.path_and_query().expect("absolute endpoint"),
        uri.authority().expect("validated origin")
    )?;
    if matches!(*req.method(), Method::POST | Method::PUT) {
        write!(head, "Content-Length: {}\r\n", req.body().len())?;
    }
    for (k, v) in req.headers() {
        write!(head, "{k}: ")?;
        head.extend_from_slice(v.as_bytes());
        head.extend_from_slice(b"\r\n");
    }
    head.extend_from_slice(b"\r\n");
    Ok(head)
}

fn invalid_data() -> io::Error {
    io::Error::from(io::ErrorKind::InvalidData)
}
fn line(r: &mut impl BufRead, buf: &mut Vec<u8>, max: usize) -> io::Result<usize> {
    let n = r.take((max - buf.len()) as u64).read_until(b'\n', buf)?;
    if n == 0 || !buf.ends_with(b"\n") {
        return Err(if buf.len() == max {
            invalid_data()
        } else {
            io::ErrorKind::UnexpectedEof.into()
        });
    }
    if !buf.ends_with(b"\r\n") {
        return Err(invalid_data());
    }
    Ok(n)
}

// Count slots as the bounded head is read. httparse still checks every field,
// including extensions, and the builder appends (does not collapse) duplicates.
fn parse_head(buf: &[u8], slots: usize) -> RemoteResult<Response<()>> {
    let invalid = || protocol("invalid HTTP response");
    let mut fields = vec![httparse::EMPTY_HEADER; slots];
    let mut parsed = httparse::Response::new(&mut fields);
    if parsed.parse(buf) != Ok(httparse::Status::Complete(buf.len())) {
        return Err(invalid());
    }
    let version = match parsed.version {
        Some(1) => ureq::http::Version::HTTP_11,
        Some(0) => ureq::http::Version::HTTP_10,
        _ => return Err(invalid()),
    };
    let mut head = Response::builder()
        .version(version)
        .status(parsed.code.ok_or_else(invalid)?);
    for field in parsed.headers {
        head = head.header(field.name, field.value);
    }
    head.body(()).map_err(|_| invalid())
}

pub(super) fn receive(
    s: &mut Socket,
    head_request: bool,
    header_limit: usize,
    header_timeout: Duration,
) -> RemoteResult<Reply<'_>> {
    let (head, framing) = s.within(header_timeout, |s| {
        loop {
            let mut buf = Vec::new();
            if line(s, &mut buf, header_limit).map_err(read_error)? == 2 {
                return Err(protocol("missing HTTP status line"));
            }
            let mut fields = 0;
            while line(s, &mut buf, header_limit).map_err(read_error)? != 2 {
                fields += 1;
            }
            let head = parse_head(&buf, fields)?;
            let framing = validate_reply_framing(&head)?;
            if !head.status().is_informational() || head.status() == 101 {
                break Ok((head, framing));
            }
            if framing != Framing::Close {
                return Err(protocol("framing on informational response"));
            }
        }
    })?;
    if head_request && framing == Framing::Chunked {
        return Err(protocol("unexpected Transfer-Encoding on HEAD"));
    }
    Ok(head.map(|_| Body::new(s, framing, head_request)))
}

enum State {
    Data(u64),
    ChunkSize,
    ChunkData(u64),
    ChunkEnd,
    ToEof,
    Done,
}

enum Source<'a> {
    One(&'a mut Socket),
    Two(super::h2::Reader),
}
impl Read for Source<'_> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::One(s) => s.read(b),
            Self::Two(s) => s.read(b),
        }
    }
}
pub(super) struct Body<'a> {
    socket: Source<'a>,
    pub framing: Framing,
    pub bytes_read: usize, // representation only; not HTTP head, chunk framing or surplus
    state: State,
    size_line: Vec<u8>,
}
impl<'a> Body<'a> {
    fn new(socket: &'a mut Socket, framing: Framing, head_request: bool) -> Self {
        Self::from_source(Source::One(socket), framing, head_request)
    }
    pub fn h2(reader: super::h2::Reader, framing: Framing, head_request: bool) -> Self {
        Self::from_source(Source::Two(reader), framing, head_request)
    }
    fn from_source(socket: Source<'a>, framing: Framing, head_request: bool) -> Self {
        let state = if head_request {
            State::Done
        } else {
            match framing {
                Framing::Length(0) => State::Done,
                Framing::Length(n) => State::Data(n),
                Framing::Chunked => State::ChunkSize,
                Framing::Close => State::ToEof,
            }
        };
        Self {
            socket,
            framing,
            bytes_read: 0,
            state,
            size_line: Vec::new(),
        }
    }
    pub fn complete(&mut self) -> bool {
        matches!(self.state, State::Done)
            && match &mut self.socket {
                Source::One(_) => true,
                Source::Two(s) => s.read(&mut [0]).is_ok_and(|n| n == 0),
            }
    }
    pub fn peer_eof(&mut self) -> bool {
        match &mut self.socket {
            Source::One(s) => s.peer_eof(),
            Source::Two(_) => false,
        }
    }
    // For an unframed 400, bound only the wait for the *first* body byte (or EOF).
    pub fn probe_input(&mut self) -> RemoteResult<()> {
        let Source::One(s) = &mut self.socket else {
            return Ok(());
        };
        s.within(Duration::from_secs(1), |s| s.fill_buf().map(|_| ()))
            .map_err(read_error)
    }
    fn crlf(&mut self) -> io::Result<()> {
        let mut end = [0; 2];
        self.socket.read_exact(&mut end)?;
        if end != *b"\r\n" {
            return Err(invalid_data());
        }
        Ok(())
    }
    fn read_data(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        if dst.is_empty() {
            return Ok(0);
        }
        loop {
            match self.state {
                State::Data(left) | State::ChunkData(left) => {
                    let count = (dst.len() as u64).min(left) as usize;
                    let n = self.socket.read(&mut dst[..count])?;
                    if n == 0 {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                    let rest = left - n as u64;
                    self.state = match (self.framing, rest) {
                        (Framing::Chunked, 0) => State::ChunkEnd,
                        (Framing::Chunked, _) => State::ChunkData(rest),
                        (_, 0) => State::Done,
                        (_, _) => State::Data(rest),
                    };
                    return Ok(n);
                }
                State::ChunkSize => {
                    self.size_line.clear();
                    let Source::One(s) = &mut self.socket else {
                        return Err(invalid_data());
                    };
                    line(*s, &mut self.size_line, 8192)?;
                    let size = field::chunk_size(&self.size_line[..self.size_line.len() - 2])
                        .ok_or_else(invalid_data)?;
                    if size == 0 {
                        // No trailers allowed. EOF after the size line is *not* completion.
                        self.crlf()?;
                        self.state = State::Done;
                    } else {
                        self.state = State::ChunkData(size);
                    }
                }
                State::ChunkEnd => {
                    self.crlf()?;
                    self.state = State::ChunkSize;
                }
                State::ToEof => {
                    let n = self.socket.read(dst)?;
                    if n == 0 {
                        self.state = State::Done;
                    }
                    return Ok(n);
                }
                State::Done => return Ok(0),
            }
        }
    }
}
impl Read for Body<'_> {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        let n = self.read_data(dst)?;
        self.bytes_read += n;
        Ok(n)
    }
}
