# Q1 HTTP/2 framing overhead of the 10 GiB 1% overwrite — 2026-12-13

Test-only changes on client `55b201afa56a21425435a451e11b21d7086ec50c` and server `c5264816a34c8f45b4e76b64ebdcea59f3af8e3b` (server branch `test/q1-h2-reply-framing-tmxl4irqr`, commit `12bb75fa6051f34e4c9c608bf0777a9c4314f2db`). macOS 27.0.1 arm64, Rust 1.94.1, release, locked and offline. No 10 GiB run was repeated: the measurement replays the overwrite's request list with generated bodies of the recorded sizes.

## What this is, and is not

**Synthetic, in-memory, plaintext HTTP/2.** Each side's production HTTP/2 stack wrote into a `tokio::io::duplex` pipe and a frame census counted the bytes handed to that pipe. There was no listener, socket, DNS, TLS, TCP or IP. These are **not LAN or TLS wire bytes**: TLS record and handshake bytes, TCP/IP headers, ACKs and retransmissions are not measured. The `<2% wire` gate (`docs/PHASE3_PLAN.md:89`) is therefore still not proven; this closes only the HTTP/2 metadata and framing part of the gap.

The two directions were measured in separate processes, each against a stand-in for the other side:

| Direction | Encoder under measurement | Peer |
|---|---|---|
| Request | `HttpRemote` request construction → `h2::Session` → `Wire` (`ssync-net`, production code path after the dial) | hyper server with the server's HTTP/2 settings and canned replies |
| Response | production v1 router behind `transport::driven` / `auto_config` (`ssync-server`) | hyper client with `ssync-net`'s windows and header list |

## Request list

`ssync-core` test `q1_delta_ops` records every `Remote` call Core makes for the faulted overwrite and asserts the exact list. It does not grow with the file's chunk count; only the PUT count follows the edited chunks:

```
get_vault, read_log(after=1, limit=4096, max_bytes=8388608)
put_blob (lost), put_blob x <edited>
get_vault, read_log
stats
append_log (lost), append_log
get_vault, read_log (one record)
```

No health, features, checkpoint, HEAD, missing-list or batch call. For the 10 GiB shape: 13 edited 8 MiB chunks (14 PUT attempts of 8,388,654 B) and two attempts of a 42,545 B log frame, 117,526,246 request body bytes, equal to the attempted total in `q1-core-delta-scale-900e56f2.md`.

## 10 GiB shape, both directions

| | Request (client-written) | Response (server-written) |
|---|---:|---:|
| Total HTTP/2 bytes | 117,593,192 | 92,526 – 92,552 |
| Bodies (DATA payload) | 117,526,246 | 44,719 |
| **Metadata and framing (total − bodies)** | **66,946** | **47,807 – 47,833** |
| HEADERS blocks incl. frame headers | 2,187 (23 requests) | 603 (23 replies) |
| DATA frame headers (9 B each) | 64,692 (7,188 frames) | 144 |
| Stream WINDOW_UPDATE | 0 | 46,709 – 46,735 |
| Connection-level | 67 (preface 24, SETTINGS + ACK 30, WINDOW_UPDATE 13) | 351 (27 WINDOW_UPDATE; handshake excluded) |

Against the 10,737,418,240 B file: request 1.095172%, response 0.000862%, both 1.096034%; metadata and framing alone 114,753 – 114,779 B = 0.001069%. Request bodies stay 117,526,246 B = 1.094548% (matching `q1-core-delta-scale-900e56f2.md`); combined request + response bodies are 117,570,965 B = 1.094965%.

Retries, counted apart (included above):

| Lost attempt | Request body | Request headers + DATA framing | Reply to it |
|---|---:|---:|---:|
| `put_blob` | 8,388,654 | 130 + 4,617 | client test: stream reset, 13 B RST_STREAM + 65 B WINDOW_UPDATE; server test (lost ack): 16 B HEADERS + 3,315 B WINDOW_UPDATE |
| `append_log` | 42,545 | 114 + 27 | client test: 13 B RST_STREAM; server test (lost ack): 16 B HEADERS + 9 B body + 18 B DATA frame headers |

Request metadata without the two lost attempts: 62,058 B. A retry therefore costs its body again; combined retry framing (4,888 B) is 0.06% of the retried bodies (0.06% for the 8 MiB PUT, 0.33% for the 42.5 KB append).

Per request (client, fresh connection, HPACK dynamic table warming up): `get_vault` 175 B / 3, `read_log` 158 B / 2 + 79 B with one record, `put_blob` 130 B first, 109 B avg after, `stats` 53 B, `append_log` 114 B then 62 B. Header lists decoded by the peer: `authorization` (39), `accept-encoding: identity`, plus `content-type`, `content-length` on PUT/POST and `x-ssync-record-id`, `x-ssync-expect-head` on append. Every 8,388,654 B PUT is 513 DATA frames (the peer's 16 KiB frame limit and the session's 16,384 B reservation step).

Per reply (server): `get_vault` 70 B headers + 625 B body, empty `read_log` 36–37 B, `put_blob` 16–18 B, `stats` 18 B + 253 B, `append_log` 16 B + 9 B, `read_log` with the record 23 B + 42,573 B (frame + 28). The server credits each 8 MiB upload with 255–257 stream WINDOW_UPDATE frames (avg ~257, ≈3.3 KB per PUT); that is 98% of the response-direction overhead.

## Small fixture (run first)

One edited 4 MiB chunk, 561 B record: request total 8,395,409, bodies 8,389,822, metadata and framing 5,587 (header blocks 876, DATA frame headers 4,644, connection 67; lost attempts 242 + 2,322). Response total 3,281, bodies 2,730, metadata and framing 551.

## Limits

- Request numbers were identical across runs. The server's WINDOW_UPDATE count varied by two frames between runs (pipe scheduling); other response numbers were identical.
- The client was not run against the real server in one process: the repositories share no crate. The stand-in peer credits flow control in larger steps than the server, so 513 DATA frames per PUT is the floor; finer server credit could split a few frames further (9 B each).
- The two tests model the lost PUT differently: the client test resets the stream after reading the upload (lost before storage, as on the Core tape); the server test answers it in full and receives it again (lost acknowledgement, retry answered `200`).
- One fresh connection per run. `ssync-net` drops an HTTP/2 session idle for 15 s; each reconnect would add the 67 B connection preamble and cold HPACK state, plus the unmeasured TLS handshake.
- The pipe is seeded into `Pool`'s private `h2` slot from an in-crate test module, bypassing resolve, connect and TLS. `HttpRemote` has no public or `#[doc(hidden)]` way to run over a caller-supplied stream, and the server's `router`/`App::new` are crate-private while `Server::bind_with_ops` always binds a `TcpListener`; neither measurement can be written against public API.

## Reproduce

Under a sandbox denying `network*` (loopback connect, bind and DNS refusal verified in the same profile), offline and locked:

```
cargo test --release --locked --offline -p ssync-core --test vault q1_delta_ops -- --include-ignored --nocapture --test-threads=1
cargo test --release --locked --offline -p ssync-net --lib q1_ -- --include-ignored --nocapture --test-threads=1
# server repository, branch test/q1-h2-reply-framing-tmxl4irqr
cargo test --release --locked --offline -p ssync-server --lib q1_ -- --include-ignored --nocapture --test-threads=1
```

All six tests passed. The server test writes 13 × 8 MiB blobs to a temporary store; the client tests keep bodies in memory only.
