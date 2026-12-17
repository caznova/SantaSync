// Loopback-only TLS 1.3 ALPN h2 -> h2c reverse proxy for native HTTP/2 matrix testing.
// Changes only routing pseudo-headers (:scheme, :authority); never synthesizes statuses,
// retries requests, or translates chunked framing.
import assert from 'node:assert/strict';
import { once } from 'node:events';
import { readFileSync } from 'node:fs';
import h2 from 'node:http2';

const [origin, certPath, keyPath] = process.argv.slice(2);
const authority = new URL(origin);
assert.equal(authority.hostname, '127.0.0.1', 'upstream must be loopback');
assert.equal(authority.protocol, 'http:', 'upstream must be h2c');
const cert = readFileSync(certPath);
const key = readFileSync(keyPath);

const counts = {
  downstream_streams: 0,
  upstream_streams: 0,
  upstream_responses: 0,
  downstream_resets: 0,
  upstream_resets: 0,
  session_errors: 0,
};
const methods = {};

const upstream = h2.connect(origin);
upstream.on('error', err => {
  counts.session_errors++;
  console.error(`proxy upstream session error: ${err.code || err.name}`);
});
upstream.on('goaway', (code, last) => console.log(`proxy upstream GOAWAY code=${code} last=${last}`));
await once(upstream, 'connect');
assert.equal(Boolean(upstream.socket.encrypted), false);
assert.equal(upstream.alpnProtocol, 'h2c');
console.log('proxy upstream: HTTP/2 cleartext prior knowledge (h2c), no TLS/ALPN');

const server = h2.createSecureServer({ cert, key, allowHTTP1: false });
server.on('sessionError', err => {
  counts.session_errors++;
  console.error(`proxy downstream session error: ${err.code || err.name}`);
});
server.on('session', s => {
  assert.equal(Boolean(s.socket.encrypted), true);
  assert.equal(s.alpnProtocol, 'h2');
  console.log(`proxy downstream: HTTP/2 ${s.socket.getProtocol()} ALPN=${s.alpnProtocol}`);
});

server.on('stream', (down, headers, flags) => {
  counts.downstream_streams++;
  const method = headers[':method'] || 'UNKNOWN';
  methods[method] = (methods[method] || 0) + 1;
  const endStream = Boolean(flags & h2.constants.NGHTTP2_FLAG_END_STREAM);
  const upHeaders = { ...headers, ':scheme': 'http', ':authority': authority.host };
  const up = upstream.request(upHeaders, { endStream });
  counts.upstream_streams++;

  let responded = false;
  up.on('headers', h => {
    if (!down.closed && !down.destroyed) down.additionalHeaders(h);
  });
  up.on('response', (h, respFlags) => {
    responded = true;
    counts.upstream_responses++;
    if (!down.closed && !down.destroyed) {
      const respEndStream = Boolean(respFlags & h2.constants.NGHTTP2_FLAG_END_STREAM);
      down.respond(h, { endStream: respEndStream });
    }
  });
  up.on('error', () => {
    if (!down.closed && !down.destroyed) {
      down.close(up.rstCode || h2.constants.NGHTTP2_INTERNAL_ERROR);
    }
  });
  up.on('close', () => {
    if (up.rstCode) {
      counts.upstream_resets++;
      console.log(`proxy upstream stream=${up.id} rst=${up.rstCode} responded=${responded}`);
      if (!responded && !down.closed && !down.destroyed) {
        down.close(up.rstCode);
      }
    }
  });
  down.on('error', () => {
    if (!up.closed && !up.destroyed) {
      up.close(down.rstCode || h2.constants.NGHTTP2_CANCEL);
    }
  });
  down.on('close', () => {
    if (down.rstCode) {
      counts.downstream_resets++;
      console.log(`proxy downstream stream=${down.id} rst=${down.rstCode}`);
      if (!up.closed && !up.destroyed) {
        up.close(down.rstCode);
      }
    }
  });

  if (!endStream) {
    down.on('data', chunk => {
      if (!up.closed && !up.destroyed && !up.writableEnded) {
        if (!up.write(chunk)) {
          down.pause();
          up.once('drain', () => down.resume());
        }
      }
    });
    down.on('end', () => {
      if (!up.closed && !up.destroyed && !up.writableEnded) up.end();
    });
  }
  up.on('data', chunk => {
    if (!down.closed && !down.destroyed && !down.writableEnded) {
      if (!down.write(chunk)) {
        up.pause();
        down.once('drain', () => up.resume());
      }
    }
  });
  up.on('end', () => {
    if (!down.closed && !down.destroyed && !down.writableEnded) down.end();
  });
});

server.listen(0, '127.0.0.1');
await once(server, 'listening');
console.log(`READY 127.0.0.1:${server.address().port}`);

process.once('SIGTERM', () => {
  server.close();
  upstream.destroy();
  console.log(`proxy totals: ${JSON.stringify(counts)} methods=${JSON.stringify(methods)}`);
  if (counts.session_errors > 0 || counts.downstream_streams !== counts.upstream_streams) {
    process.exitCode = 1;
  }
});
