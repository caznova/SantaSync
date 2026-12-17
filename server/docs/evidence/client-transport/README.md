# Integrated Rust client transport qualification at server 3e29cc7 and client 5d55f895

**PARTIAL / BLOCKED ON TLS PRIVATE-CA PATH (NO ADAPTER SUBSTITUTION).**

- Server source: `3e29cc7a9108e350cc5dbaf12f37f6a8b5474d6d` (unmodified archive).
- Client source: `5d55f8954a974dafedb2b94576cd06a2b835a2fb` (unmodified disposable archive from `sSync-client`; zero active worktree edits).
- Harness & toolchains/hashes: [`versions.txt`](versions.txt), [`run.py`](run.py), [`proxy.mjs`](proxy.mjs), [`net_probe.rs`](net_probe.rs).

## Precise client limitation on disposable TLS HTTP/2 proxy

Unmodified `ssync` CLI (`crates/ssync-cli`) and unmodified public `ssync_net::HttpRemote` (`crates/ssync-net`) **cannot complete TLS against a disposable/private-CA TLS HTTP/2 proxy** without public endpoints/public CA certificates:

1. `HttpRemote::with_idle_limit` (`crates/ssync-net/src/http.rs:197-211`) builds `ureq::Agent::config_builder()` with default `RootCerts::WebPki`.
2. `socket::Pool::new` (`crates/ssync-net/src/http/socket.rs:236-245`) populates `rustls::RootCertStore` exclusively from `webpki_roots::TLS_SERVER_ROOTS` (compiled-in Mozilla public roots).
3. Neither `ssync-cli` (`crates/ssync-cli/src/cli.rs`, `main.rs`, `state.rs`, `import.rs`) nor public `ssync_net::HttpRemote` exposes any custom CA / `RootCerts` / `TlsConfig` API or environment variable (nor honors `SSL_CERT_FILE` or OS trust store). Only the internal unit test `crates/ssync-net/src/http/socket/tls_tests.rs:97` injects a disposable CA by mutating the private field `client.pool`.
4. Additionally, `ssync-cli` never calls `HttpRemote::with_h2c(true)` and has no `--h2c` flag/env var, so over `http://` the CLI always negotiates **HTTP/1.1**, never `h2c`.

Observed in [`tls_blocker.txt`](tls_blocker.txt):
- Unmodified `ssync init --server https://127.0.0.1:<proxy>`: `exit=1`, `ssync: network: request did not complete`.
- Unmodified public `HttpRemote::new("https://127.0.0.1:<proxy>", ...).health()`: `Network("request did not complete")` in 7 ms.
- Proxy (`allowHTTP1: false`, TLS 1.3 ALPN `h2` downstream, `h2c` upstream): `tls_client_errors=5` (`ERR_SSL_SSL/TLS_ALERT_CERTIFICATE_UNKNOWN`, SSL alert 46), `downstream_sessions=0`, `downstream_streams=0`, `upstream_streams=0`, `replies=0`.
- Control proof that `ssync-net`'s internal TLS 1.3 ALPN `h2` stack itself works when given `RootCerts::Specific`: unmodified `cargo test --locked --offline -p ssync-net --lib tls_alpn_h2_multiplexes_simultaneous_requests` **passed** (`1 passed, 0 failed` in 0.01 s).

No patched client or adapter result was substituted for the blocked unmodified TLS proxy path.

## Executed qualification slices

