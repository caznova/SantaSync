// Loopback-only disposable proxy for integrated client transport qualification.
// Modes:
//   tls-h2        : TLS 1.3 ALPN=h2 (allowHTTP1: false) downstream -> h2c upstream
//   h2c           : cleartext prior-knowledge h2c downstream -> h2c upstream
//                   optional --inject-reset <N> --reset-prefix <path-prefix>
//   http1-observe : transparent TCP proxy observing client protocol (HTTP/1.1 vs h2c preface)
import assert from 'node:assert/strict';
import { once } from 'node:events';
import { readFileSync } from 'node:fs';
import h2 from 'node:http2';
import net from 'node:net';

const args = process.argv.slice(2);
const mode = args[0];
const origin = args[1];
const dir = args[2];

let injectResetRemaining = 0;
let resetPrefix = '/v1/blobs/';
let resetMethod = null;
for (let i = 3; i < args.length; i++) {
  if (args[i] === '--inject-reset') {
    injectResetRemaining = Number(args[++i]);
  } else if (args[i] === '--reset-prefix') {
    resetPrefix = args[++i];
  } else if (args[i] === '--reset-method') {
    resetMethod = args[++i];
  }
}

const authority = new URL(origin);
assert.equal(authority.hostname, '127.0.0.1');
assert.equal(authority.protocol, 'http:');

const counts = {
  mode,
  downstream_sessions: 0,
  upstream_sessions: 0,
  upstream_goaways: 0,
  downstream_streams: 0,
  upstream_streams: 0,
  replies: 0,
  injected_resets: 0,
  tls_client_errors: 0,
  transport_errors: 0,
  methods: {},
  statuses: {},
  protocols_observed: [],
};

function inc(map, key) {
  map[key] = (map[key] || 0) + 1;
}

function logProtocol(label, s, expectTls) {
  assert.equal(Boolean(s.socket.encrypted), expectTls);
  assert.equal(s.alpnProtocol, expectTls ? 'h2' : 'h2c');
  const desc = expectTls
    ? `${label}: HTTP/2 ${s.socket.getProtocol()} ALPN=${s.alpnProtocol}`
    : `${label}: HTTP/2 cleartext prior knowledge (h2c), no TLS/ALPN`;
  console.log(desc);
  counts.protocols_observed.push(desc);
}

