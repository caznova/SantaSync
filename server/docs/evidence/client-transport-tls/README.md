# Integrated TLS h2 / http/1.1 client qualification: client a5e0d5f5, server 3e29cc7

**PASS, loopback, with a TEST-ONLY trust-injection build. This is NOT a result for the unmodified client binary.**
The unmodified (stock-WebPKI) `ssync` still cannot reach a private-CA endpoint. That gate is re-confirmed below and remains open.

This closes the gap that [`client-transport` @ 176b0fd](../client-transport/README.md) recorded as
`BLOCKED ON TLS PRIVATE-CA PATH` (read it with `git show 176b0fd:docs/evidence/client-transport/README.md`; it is
not on this branch). That run used client `5d55f895`. `git diff 5d55f895 a5e0d5f5 -- crates/ssync-net crates/ssync-cli`
is empty, so the blocker analysis carries over unchanged to `a5e0d5f5`.

- Server: `3e29cc7a9108e350cc5dbaf12f37f6a8b5474d6d`, unmodified `git archive`.
- Client: `a5e0d5f5ddfef7180088e91524a4f4473d27b8f3` (`git archive` from `sSync-client`; no checkout touched). It is built twice:
  - **stock**: unmodified, `cargo build --locked --offline -p ssync-cli --bin ssync`.
  - **test-trust**: the same archive plus [`test_trust_root.patch`](test_trust_root.patch), built with `--features test-trust-root`.
- Harness: [`run.py`](run.py), [`proxy_tls.mjs`](proxy_tls.mjs), and `net_probe.rs` (byte-identical to the 176b0fd copy, taken with `git show`). Hashes are in [`versions.txt`](versions.txt).

## Exact test-only delta (`test_trust_root.patch`, +45/−2, 3 files)

| File | Change |
|---|---|
| `crates/ssync-net/Cargo.toml` | Adds `test-trust-root = []`. It is **default off**. |
| `crates/ssync-cli/Cargo.toml` | Adds a `test-trust-root = ["ssync-net/test-trust-root"]` passthrough. |
| `crates/ssync-net/src/http.rs` | Under `#[cfg(feature = "test-trust-root")]` only: `HttpRemote::with_idle_limit` (which all of `new`, `with_timeouts`, the CLI and `RetryRemote` go through) reads `SSYNC_TEST_TRUST_ROOT_PEM` from the process environment. If the variable is set, every PEM certificate in that file **replaces** the compiled-in WebPKI roots, via ureq's `RootCerts::Specific`. Any read or parse failure, any non-certificate item, or an empty file returns `BadRequest("invalid test trust root")`. It fails closed and never falls back. |

The patch changes nothing else:

- No `disable_verification`, no custom `ServerCertVerifier`, no SNI, ALPN, hostname or dial changes.
- The existing unmodified `socket::Pool::new` turns the `RootCerts::Specific` roots into the rustls `RootCertStore`. That store serves **both** client stacks: the rustls blocking HTTP/1.1 path and the tokio-rustls → native h2 session path.
- Chain building, EKU, basicConstraints/pathlen, validity and IP/DNS name checks stay with stock `rustls 0.23.46` / `rustls-webpki 0.103.17`.
- With the feature off (the default and every release build), the new code is `cfg`-excluded and the builder chain stays the same. Binary identity with stock was not checked, so it is not claimed.
- No OS trust store, keychain, `SSL_CERT_FILE` or production default is touched. Trust is scoped to the environment of each client child process.

**Non-claim:** the binaries this run qualifies are the test-trust build (`ssync` sha256 `fc0c792a…`), not the stock binary (`dbc7875c…`). Hashes are in `versions.txt`.

## Disposable fixture