| Slice | Transport & negotiated protocols | Workload & verification | Result & key counters | Log |
|---|---|---|---|---|
| 1a/1b. Unmodified `ssync` CLI & public `HttpRemote` vs TLS `h2` proxy | Downstream TLS 1.3 `h2` rejected at handshake (alert 46); upstream `h2c` idle | `ssync init` + `HttpRemote::health` against disposable P-256 CA (`SAN=IP:127.0.0.1`) | **BLOCKED (client CA trust limit)**: `tls_client_errors=5`, `streams=0` | [`tls_blocker.txt`](tls_blocker.txt) |
| 1c. Internal `ssync-net` TLS `h2` unit test | In-process TLS 1.3 ALPN `h2` (`RootCerts::Specific` via private `client.pool`) | `tls_alpn_h2_multiplexes_simultaneous_requests` | **PASS** (1/1, 0.01 s) | [`tls_blocker.txt`](tls_blocker.txt) |
| 2a. Unmodified `ssync` CLI direct control | Direct cleartext HTTP/1.1 (`http://127.0.0.1:<srv>`) | 48 deterministic files, 6,566,976 B (`manifest_sha256=be23041a...`): `init`, `import --jobs 8 --no-thumbs`, `sync`, `get --jobs 8`, `verify --deep`, `scrub`, `status` | **PASS**: 48/48 byte-exact SHA-256 roundtrip (0 mismatches), `bad_files=0` | [`cli_direct_http1.txt`](cli_direct_http1.txt) |
| 2b. Unmodified `ssync` CLI via `http1-observe` proxy | Confirmed wire protocol: `http1_connections=46`, `h2c_connections=0` | Same 48-file corpus (`init`, `import --jobs 8`, `sync`, `get --jobs 8`) | **PASS**: 48/48 byte-exact SHA-256; 105 HTTP/1.1 reqs (`GET:54 PUT:49 POST:2`, `200:54 201:51`) | [`cli_direct_http1.txt`](cli_direct_http1.txt) |
| 3. Unmodified `ssync` CLI under `--enable-limits` | Direct cleartext HTTP/1.1; `[limits]` `rps=10, burst=10, uploads_per_cred=2, uploads_global=4` | `ssync import --jobs 8 --no-thumbs` | **OBSERVED**: `exit=1` (`ssync: rate limited (rate_limited)`) after 4 blobs; server `ops`: `rate_rejections_total=22`, `upload_rejections_total=6`. `ImportRetries` (`RetryRemote`) retries only `RemoteError::Network`, not `429 RateLimited`. | [`cli_direct_http1.txt`](cli_direct_http1.txt) |
| 4a. Unmodified `ssync-net` `phase3_real` | Direct `h2c` (`with_h2c(true)`) via single-TCP observer | `real_server_ops_off`, `real_server_ops_on` (incl. 16,777,262 B framed blob) | **PASS** (2/2, 1.92 s) | [`h2c_phase3_real.txt`](h2c_phase3_real.txt) |
| 4b-1. Public `ssync-net` direct `h2c` control | Direct `h2c` (`HttpRemote::with_h2c(true)` + `RetryRemote::new`) | `jobs=8`: 64 single PUTs (6,881,280 B) + 128 batch PUTs (262,144 B) + `append_log` + concurrent GET/batch-fetch/read_log | **PASS**: 192/192 byte-exact BLAKE3+bytes (`total_ms=1234`), `rate_rejections_total=0` | [`h2c_direct_vs_proxy.txt`](h2c_direct_vs_proxy.txt) |
| 4b-2. Public `ssync-net` via `h2c -> h2c` proxy | Both legs verified `HTTP/2 cleartext prior knowledge (h2c), no TLS/ALPN` | Identical 8-worker 192-blob / 7,143,424 B concurrent workload | **PASS**: 192/192 byte-exact (`total_ms=1203`); `downstream_sessions=1`, `downstream_streams=142 == upstream_streams=142 == replies=142`, `transport_errors=0` | [`h2c_direct_vs_proxy.txt`](h2c_direct_vs_proxy.txt) |
| 4c. `RetryRemote` fault recovery via `h2c -> h2c` proxy | Both legs `h2c`; `RetryRemote::new` (`retries=3`, `initial=100ms`, `max=1s`) | Injected `RST_STREAM (INTERNAL_ERROR)` on `/v1/blobs/`: `put-recover` (2 resets), `get-recover` (2 resets), `get-exhaust` (4 resets) | **PASS**: `put-recover` succeeded on attempt 3 (`409 ms`, `PUT:3`, byte-exact); `get-recover` succeeded on attempt 3 (`322 ms`, `GET:3`, byte-exact); `get-exhaust` stopped after 4 attempts (`723 ms`, `GET:4`, `RemoteError::Network`) | [`h2c_retry_pressure.txt`](h2c_retry_pressure.txt) |
| 4d. Pressure under `--enable-limits` (direct `h2c` vs `h2c -> h2c` proxy) | Server `[limits]` `rps=10, burst=10, global_rps=100, global_burst=100, uploads_per_cred=2, uploads_global=4`; `jobs=8`, 32 concurrent 64 KiB `put_blob` | Compare client `RateLimited` / `UploadAdmission` floor + post-pressure recovery vs server `ops` counters | **PASS**: Direct `h2c`: `ok=5, rate_limited=14, upload_busy=6, other_err=7` (concurrent streams racing server's `429 -> GOAWAY`), `admission_floor_nonzero_hits=20`, server `rate_rejections=21, upload_rejections=6`, `post_recovery=Created`. Proxied `h2c`: `ok=2, rate_limited=22, upload_busy=8, other_err=0`, `admission_floor_nonzero_hits=30`, server `rate_rejections=22, upload_rejections=8`, proxy `upstream_sessions=3, upstream_goaways=4, downstream_streams=35 == upstream_streams=35 == replies=35, statuses={200:2, 201:3, 429:30}`, `post_recovery=Created`. | [`h2c_retry_pressure.txt`](h2c_retry_pressure.txt) |

## Scoped skips, cleanup and non-claims

- **Scoped skip**: End-to-end unmodified `ssync` CLI / public `HttpRemote` upload/download over the disposable TLS 1.3 `h2` proxy is **skipped/blocked** by the missing public CA/trust configuration in `5d55f895` documented above.
- **Cleanup**: `run.py` binds ephemeral `127.0.0.1:0` loopback ports only, terminates only its own child PIDs, and removes its temporary `/tmp/sqct.*` directory (disposable exports, self-signed key/cert, bearer token, vaults, corpus, restore trees) on exit. Build caches under `target/ct-export` are removed prior to commit; no keys, certificates, credentials, or vault data are committed.
- **Non-claims**: This loopback fixture evidence does **not** qualify production reverse proxies, public-CA TLS deployment, native Linux NVMe storage, or LAN scale/capacity. See [qualification ledger](../SERVER_QUALIFICATION_3E29CC7.md).

## Reproduce

```bash
python3 docs/evidence/client-transport/run.py target/client-transport-rerun
```
