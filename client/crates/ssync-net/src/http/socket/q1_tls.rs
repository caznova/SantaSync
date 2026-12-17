//! Q1 transport overhead, TLS layer: the overwrite call tapes of
//! `q1_framing` again, with the session reached the way `Pool::route` reaches
//! it after its TCP connect: tokio-rustls handshake on the pool's own client
//! configuration, ALPN `h2`, then `Session::start_transport`. Every TLS record
//! either side hands to the transport is counted, the handshake apart from the
//! records that carry HTTP/2.
//!
//! The transport is a bounded in-memory pipe: no listener, socket, DNS, TCP or
//! IP. Trust is a certificate generated in the test and given to the client as
//! its only root, so this is not the stock public-trust handshake: a real chain
//! is larger and the real server chooses its own version, suite and tickets.
//! The peer is a rustls acceptor in front of the `q1_framing` stand-in.
use super::super::h2::{Session, TlsGate};
use super::q1_framing::{Meter, TOKEN, replay, serve_h2};
use super::super::*;
use crate::HttpRemote;
use rustls::{
    ServerConfig,
    pki_types::{PrivatePkcs8KeyDer, ServerName},
};
use std::{
    collections::BTreeMap,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};
use ureq::tls::{Certificate, RootCerts, TlsConfig};

const HOST: &str = "q1.invalid";
/// TLS 1.3 cost of one record: 5-byte header, inner content type, 16-byte tag.
const SEAL: u64 = 22;
const APPLICATION_DATA: u8 = 23;

/// Bytes handed to the pipe; by outer content type, `(records, bytes with
/// headers)`; and records by the length in their header.
#[derive(Clone, Default)]
struct Census {
    bytes: u64,
    kinds: BTreeMap<u8, (u64, u64)>,
    lengths: BTreeMap<usize, u64>,
}

impl Census {
    fn since(&self, earlier: &Census) -> Census {
        let mut rest = self.clone();
        rest.bytes -= earlier.bytes;
        for (kind, n) in &earlier.kinds {
            let entry = rest.kinds.get_mut(kind).unwrap();
            *entry = (entry.0 - n.0, entry.1 - n.1);
        }
        rest.kinds.retain(|_, n| n.0 > 0);
        for (length, n) in &earlier.lengths {
            *rest.lengths.get_mut(length).unwrap() -= n;
        }
        rest
    }