- **PKI:** `openssl`, P-256, 1-day validity, generated in a `/tmp/sqtls.*` directory that is deleted on exit. No keys or certificates are committed. The chain is `root A` (CA) → `intermediate A` (CA, pathlen 0) → `leaf` (`serverAuth`, `SAN=IP:127.0.0.1`). The proxy serves leaf + intermediate, so the client must build the full chain to the injected root.
- **Control certificates:** `leafwrong` (`SAN=IP:127.0.0.2, DNS:wrong-host.invalid`, signed by the same intermediate) and an unrelated `root B`.
- **OpenSSL cross-check:** OpenSSL independently accepts the good chain and rejects leaf-only, root B and the wrong-host leaf.
- **Proxy** (`proxy_tls.mjs`, Node 26 / OpenSSL 3.6.4): loopback only. Downstream it offers either ALPN `h2` only (`allowHTTP1:false`, mode `tls-h2`) or ALPN `http/1.1` only (mode `tls-h1`). Upstream it always uses a single **h2c prior-knowledge** session to the unmodified server. It asserts `alpnProtocol` on both legs and counts handshakes, requests, streams, statuses and bytes.

## Results ([`results.txt`](results.txt))

### Trust and identity controls: real `ssync init` via TLS 1.3 ALPN=h2 proxy ([`tls_controls.txt`](tls_controls.txt))

Every case runs against a fresh server. A "reject" counts only if the CLI exits non-zero **and** the proxy saw 0 completed handshakes, 0 h2 sessions, 0 requests and 0 upstream streams.

| # | Client / trust / served chain / dialed host | Expect | Observed |
|---|---|---|---|
| 1 | **stock** a5e0d5f5, env unset, full valid private chain | reject | **REJECT** `UNKNOWN_CA` ×4. This is the **stock-WebPKI gate**: still open |
| 2 | **stock**, `SSYNC_TEST_TRUST_ROOT_PEM=rootA` | reject | **REJECT** `UNKNOWN_CA` ×4: the stock binary ignores the variable |
| 3 | test-trust build, env unset | reject | **REJECT** `UNKNOWN_CA` ×4: stays on WebPKI |
| 4 | test-trust, **wrong root** (root B) | reject | **REJECT** `UNKNOWN_CA` ×4 |
| 5 | test-trust, root A, **wrong-host leaf** (`127.0.0.2`/DNS), dial 127.0.0.1 | reject | **REJECT** `BAD_CERTIFICATE` ×4 |
| 6 | test-trust, root A, valid IP leaf, **dial `localhost`** | reject | **REJECT** `BAD_CERTIFICATE` ×4 |
| 7 | test-trust, root A, **leaf only** (intermediate withheld) | reject | **REJECT** `UNKNOWN_CA` ×4 |
| 8 | test-trust, trust = intermediate A only | accept | ACCEPT (exit 0, ALPN h2). rustls treats any supplied anchor as trusted. This is expected behaviour, recorded here for completeness |
| 9 | test-trust, trust file is not a certificate | no dial | exit 1 `invalid test trust root`, 0 TLS attempts (fails closed) |
| 10 | test-trust, root A, full chain, dial 127.0.0.1 | accept | **ACCEPT** exit 0, ALPN `h2`, TLSv1.3, 3 requests = 3 upstream h2c streams |

### Real CLI workload, both client HTTP stacks ([`tls_workloads.txt`](tls_workloads.txt))

Two devices, A and B, use the test-trust `ssync` with trust = root A:

1. A `init`, then A `import c1 --jobs 8`.
2. B `join`, then B `sync`.
3. **Concurrently:** A `import c2 --jobs 8` and B `get /c1 --jobs 8`.
4. B `sync`, B `get /c2 --jobs 8`, B `verify --deep`, A `scrub`, A `status`.

The corpora are 2 × 48 deterministic files, 6,566,976 B each (sizes from 8 KiB to 1 MiB). The restored trees are compared file-by-file with SHA-256 against the source manifests.

| Mode | Down / up protocol | Bytes | Wire counters | Result |
|---|---|---|---|---|
| `tls-h2` | TLS 1.3 **ALPN=h2** ×15 handshakes (15 h2 sessions, one per CLI process) → **h2c** (1 upstream session) | c1 48/48, c2 48/48, 0 mismatches | 407 requests = 407 upstream streams = 407 replies; **max 15 in-flight streams** (h2 multiplexing); `GET 306 / PUT 97 / POST 4`; `200:306 201:101`; 13.16 MB up / 39.47 MB down; 0 TLS / transport errors | **PASS** |
| `tls-h1` | TLS 1.3 **ALPN=http/1.1** ×85 handshakes (max 14 concurrent connections) → **h2c** | c1 48/48, c2 48/48, 0 mismatches | 407 = 407 = 407; max 13 in flight; same method / status mix; 0 errors | **PASS** |

