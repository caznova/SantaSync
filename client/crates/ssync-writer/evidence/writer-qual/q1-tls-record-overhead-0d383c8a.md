# Q1 TLS record overhead of the small 1% overwrite fixture — 2026-12-13

Test-only change on client `0d383c8ac38ea0d2b2ae660e57df0f65b8ec0b61`. macOS arm64, Rust 1.94.1, release, locked and offline; rustls 0.23.46, tokio-rustls 0.26.6, h2 0.4.21. Follows `q1-h2-framing-overhead-55b201af.md`, which left TLS unmeasured.

## What this is, and is not

**Synthetic, in-memory TLS 1.3 with a certificate made by the test.** `ssync-net` test `q1_small_overwrite_tls_records` replays the small fixture's request list (one edited 4 MiB chunk, 561 B record, one lost PUT and one lost append) over a `tokio::io::duplex(65536)` pipe. Each end of the pipe counts the TLS records its owner writes, so these are the encrypted bytes handed to the transport in both directions.

It is **not** a measurement of the stock public-trust handshake, a LAN, TCP or IP, and it does not prove the `<2% wire` gate (`docs/PHASE3_PLAN.md:89`):

- No listener, socket, DNS, TCP or IP. Headers, ACKs and retransmissions below TLS are not measured.
- Trust is a 354–356 B self-signed P-256 certificate generated per run and installed as the client's only root. Handshake size varies with the certificate chain, TLS configuration and session resumption. The measured range is not a lower bound for deployed handshakes.
- The peer is a rustls acceptor with default settings in front of the hyper stand-in of `q1_framing`, not the server. The server's TLS version, suite, tickets and record sizes are its own; the server-written numbers below are the stand-in's.
- The original run covered only the small fixture. See the separate request-shape follow-up below.

Client side under measurement: the `ClientConfig` built by `Pool::new` (only the root differs), then the same calls `Pool::route` makes after its TCP connect: `TlsConnector::connect` over `RecordIo`, ALPN check, `unrestricted`, `TlsGate`, `Session::start_transport`. A pass-through plaintext census sits between `Wire` and the TLS stream; `Wire` only calls `poll_write`, so it does not change what rustls is given.

Negotiated in every run: TLS 1.3, `TLS13_AES_256_GCM_SHA384`, X25519, ALPN `h2`.

## Handshake

Each side's count is taken when its own handshake call returns, before it writes any HTTP/2.

| | Bytes | Records |
|---|---:|---|
| Client-written | 335 | ClientHello 255, ChangeCipherSpec 6, encrypted Finished 74 |
| Server-written | 855 – 859 | ServerHello 127, ChangeCipherSpec 6, two encrypted records 722 – 726 |
| **Both** | **1,190 – 1,194** | |

The server-written range is the certificate and signature encodings changing by a few bytes per generated key. One of its two encrypted records is rustls' default session tickets: with `send_tls13_tickets = 0` (a one-off check, not committed) that record disappears and the server writes 673 B.

## Payload records

After the handshake every record in both directions is application data carrying HTTP/2. The test asserts, per direction, encrypted bytes = HTTP/2 plaintext + 22 × records (5 B header, 1 B inner type, 16 B tag).

| | Client-written | Server-written (stand-in) |
|---|---:|---:|
| Encrypted bytes | 8,418,355 | 3,636 – 3,728 |
| Records | 1,043 | 15 – 18 |
| HTTP/2 plaintext | 8,395,409 | 3,306 – 3,332 |
| **TLS record overhead** | **22,946** | **330 – 396** |

Request bodies are 8,389,822 B, and the plaintext equals `q1_small_overwrite_request_framing` (asserted). Client-written TLS record overhead is 0.2735% of the request bodies. Everything encrypted, both ways and with the handshake, is 8,423,183 – 8,423,276 B in the individually reported totals: bodies + 5,587 B request metadata and framing + the stand-in's replies + 23,276 – 23,342 B TLS record overhead + the handshake, about 0.40% over the bodies.

Client-written numbers were identical in every run. The stand-in's vary with pipe scheduling (one 13 B WINDOW_UPDATE more or less, and how its writes group into records).

## Two records per DATA frame

Of the 1,043 client records, 512 seal 1,024 B and 512 seal 15,369 B. Together that is 16,393 B: one full DATA frame (9 B header + 16,384 B). h2 hands a full frame to the transport in two writes and rustls seals each write as its own record, so each full frame costs 44 B rather than 22 B. Packing the stream into full 16,384 B records would take about half the records, roughly 11 KB instead of 22.9 KB here. This is reported, not changed: the change set is test-only.

## Measured follow-up at base 6061f288: synthetic 10 GiB overwrite request shape only

`q1_10gib_delta_overwrite_tls_records` uses the same in-memory TLS/h2 replay with 13 edited chunks, 14 PUT attempts (8 MiB + 46 B each) and a 42,545 B log frame. It generates 117,526,246 B of request bodies, not a 10 GiB file. One observed run (TLS 1.3, TLS13_AES_256_GCM_SHA384, X25519, 354 B self-signed DER):

| Writer | h2 B | Post-handshake records | TLS overhead B | Encrypted h2 B | Separate handshake B |
|---|---:|---:|---:|---:|---:|
| Client | 117,593,192 | 14,389 | 316,558 | 117,909,750 | 335 |
| Stand-in | 46,373 | 87 | 1,914 | 48,287 | 855 including tickets |

Client h2 includes 66,946 B beyond bodies. Both directions total 117,958,037 B after handshake, or 117,959,227 B including 1,190 B of handshake traffic. Counts can vary with scheduling and certificate generation. No sockets, server, NAS, public-trust validation or wire qualification.

The command below passed all four Q1 tests in the deny-network profile. Before exec of Cargo, `sandbox_check` on the same PID returned 1 for network-outbound, network-inbound and network-bind, and 0 for file-read-data (filter 0); no socket probes needed.

## Reproduce (original small-fixture checks below)

Under `sandbox-exec` with `(version 1)(allow default)(deny network*)`; in the same profile, loopback bind, loopback and external connect, DNS lookup, UDP send and unix-socket bind were all refused before the runs:

```
cargo test --release --locked --offline -p ssync-net --lib q1_ -- --include-ignored --nocapture --test-threads=1
```

All three tests passed: the new TLS test and both `q1_framing` tests, whose request numbers are unchanged after `q1_framing` was split so the TLS test could share its replay (8,395,409 and 117,593,192 B). The retained `pipe_mxl5gqc16fxl` log shows 62 sandboxed TLS repeats (12 and 20 on earlier binaries, 30 on the final binary), separate from the suite runs. The ranges above use reported values with tickets enabled; the repeat summaries do not list every combined total. `cargo clippy` on the crate's lib tests and `cargo fmt --check` are clean. The rest of the `ssync-net` suite binds loopback listeners and was not run.