    /// The most frequent record sizes, as `plaintext bytes x records`.
    fn common(&self) -> String {
        let mut sizes: Vec<_> = self.lengths.iter().collect();
        sizes.sort_by_key(|&(&length, &n)| (std::cmp::Reverse(n), length));
        (sizes.iter().take(2))
            .map(|(length, n)| format!("{} x {n}", **length - (SEAL as usize - 5)))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn kinds(&self) -> String {
        (self.kinds.iter())
            .map(|(kind, n)| format!("type {kind} x {} ({} bytes)", n.0, n.1))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Streaming TLS record census of one direction.
#[derive(Default)]
struct Records {
    head: Vec<u8>,
    rest: usize,
    seen: Census,
}

impl Records {
    fn feed(&mut self, mut bytes: &[u8]) {
        self.seen.bytes += bytes.len() as u64;
        while !bytes.is_empty() {
            if self.rest > 0 {
                let n = self.rest.min(bytes.len());
                self.rest -= n;
                bytes = &bytes[n..];
                continue;
            }
            let n = (5 - self.head.len()).min(bytes.len());
            self.head.extend_from_slice(&bytes[..n]);
            bytes = &bytes[n..];
            if let [kind, _, _, a, b] = self.head[..] {
                self.rest = usize::from(u16::from_be_bytes([a, b]));
                let entry = self.seen.kinds.entry(kind).or_default();
                entry.0 += 1;
                entry.1 += 5 + self.rest as u64;
                *self.seen.lengths.entry(self.rest).or_default() += 1;
                self.head.clear();
            }
        }
    }

    fn complete(&self) -> bool {
        self.head.is_empty() && self.rest == 0
    }
}

/// One end of the pipe, counting what its owner writes.
struct Tap(DuplexStream, Arc<Mutex<Records>>);

impl AsyncRead for Tap {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for Tap {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.0).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = result {
            self.1.lock().unwrap().feed(&buf[..n]);
        }
        result
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

/// Each side's census when its own handshake call returned, before it wrote
/// any HTTP/2, and what the client negotiated.
#[derive(Default)]
struct Shake {
    client: Option<Census>,
    server: Option<Census>,
    negotiated: String,
}

#[test]
fn q1_small_overwrite_tls_records() {
    assert_eq!(
        overwrite_tls((4 << 20) + 46, 1, 561),
        [8_395_409, 8_389_822]
    );
}

#[test]
#[ignore = "moves 14 x 8 MiB through in-memory TLS; run explicitly"]
fn q1_10gib_delta_overwrite_tls_records() {
    assert_eq!(
        overwrite_tls((8 << 20) + 46, 13, 42_545),
        [117_593_192, 117_526_246]
    );
}

fn overwrite_tls(blob: usize, edited: u64, frame: usize) -> [u64; 2] {
    let cert = rcgen::generate_simple_self_signed(vec![HOST.to_owned()]).unwrap();
    let der = cert.cert.der().clone();
    let mut server = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![der.clone()],
            PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()).into(),
        )
        .unwrap();
    server.alpn_protocols = vec![b"h2".to_vec()];
    let server = Arc::new(server);
    // `Pool::new`'s client configuration; only the trust anchor is the test's.
    let root = Certificate::from_der(&der).to_owned();
    let tls = Pool::new(
        ureq::Agent::config_builder()
            .tls_config(
                TlsConfig::builder()
                    .root_certs(RootCerts::new_with_certs(&[root]))
                    .build(),
            )
            .build(),
    )
    .tls;
    assert_eq!(tls.alpn_protocols, [b"h2".to_vec(), b"http/1.1".to_vec()]);
    // `.invalid` never resolves: a request that missed the seeded session fails.
    let remote = HttpRemote::new(&format!("https://{HOST}"), TOKEN).unwrap();
    let wire = <[Arc<Mutex<Records>>; 2]>::default();
    let shake = Arc::new(Mutex::new(Shake::default()));

    let link = {
        let ([out, back], shake) = (wire.clone(), shake.clone());
        move |peer, lanes, idle| async move {
            let (near, far) = tokio::io::duplex(1 << 16);
            tokio::spawn({
                let shake = shake.clone();
                async move {
                    let accepted = tokio_rustls::TlsAcceptor::from(server)
                        .accept(Tap(far, back.clone()))
                        .await;
                    let Ok(stream) = accepted else { return };
                    shake.lock().unwrap().server = Some(back.lock().unwrap().seen.clone());
                    serve_h2(stream, peer).await;
                }
            });
            // As `Pool::route` continues once its TCP connect has returned.
            let mut stream = tokio_rustls::TlsConnector::from(tls)
                .connect(
                    ServerName::try_from(HOST).unwrap(),
                    RecordIo::new(Tap(near, out.clone())),
                )
                .await?;
            let conn = &stream.get_ref().1;
            if conn.alpn_protocol() != Some(b"h2") {
                return Err(io::Error::other("ALPN did not select h2"));
            }
            {
                let mut shake = shake.lock().unwrap();
                shake.client = Some(out.lock().unwrap().seen.clone());
                shake.negotiated = format!(
                    "{:?} {:?} {:?}",
                    conn.protocol_version().unwrap(),
                    conn.negotiated_cipher_suite().unwrap().suite(),
                    conn.negotiated_key_exchange_group().unwrap().name()
                );
            }
            stream.get_mut().0.unrestricted = true;
            let gate = TlsGate::default();
            stream.get_mut().0.tls_gate = Some(gate.clone());
            // The plaintext census sits where `Wire` hands HTTP/2 to rustls.
            Session::start_transport(Meter(stream, lanes), idle, Some(gate)).await
        }
    };
    let [plain_out, bodies, plain_back] = replay(blob, edited, frame, &remote, link);

    let [out, back] = wire.map(|lane| {
        let lane = lane.lock().unwrap();
        assert!(lane.complete());
        lane.seen.clone()
    });
    let shake = shake.lock().unwrap();
    let (shake_out, shake_back) = (shake.client.clone().unwrap(), shake.server.clone().unwrap());
    let (sealed_out, sealed_back) = (out.since(&shake_out), back.since(&shake_back));
    println!(
        "negotiated: {}; test certificate {} bytes DER, self-signed, the client's only root",
        shake.negotiated,
        der.len()
    );
    assert!(
        shake.negotiated.starts_with("TLSv1_3 "),
        "{}",
        shake.negotiated
    );
    println!(
        "handshake, client-written: {} bytes: {}",
        shake_out.bytes,
        shake_out.kinds()
    );
    println!(
        "handshake, server-written (with session tickets): {} bytes: {}",
        shake_back.bytes,
        shake_back.kinds()
    );
    // Once a side's handshake call has returned, all it writes is HTTP/2 in
    // application-data records: no ticket, key update or alert is mixed in.
    let mut seal = [0; 2];
    for (i, (label, sealed, plain)) in [
        ("client", &sealed_out, plain_out),
        ("server", &sealed_back, plain_back),
    ]
    .into_iter()
    .enumerate()
    {
        let records = sealed.kinds[&APPLICATION_DATA].0;
        assert_eq!(sealed.kinds.len(), 1, "{}", sealed.kinds());
        assert_eq!(sealed.bytes, plain + SEAL * records, "{label}");
        seal[i] = sealed.bytes - plain;
        println!(
            "payload, {label}-written: {} encrypted bytes in {records} records = {plain} \
             HTTP/2 plaintext + {} TLS record overhead ({SEAL} per record)",
            sealed.bytes, seal[i]
        );
    }
    // rustls seals each write it is given: a full DATA frame (9 + 16,384
    // bytes) reaches it as two writes and leaves as two records.
    println!(
        "  most frequent client-written records (plaintext bytes x records): {}",
        sealed_out.common()
    );
    let handshake = shake_out.bytes + shake_back.bytes;
    println!(
        "request bodies {bodies}; encrypted total both ways {} = bodies + {} request metadata \
         and framing + {plain_back} stand-in replies + {} TLS record overhead + {handshake} \
         handshake",
        out.bytes + back.bytes,
        plain_out - bodies,
        seal[0] + seal[1],
    );
    assert!(handshake < 8 << 10, "{handshake}");
    assert!((seal[0] + seal[1]) * 100 < bodies, "{seal:?}");
    [plain_out, bodies]
}
