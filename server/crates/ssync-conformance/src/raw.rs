//! Small replies to hand-written requests use the same framing checks.
use crate::client::{Reply, equal, response};
use anyhow::Result;
use std::{
    io::{BufReader, Read},
    net::TcpStream,
    time::Duration,
};

pub fn reply(s: TcpStream, require_close_on_400: bool) -> Result<Reply> {
    let mut r = BufReader::new(s);
    let head = response::head(&mut r)?;
    if require_close_on_400 && head.status == 400 {
        r.get_ref().set_read_timeout(Some(Duration::from_secs(3)))?;
    }
    let reply = response::body(&mut r, head, "", 1 << 20)?;
    if require_close_on_400 && reply.status == 400 && reply.body.is_empty() {
        equal(0, r.read(&mut [0])?)?;
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, net::TcpListener};

    #[test]
    fn raw_json_does_not_discard_ambiguous_media_types() {
        for (value, valid) in [
            ("application/json; p=\"one,two\"", true),
            ("application/json; charset=utf-8, text/plain", false),
            ("application/json\r\nContent-Type: application/json", false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let reader = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (mut writer, _) = listener.accept().unwrap();
            write!(
                writer,
                "HTTP/1.1 200 OK\r\nContent-Type: {value}\r\nContent-Length: 2\r\n\r\n{{}} "
            )
            .unwrap();
            drop(writer);
            assert_eq!(reply(reader, false).unwrap().json(200).is_ok(), valid);
        }
    }

    #[test]
    fn forbidden_reply_metadata_also_fails_raw_and_bare_errors() {
        for status in [201, 400, 500] {
            for bad in [
                "Transfer-Encoding: gzip",
                "Content-Encoding: identity\r\nContent-Encoding: br",
                "Trailer: X-Digest",
            ] {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let reader = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
                let (mut writer, _) = listener.accept().unwrap();
                write!(
                    writer,
                    "HTTP/1.1 {status} reply\r\n{bad}\r\nContent-Length: 0\r\n\r\n"
                )
                .unwrap();
                drop(writer);
                assert!(reply(reader, true).is_err(), "accepted {status} with {bad}");
            }
        }
    }
}