The concurrent upload and download window lasted 3.8 s (h2) and 4.2 s (h1).

### 429 handling under `--enable-limits` ([`tls_429_pressure.txt`](tls_429_pressure.txt))

Limits: `rps=10, burst=10, uploads_per_cred=2, uploads_global=4`. Each mode runs the real CLI `import --jobs 8` first. Then `net_probe h2c-pressure` (public `HttpRemote` + `RetryRemote` from the same patched `ssync-net`, `https://` URL) sends 8 jobs × 4 × 64 KiB PUTs, waits out the `UploadAdmission` floor, and does a byte-checked recovery PUT+GET.

| Mode | CLI import | Probe classification | Proxy statuses | Server ops | Result |
|---|---|---|---|---|---|
| `tls-h2` | exit 1, `ssync: rate limited (rate_limited)` after 4 files read, 0 acked | ok=3, `RateLimited` 20, `upload_busy` 8, other=1, `Retry-After` max 1000 ms, admission-floor hits 28, recovery **Created** + byte-exact | `200:6 201:10 429:57`; 9 upstream GOAWAYs | `rate_rejections_total=43, upload_rejections_total=14` | **PASS** |
| `tls-h1` | same | ok=2, `RateLimited` 22, `upload_busy` 8, other=0, admission-floor hits 30, recovery **Created** | `200:6 201:9 429:58`; 11 upstream GOAWAYs | `44 / 14` | **PASS** |

The `tls-h2` `other=1` is `Network("HTTP/2 exchange failed")`, matched by 4 proxy stream errors. It is the same server `429 → GOAWAY` race against in-flight concurrent streams that the 176b0fd direct-h2c pressure run recorded (`other_err=7`, no proxy involved), so it is not attributed to TLS.

## Limitation ledger

| # | Item | Status |
|---|---|---|
| L1 | **Stock-WebPKI gate.** Unmodified a5e0d5f5 `ssync` and public `HttpRemote` hardcode `RootCerts::WebPki`. They expose no CA option, env var or OS-trust path, so they cannot reach any private-CA or self-signed deployment. | **OPEN.** Re-confirmed (controls 1–2). A real deployment needs a publicly trusted certificate, or a product change. This run makes no product-trust change. |
| L2 | The TLS results come from a test-only build (`test_trust_root.patch` + feature). | Disclosed. The delta is root-store only and default off. It is not an unmodified-binary claim. |
| L3 | The CLI never enables `with_h2c(true)`, so a cleartext `http://` CLI is HTTP/1.1 only (176b0fd 2b). Client h2c is proven only through the public `ssync-net` API (176b0fd 4a–4d). | Unchanged |
| L4 | The CLI does not retry `429 rate_limited` / `upload_busy`: import aborts and needs a rerun to resume. `ImportRetries` retries only `Network`. | Unchanged (client behaviour) |
| L5 | Under h2, concurrent streams can race the server's `429 → GOAWAY` and surface as `Network` errors (1 of 32 here). | Observed, also seen on direct h2c |
| L6 | The proxy is a Node fixture, not the production reverse proxy. Only TLS 1.3, P-256 ECDSA and IP-SAN were exercised. No revocation / OCSP, TLS 1.2, RSA, DNS-name SAN success path, session resumption, 0-RTT or mTLS. | Out of scope |
| L7 | Loopback, debug builds, a 13 MB corpus and one Mac host. There is no LAN, capacity, latency or NVMe claim. | Out of scope |
| L8 | Trust = an intermediate anchor is accepted (control 8). This is standard rustls anchor semantics, but an operator-facing trust option would need a documented policy. | Note for any future product feature |

## Hygiene

- Everything is loopback-only on ephemeral `127.0.0.1:0` ports. Each run uses a disposable bearer token, vault password and PKI.
- Recovery keys, tokens, passwords and temporary paths are redacted. No keys, certificates, credentials or vault data are committed.
- `run.py` stops only its own child PIDs. Build caches live in `target/tlsq` (gitignored).
- Neither checkout's working tree was modified (client sources come from `git archive`).

## Reproduce

```bash
python3 docs/evidence/client-transport-tls/run.py target/tlsq-rerun   # offline, needs openssl + node + cargo cache
```
