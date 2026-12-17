# Partial v1 conformance over TLS HTTP/2 at 3e29cc7

**218 passed, 0 failed, 27 skipped (245 stock assertion names).** This is a
partial loopback suite, not a production proxy or integrated-client result.
The [preserved transport run](../linuxtransport/README.md) separately recorded
**245/245 passing** with the stock driver over direct plaintext HTTP/1.1 and
three smoke requests each over direct h2c and proxied TLS h2. Those passes do
not fill the gaps in this HTTP/2 run.

## What ran

- `run.py` archives `3e29cc7a9108e350cc5dbaf12f37f6a8b5474d6d` into a scratch
  directory, builds the unmodified server with the pinned lockfile, then
  applies `driver.patch` only to that scratch copy of `ssync-conformance`.
  Both builds use the default debug profile and no extra features.
- The adapted suite sends length-prefixed metadata and opaque body bytes to
  an ephemeral loopback fixture client. This is test IPC, **not HTTP/1.1**. The
  client talks TLS HTTP/2 to a Node reverse proxy; the proxy uses
  prior-knowledge cleartext HTTP/2 to the pinned server. The proxy changes
  only the routing pseudo-fields (`:scheme`, `:authority`) and uses native
  HTTP/2 headers, DATA and flow control on both legs. It does not translate
  chunked requests, synthesize statuses or retry requests. The original
  semantic assertions, fixture sizes and limits are unchanged where run.
- The client verifies the ephemeral certificate against its private CA
  trust input and the loopback IP SAN; the TLS listener disables HTTP/1.1.
  [`protocols.txt`](protocols.txt) records both TLS endpoints using TLS 1.3
  ALPN `h2` and the upstream HTTP/2 session as h2c (no TLS and no ALPN).
  The three stream counts and reply count all equal 521, with zero transport
  errors. GET, HEAD, PUT, POST and DELETE all crossed both legs.
- [`suite.txt`](suite.txt) records the unchanged assertion names. Covered
  areas include auth, fresh vault checks, blob mutation and ranges, batch
  boundaries, vault preconditions, log append/replay/paging, and wait
  timeouts. The 27 `SKIP` lines cover HTTP/1.1 raw-wire tests or behaviors
  that this driver does not faithfully exercise: transfer coding and raw
  missing lengths, raw HEAD/body and early-reply probes, partially sent or
  truncated uploads, and the raw wait-wake-on-append case. The adapted client
  omits the original driver's HTTP/1.1 `Expect: 100-continue` handshake; no
  H2 interim-response or reset-behavior pass is claimed.
- During fixture development, queuing an entire boundary upload as one
  Node write led to HTTP/2 resets (code 11) and cascading check failures.
  The recorded runs use bounded writes honoring backpressure, with the
  default Node session budget and no change to server or gate thresholds.

## Reproduce

From the topic worktree, run
`python3 docs/evidence/h2-conformance/run.py target/h2-fixture-rerun` with a
new output directory, cached locked Cargo dependencies, Node and OpenSSL.
The run binds ephemeral IPv4 loopback ports only, uses a short private `/tmp`
fixture, generates a disposable bearer and one-day certificate, and terminates
only its own processes. The CLI takes that disposable bearer in argv; do not
use real credentials. [`versions.txt`](versions.txt) records the platform,
lockfile, toolchain, binary hashes and fixture hashes. The committed evidence
contains only text; the key, certificate, bearer and vault are not retained.

This does not certify malformed HTTP/2 frames, production-proxy semantics,
LAN pressure, client interop, power loss, or deployment readiness. See the
[qualification ledger](../SERVER_QUALIFICATION_3E29CC7.md).
