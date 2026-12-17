// Loopback-only fixture. The Rust driver speaks length-prefixed metadata and
// opaque bytes to the client; both HTTP legs are native HTTP/2.
import assert from 'node:assert/strict';
import { once } from 'node:events';
import { readFileSync } from 'node:fs';
import h2 from 'node:http2';
import net from 'node:net';

const [origin, dir] = process.argv.slice(2);
const authority = new URL(origin);
assert.equal(authority.hostname, '127.0.0.1');
assert.equal(authority.protocol, 'http:');
const cert = readFileSync(`${dir}/cert`);
const key = readFileSync(`${dir}/key`);
const hopFields = new Set(['connection', 'host', 'keep-alive', 'proxy-connection',
  'transfer-encoding', 'upgrade', 'te', 'trailer']);
const limit = 40 << 20;
const counts = { client: 0, downstream: 0, upstream: 0, replies: 0, errors: 0 };
const methods = {};
function failed(err) {
  counts.errors++;
  console.error(`fixture transport error: ${err.code || err.name}`);
}
function session(s, tls, endpoint) {
  assert.equal(Boolean(s.socket.encrypted), tls);
  assert.equal(s.alpnProtocol, tls ? 'h2' : 'h2c');
  console.log(`${endpoint}: HTTP/2 ${tls ? `${s.socket.getProtocol()} ALPN=${s.alpnProtocol}` : 'cleartext prior knowledge (h2c), no TLS/ALPN'}`);
}
const upstream = h2.connect(origin);
upstream.on('error', failed);
upstream.on('goaway', (code, last) => console.log(`upstream GOAWAY code=${code} last=${last}`));
await once(upstream, 'connect');
session(upstream, false, 'proxy upstream');

const proxy = h2.createSecureServer({ cert, key, allowHTTP1: false });
proxy.on('sessionError', failed);
proxy.on('session', s => session(s, true, 'proxy downstream'));
proxy.on('stream', (down, headers, flags) => {
  counts.downstream++;
  const endStream = Boolean(flags & h2.constants.NGHTTP2_FLAG_END_STREAM);
  const up = upstream.request({ ...headers, ':scheme': 'http', ':authority': authority.host }, { endStream });
  up.on('error', err => { console.log(`upstream stream error reset=${up.rstCode}`); failed(err); down.destroy(); });
  down.on('error', err => { failed(err); up.destroy(); });
  up.on('headers', h => down.additionalHeaders(h));
  up.on('response', h => {
    counts.upstream++;
    down.respond(h);
  });
  up.on('trailers', () => { failed(new Error()); down.destroy(); });
  up.on('close', () => {
    if (up.rstCode) console.log(`proxy upstream stream=${up.id} reset=${up.rstCode}`);
  });
  if (!endStream) down.pipe(up);
  up.pipe(down);
});
proxy.listen(0, '127.0.0.1');
await once(proxy, 'listening');
const client = h2.connect(`https://127.0.0.1:${proxy.address().port}`, { ca: cert });
client.on('error', failed);
client.on('goaway', (code, last) => console.log(`client GOAWAY code=${code} last=${last}`));
await once(client, 'connect');
assert.equal(client.socket.authorized, true);
session(client, true, 'client (fixture CA and IP SAN verified)');

function collect(source, cap) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    let size = 0;
    source.on('data', chunk => {
      size += chunk.length;
      if (size > cap) source.destroy(new Error('fixture byte limit exceeded'));
      else chunks.push(chunk);
    });
    source.once('end', () => resolve(Buffer.concat(chunks, size)));
    source.once('error', reject);
    source.once('close', () => reject(new Error('fixture stream closed before EOF')));
  });
}
function upload(stream, body) {
  // Bound queued DATA instead of inflating Node's session-memory budget for
  // the suite's 16 MiB size-boundary assertions.
  let position = 0;
  function pump() {
    if (stream.destroyed || stream.closed) return;
    while (position < body.length) {
      const next = Math.min(position + 65536, body.length);
      const chunk = body.subarray(position, next);
      position = next;
      if (!stream.write(chunk)) {
        stream.once('drain', pump);
        return;
      }
    }
    stream.end();
  }
  pump();
}

async function exchange(socket) {
  const input = await collect(socket, limit);
  const size = input.readUInt32BE();
  assert.ok(size <= 65536 && size + 4 <= input.length);
  const [method, path, fields] = JSON.parse(input.subarray(4, size + 4));
  assert.ok(path.startsWith('/v1/'));
  const headers = Object.assign(Object.create(null), { ':method': method, ':path': path });
  for (const [key, value] of fields) {
    assert.ok(/^[a-z0-9-]+$/.test(key) && !hopFields.has(key));
    assert.ok(!(key in headers));
    headers[key] = value;
  }
  counts.client++;
  methods[method] = (methods[method] || 0) + 1;
  const body = input.subarray(size + 4);
  const stream = client.request(headers, { endStream: !body.length });
  stream.setTimeout(75000, () => stream.destroy(new Error('HTTP/2 stream timed out')));
  stream.on('trailers', () => stream.destroy(new Error('unexpected trailers')));
  stream.on('error', err => console.log(`client stream=${stream.id} error=${err.code || err.name} reset=${stream.rstCode}`));
  const response = once(stream, 'response');
  const responseBody = collect(stream, limit);
  if (body.length) upload(stream, body);
  const [[head, , raw], bytes] = await Promise.all([response, responseBody]);
  // Preserve field multiplicity; do not synthesize content lengths or error bodies.
  const pairs = [];
  for (let i = 0; i < raw.length; i += 2) {
    if (raw[i] !== ':status') pairs.push([raw[i], raw[i + 1]]);
  }
  const meta = Buffer.from(JSON.stringify([head[':status'], pairs]));
  const prefix = Buffer.alloc(8);
  prefix.writeUInt32BE(meta.length);
  prefix.writeUInt32BE(bytes.length, 4);
  socket.end(Buffer.concat([prefix, meta, bytes]));
  counts.replies++;
}
const bridge = net.createServer({ allowHalfOpen: true }, socket => {
  socket.on('error', failed);
  exchange(socket).catch(err => { failed(err); socket.destroy(); });
});
bridge.listen(0, '127.0.0.1');
await once(bridge, 'listening');
console.log(`READY 127.0.0.1:${bridge.address().port}`);
process.once('SIGTERM', () => {
  bridge.close();
  client.destroy();
  upstream.destroy();
  proxy.close();
  console.log(`stream totals: ${JSON.stringify(counts)} methods=${JSON.stringify(methods)}`);
  if (counts.errors || !counts.replies || [counts.client, counts.downstream, counts.upstream].some(n => n !== counts.replies)) {
    process.exitCode = 1;
  }
});