if (mode === 'tls-h2' || mode === 'h2c') {
  let upstream = null;
  let upstreamReady = false;

  function openUpstream() {
    const s = h2.connect(origin);
    let gone = false;
    s.on('error', err => {
      counts.transport_errors++;
      console.error(`upstream session error: ${err.code || err.name}: ${err.message}`);
    });
    s.on('goaway', (code, last) => {
      counts.upstream_goaways++;
      console.log(`upstream GOAWAY code=${code} last=${last}`);
      if (!gone) {
        gone = true;
        if (upstream === s) upstream = null;
      }
    });
    s.on('close', () => {
      if (upstream === s) upstream = null;
    });
    s.once('connect', () => {
      counts.upstream_sessions++;
      if (!upstreamReady) {
        upstreamReady = true;
        logProtocol('proxy upstream', s, false);
      }
    });
    upstream = s;
    return s;
  }

  function getUpstream() {
    if (!upstream || upstream.closed || upstream.destroyed) {
      return openUpstream();
    }
    return upstream;
  }

  const initialUpstream = openUpstream();
  await once(initialUpstream, 'connect');

  let server;
  if (mode === 'tls-h2') {
    const cert = readFileSync(`${dir}/cert`);
    const key = readFileSync(`${dir}/key`);
    server = h2.createSecureServer({ cert, key, allowHTTP1: false });
    server.on('tlsClientError', err => {
      counts.tls_client_errors++;
      console.log(`proxy tlsClientError: ${err.code || err.name}: ${err.message}`);
    });
    server.on('session', s => {
      counts.downstream_sessions++;
      logProtocol('proxy downstream', s, true);
    });
  } else {
    server = h2.createServer();
    server.on('session', s => {
      counts.downstream_sessions++;
      logProtocol('proxy downstream', s, false);
    });
  }

  server.on('sessionError', err => {
    counts.transport_errors++;
    console.error(`downstream session error: ${err.code || err.name}: ${err.message}`);
  });

  server.on('stream', (down, headers, flags) => {
    counts.downstream_streams++;
    const method = headers[':method'] || 'UNKNOWN';
    const path = headers[':path'] || '';
    inc(counts.methods, method);

    if (injectResetRemaining > 0 && path.startsWith(resetPrefix) && (!resetMethod || method === resetMethod)) {
      injectResetRemaining--;
      counts.injected_resets++;
      console.log(`proxy injected RST_STREAM (INTERNAL_ERROR) on ${method} ${path} (remaining=${injectResetRemaining})`);
      down.on('error', () => {});
      down.close(h2.constants.NGHTTP2_INTERNAL_ERROR);
      return;
    }

    const endStream = Boolean(flags & h2.constants.NGHTTP2_FLAG_END_STREAM);
    const up = getUpstream().request(
      { ...headers, ':scheme': 'http', ':authority': authority.host },
      { endStream }
    );
    up.on('error', err => {
      counts.transport_errors++;
      console.error(`upstream stream error reset=${up.rstCode}: ${err.code || err.name}`);
      if (!down.destroyed) down.destroy();
    });
    down.on('error', err => {
      counts.transport_errors++;
      console.error(`downstream stream error reset=${down.rstCode}: ${err.code || err.name}`);
      if (!up.destroyed) up.destroy();
    });
    up.on('headers', h => {
      if (!down.destroyed) down.additionalHeaders(h);
    });
    up.on('response', h => {
      counts.upstream_streams++;
      const status = String(h[':status'] || 'unknown');
      inc(counts.statuses, status);
      if (!down.destroyed) down.respond(h);
    });
    up.on('end', () => {
      counts.replies++;
    });
    if (!endStream) down.pipe(up);
    up.pipe(down);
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
} else if (mode === 'http1-observe') {
  const H2_PREFACE = Buffer.from('PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n');
  const obs = {
    mode,
    connections: 0,
    http1_connections: 0,
    h2c_connections: 0,
    http1_requests: 0,
    methods: {},
    statuses: {},
  };

  const server = net.createServer(down => {
    obs.connections++;
    let classified = false;
    let clientBuf = Buffer.alloc(0);
    let serverBuf = Buffer.alloc(0);
    const up = net.connect(Number(authority.port), authority.hostname);

    down.on('data', chunk => {
      if (!classified) {
        clientBuf = Buffer.concat([clientBuf, chunk]);
        if (clientBuf.length >= H2_PREFACE.length && clientBuf.subarray(0, H2_PREFACE.length).equals(H2_PREFACE)) {
          classified = true;
          obs.h2c_connections++;
        } else if (clientBuf.includes('\r\n')) {
          classified = true;
          obs.http1_connections++;
        }
      }
      // Count HTTP/1.1 request lines coarsely when visible at chunk boundaries
      const text = chunk.toString('latin1');
      for (const m of text.matchAll(/(?:^|\r\n)(GET|PUT|POST|HEAD|DELETE) \/v\d+\/\S+ HTTP\/1\.1\r\n/g)) {
        obs.http1_requests++;
        inc(obs.methods, m[1]);
      }
      up.write(chunk);
    });

    up.on('data', chunk => {
      const text = chunk.toString('latin1');
      for (const m of text.matchAll(/HTTP\/1\.1 (\d{3}) /g)) {
        inc(obs.statuses, m[1]);
      }
      down.write(chunk);
    });

    down.on('end', () => up.end());
    up.on('end', () => down.end());
    down.on('error', () => up.destroy());
    up.on('error', () => down.destroy());
  });

  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  console.log(`READY 127.0.0.1:${server.address().port}`);

  process.once('SIGTERM', () => {
    server.close();
    console.log(`SUMMARY ${JSON.stringify(obs)}`);
    process.exit(0);
  });
} else {
  console.error(`unknown mode: ${mode}`);
  process.exit(2);
}
