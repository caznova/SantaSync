// Loopback-only disposable TLS terminating proxy for integrated client TLS qualification.
// Usage: node proxy_tls.mjs <mode> <http://127.0.0.1:port upstream> <chain.pem> <leaf.key>
// Modes:
//   tls-h2 : TLS, ALPN offers only "h2" (allowHTTP1:false)  -> h2c prior-knowledge upstream
//   tls-h1 : TLS, ALPN offers only "http/1.1" (no h2)       -> h2c prior-knowledge upstream
// <chain.pem> is served verbatim (leaf, or leaf + intermediate). Every request on
// both modes is forwarded over one shared upstream h2c session (re-opened after GOAWAY).
import assert from 'node:assert/strict';
import { once } from 'node:events';
import { readFileSync } from 'node:fs';
import h2 from 'node:http2';
import https from 'node:https';

const [mode, origin, chainPath, keyPath] = process.argv.slice(2);
const authority = new URL(origin);
assert.equal(authority.hostname, '127.0.0.1');
assert.equal(authority.protocol, 'http:');
assert.ok(mode === 'tls-h2' || mode === 'tls-h1', `unknown mode ${mode}`);

const counts = {
  mode,
  tls_handshakes_ok: 0,
  tls_client_errors: 0,
  tls_error_codes: {},
  downstream_alpn: {},
  downstream_tls_versions: {},
  downstream_sessions: 0,
  downstream_requests: 0,
  max_inflight_requests: 0,
  max_concurrent_downstream_connections: 0,
  upstream_sessions: 0,
  upstream_goaways: 0,
  upstream_streams: 0,
  upstream_protocol: null,
  replies: 0,
  transport_errors: 0,
  methods: {},
  statuses: {},
  request_bytes: 0,
  response_bytes: 0,
};
const inc = (m, k) => { m[k] = (m[k] || 0) + 1; };
let inflight = 0;
let openConns = 0;

let upstream = null;
function openUpstream() {
  const s = h2.connect(origin);
  s.on('error', err => { counts.transport_errors++; console.error(`upstream session error: ${err.code || err.name}`); });
  s.on('goaway', () => { counts.upstream_goaways++; if (upstream === s) upstream = null; });
  s.on('close', () => { if (upstream === s) upstream = null; });
  s.once('connect', () => {
    counts.upstream_sessions++;
    assert.equal(Boolean(s.socket.encrypted), false);
    assert.equal(s.alpnProtocol, 'h2c');
    counts.upstream_protocol = 'HTTP/2 cleartext prior knowledge (h2c), no TLS/ALPN';
  });
  upstream = s;
  return s;
}
const getUpstream = () => (!upstream || upstream.closed || upstream.destroyed ? openUpstream() : upstream);
await once(openUpstream(), 'connect');
console.log(`proxy upstream: ${counts.upstream_protocol}`);

const HOP = new Set(['connection', 'keep-alive', 'proxy-connection', 'transfer-encoding', 'upgrade', 'host', 'te', 'http2-settings']);

// Forward one request (h2 stream or HTTP/1.1 req) upstream; `reply(status, headers)` + pipe body back.
function forward(method, path, inHeaders, body, reply, sink, abort) {
  counts.downstream_requests++;
  inflight++;
  counts.max_inflight_requests = Math.max(counts.max_inflight_requests, inflight);
  inc(counts.methods, method);
  const h = { ':method': method, ':path': path, ':scheme': 'http', ':authority': authority.host };
  for (const [k, v] of Object.entries(inHeaders)) {
    if (!k.startsWith(':') && !HOP.has(k)) h[k] = v;
  }
  const up = getUpstream().request(h, { endStream: body === null });
  let done = false;
  const finish = () => { if (!done) { done = true; inflight--; } };
  up.on('error', err => { counts.transport_errors++; console.error(`upstream stream error: ${err.code || err.name}`); finish(); abort(); });
  up.on('response', rh => {
    counts.upstream_streams++;
    inc(counts.statuses, String(rh[':status']));
    const out = {};
    for (const [k, v] of Object.entries(rh)) if (!k.startsWith(':') && !HOP.has(k)) out[k] = v;
    reply(rh[':status'], out);
  });
  up.on('data', c => { counts.response_bytes += c.length; });
  up.on('end', () => { counts.replies++; finish(); });
  if (body !== null) {
    body.on('data', c => { counts.request_bytes += c.length; });
    body.pipe(up);
  }
  up.pipe(sink);
}

const tls = { cert: readFileSync(chainPath), key: readFileSync(keyPath) };
let server;
if (mode === 'tls-h2') {
  server = h2.createSecureServer({ ...tls, allowHTTP1: false });
  server.on('session', s => {
    counts.downstream_sessions++;
    assert.equal(s.alpnProtocol, 'h2');
  });
  server.on('sessionError', err => { counts.transport_errors++; console.error(`downstream session error: ${err.code || err.name}`); });
  server.on('stream', (down, headers, flags) => {
    const end = Boolean(flags & h2.constants.NGHTTP2_FLAG_END_STREAM);
    down.on('error', err => { counts.transport_errors++; console.error(`downstream stream error: ${err.code || err.name}`); });
    forward(headers[':method'], headers[':path'], headers, end ? null : down,
      (st, hd) => { if (!down.destroyed) down.respond({ ':status': st, ...hd }); },
      down, () => { if (!down.destroyed) down.close(h2.constants.NGHTTP2_INTERNAL_ERROR); });
  });
} else {
  server = https.createServer({ ...tls, ALPNProtocols: ['http/1.1'] }, (req, res) => {
    assert.equal(req.httpVersion, '1.1');
    const hasBody = req.headers['content-length'] !== undefined && req.headers['content-length'] !== '0'
      || req.headers['transfer-encoding'] !== undefined;
    if (!hasBody) req.resume();
    forward(req.method, req.url, req.headers, hasBody ? req : null,
      (st, hd) => res.writeHead(st, hd), res, () => res.destroy());
  });
}
server.on('secureConnection', sock => {
  counts.tls_handshakes_ok++;
  inc(counts.downstream_alpn, String(sock.alpnProtocol));
  inc(counts.downstream_tls_versions, sock.getProtocol());
  openConns++;
  counts.max_concurrent_downstream_connections = Math.max(counts.max_concurrent_downstream_connections, openConns);
  sock.on('close', () => { openConns--; });
});
server.on('tlsClientError', err => {
  counts.tls_client_errors++;
  inc(counts.tls_error_codes, err.code || err.name);
});

server.listen(0, '127.0.0.1');
await once(server, 'listening');
console.log(`READY 127.0.0.1:${server.address().port}`);
process.once('SIGTERM', () => {
  server.close();
  if (upstream) upstream.destroy();
  console.log(`SUMMARY ${JSON.stringify(counts)}`);
  process.exit(0);
});
