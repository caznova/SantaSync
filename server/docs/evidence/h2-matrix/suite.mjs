// Bounded, non-destructive native HTTP/2 conformance suite for the 27 stock
// HTTP/1.1 wire cases skipped by docs/evidence/h2-conformance.
// Uses standard Node.js node:http2 client APIs over disposable loopback only.
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import { once } from 'node:events';
import { readFileSync } from 'node:fs';
import h2 from 'node:http2';

// ---------------------------------------------------------------------------
// Pure-JS BLAKE3-256 (standard spec, verified against official vectors below)
// ---------------------------------------------------------------------------
const B3_IV = new Uint32Array([
  0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
  0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
]);
const B3_PERM = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8];
const CHUNK_START = 1, CHUNK_END = 2, PARENT = 4, ROOT = 8;

function rotr(x, n) {
  return (x >>> n) | (x << (32 - n));
}
function g(s, a, b, c, d, mx, my) {
  s[a] = (s[a] + s[b] + mx) >>> 0;
  s[d] = rotr(s[d] ^ s[a], 16);
  s[c] = (s[c] + s[d]) >>> 0;
  s[b] = rotr(s[b] ^ s[c], 12);
  s[a] = (s[a] + s[b] + my) >>> 0;
  s[d] = rotr(s[d] ^ s[a], 8);
  s[c] = (s[c] + s[d]) >>> 0;
  s[b] = rotr(s[b] ^ s[c], 7);
}
function compress(cv, blockWords, counter, blockLen, flags) {
  const s = new Uint32Array([
    cv[0], cv[1], cv[2], cv[3], cv[4], cv[5], cv[6], cv[7],
    B3_IV[0], B3_IV[1], B3_IV[2], B3_IV[3],
    counter >>> 0, Math.floor(counter / 0x100000000) >>> 0, blockLen >>> 0, flags >>> 0,
  ]);
  let m = Uint32Array.from(blockWords);
  for (let r = 0; r < 7; r++) {
    g(s, 0, 4, 8, 12, m[0], m[1]);
    g(s, 1, 5, 9, 13, m[2], m[3]);
    g(s, 2, 6, 10, 14, m[4], m[5]);
    g(s, 3, 7, 11, 15, m[6], m[7]);
    g(s, 0, 5, 10, 15, m[8], m[9]);
    g(s, 1, 6, 11, 12, m[10], m[11]);
    g(s, 2, 7, 8, 13, m[12], m[13]);
    g(s, 3, 4, 9, 14, m[14], m[15]);
    if (r < 6) {
      const next = new Uint32Array(16);
      for (let i = 0; i < 16; i++) next[i] = m[B3_PERM[i]];
      m = next;
    }
  }
  for (let i = 0; i < 8; i++) {
    s[i] ^= s[i + 8];
    s[i + 8] ^= cv[i];
  }
  return s;
}
function wordsFromBytes(buf, offset, len) {
  const w = new Uint32Array(16);
  for (let i = 0; i < len; i++) {
    w[i >>> 2] |= buf[offset + i] << ((i & 3) * 8);
  }
  return w;
}
function blake3Hex(input) {
  const buf = Buffer.isBuffer(input) ? input : Buffer.from(input);
  const cvStack = [];
  const totalChunks = Math.max(1, Math.ceil(buf.length / 1024));
  let finalOut = null;
  for (let chunkIdx = 0; chunkIdx < totalChunks; chunkIdx++) {
    const start = chunkIdx * 1024;
    const end = Math.min(start + 1024, buf.length);
    const chunkLen = end - start;
    let cv = new Uint32Array(B3_IV);
    const blocks = Math.max(1, Math.ceil(chunkLen / 64));
    for (let b = 0; b < blocks; b++) {
      const bStart = start + b * 64;
      const bLen = Math.min(64, end - bStart);
      let flags = 0;
      if (b === 0) flags |= CHUNK_START;
      if (b === blocks - 1) flags |= CHUNK_END;
      const isLastBlock = chunkIdx === totalChunks - 1 && b === blocks - 1;
      if (isLastBlock && cvStack.length === 0) {
        finalOut = compress(cv, wordsFromBytes(buf, bStart, bLen), chunkIdx, bLen, flags | ROOT);
      } else {
        const out = compress(cv, wordsFromBytes(buf, bStart, bLen), chunkIdx, bLen, flags);
        cv = out.subarray(0, 8);
      }
    }
    if (finalOut) break;
    let newCv = cv;
    let t = chunkIdx + 1;
    while ((t & 1) === 0 && chunkIdx < totalChunks - 1) {
      const left = cvStack.pop();
      const parentWords = new Uint32Array(16);
      parentWords.set(left, 0);
      parentWords.set(newCv, 8);
      newCv = compress(B3_IV, parentWords, 0, 64, PARENT).subarray(0, 8);
      t >>>= 1;
    }
    cvStack.push(newCv);
  }
  while (!finalOut) {
    const right = cvStack.pop();
    const left = cvStack.pop();
    const parentWords = new Uint32Array(16);
    parentWords.set(left, 0);
    parentWords.set(right, 8);
    const flags = PARENT | (cvStack.length === 0 ? ROOT : 0);
    const out = compress(B3_IV, parentWords, 0, 64, flags);
    if (cvStack.length === 0) finalOut = out;
    else cvStack.push(out.subarray(0, 8));
  }
  const digest = Buffer.alloc(32);
  for (let i = 0; i < 8; i++) digest.writeUInt32LE(finalOut[i], i * 4);
  return digest.toString('hex');
}

// Self-verify BLAKE3 against official empty & multi-chunk vectors.
assert.equal(
  blake3Hex(Buffer.alloc(0)),
  'af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262',
);
{
  const v = Buffer.alloc(2048);
  for (let i = 0; i < v.length; i++) v[i] = i % 251;
  assert.equal(
    blake3Hex(v),
    'e776b6028c7cd22a4d0ba182a8bf62205d2ef576467e838ed6f2529b85fba24a',
  );
}

// ---------------------------------------------------------------------------
// CLI argument parsing (loopback-only; token read from file, never logged)
// ---------------------------------------------------------------------------
function parseArgs(argv) {
  const out = {};
  for (let i = 0; i < argv.length; i += 2) {
    const k = argv[i];
    const v = argv[i + 1];
    assert.ok(k.startsWith('--') && v !== undefined, `bad arg: ${k}`);
    out[k.slice(2)] = v;
  }
  return out;
}

const args = parseArgs(process.argv.slice(2));
const mode = args.mode;
assert.ok(mode === 'h2c' || mode === 'tls-h2', 'mode must be h2c or tls-h2');
const targetUrl = new URL(args.url);
assert.equal(targetUrl.hostname, '127.0.0.1', 'loopback 127.0.0.1 only');
assert.equal(targetUrl.protocol, mode === 'tls-h2' ? 'https:' : 'http:');
const token = readFileSync(args['token-file'], 'utf8').trim();
assert.ok(token.length >= 32, 'disposable token too short');
const ca = args.ca ? readFileSync(args.ca) : undefined;

const OCTETS = 'application/octet-stream';
const JSON_CT = 'application/json';

function randomRecordId() {
  return crypto.randomBytes(16).toString('hex');
}

// ---------------------------------------------------------------------------
// HTTP/2 connection & request helpers
// ---------------------------------------------------------------------------
const session = h2.connect(targetUrl.origin, ca ? { ca } : {});
let sessionErrors = 0;
let goaways = 0;
const rstObservations = [];

session.on('error', err => {
  sessionErrors++;
  console.error(`session error: ${err.code || err.name}`);
});
session.on('goaway', (code, lastStreamId) => {
  goaways++;
  console.log(`OBS goaway code=${code} lastStreamId=${lastStreamId}`);
});
await once(session, 'connect');

if (mode === 'tls-h2') {
  assert.equal(session.socket.encrypted, true);
  assert.equal(session.socket.authorized, true);
  assert.equal(session.alpnProtocol, 'h2');
  console.log(`PROTO mode=tls-h2 tls=${session.socket.getProtocol()} alpn=${session.alpnProtocol} authorized=${session.socket.authorized}`);
} else {
  assert.equal(Boolean(session.socket.encrypted), false);
  assert.equal(session.alpnProtocol, 'h2c');
  console.log(`PROTO mode=h2c tls=none alpn=h2c (prior knowledge)`);
}

function headerList(raw) {
  const out = [];
  for (let i = 0; i < raw.length; i += 2) {
    if (raw[i] !== ':status') out.push([raw[i], raw[i + 1]]);
  }
  return out;
}

function getAllHeaders(rawPairs, name) {
  return rawPairs.filter(([k]) => k === name).map(([, v]) => v);
}

function checkResponseEnvelope(res, method) {
  const ce = getAllHeaders(res.rawPairs, 'content-encoding');
  for (const v of ce) {
    assert.equal(v.toLowerCase(), 'identity', `unexpected content-encoding: ${v}`);
  }
  assert.equal(res.sawTrailers, false, 'unexpected HTTP/2 trailers');
  assert.equal(getAllHeaders(res.rawPairs, 'trailer').length, 0, 'unexpected Trailer header');
  if (method === 'HEAD') {
    assert.equal(res.body.length, 0, 'HEAD response must carry zero body bytes');
    assert.equal(res.dataChunks, 0, 'HEAD response must carry zero DATA chunks');
  } else if (res.status >= 400) {
    const cts = getAllHeaders(res.rawPairs, 'content-type');
    assert.equal(cts.length, 1, `expected single content-type on error, got ${cts.length}`);
    assert.ok(
      cts[0].toLowerCase().startsWith('application/json'),
      `expected application/json error content-type, got ${cts[0]}`,
    );
    const parsed = JSON.parse(res.body.toString('utf8'));
    assert.equal(typeof parsed?.error?.code, 'string', 'missing error.code');
    assert.equal(typeof parsed?.error?.message, 'string', 'missing error.message');
    return parsed;
  } else if (method === 'PUT' && (res.status === 200 || res.status === 201)) {
    const cls = getAllHeaders(res.rawPairs, 'content-length');
    assert.deepEqual(cls, ['0'], `PUT ${res.status} must declare content-length: 0`);
    assert.equal(res.body.length, 0, `PUT ${res.status} must carry empty body`);
  }
  return null;
}

function assertErrorReply(res, method, expectedStatus, expectedCode) {
  assert.equal(res.status, expectedStatus, `expected HTTP ${expectedStatus}, got ${res.status}`);
  const parsed = checkResponseEnvelope(res, method);
  assert.equal(parsed.error.code, expectedCode, `expected error.code=${expectedCode}, got ${parsed.error.code}`);
  return parsed;
}

function exchange(method, path, extraHeaders = {}, body = null, { auth = token, autoCL = true, timeoutMs = 20000 } = {}) {
  return new Promise((resolve, reject) => {
    const headers = Object.assign(Object.create(null), {
      ':method': method,
      ':path': `/v1${path}`,
    });
    if (auth !== null) headers.authorization = `Bearer ${auth}`;
    for (const [k, v] of Object.entries(extraHeaders)) headers[k] = v;
    if (autoCL && body !== null && !('content-length' in headers)) {
      headers['content-length'] = String(body.length);
    }
    const endStream = body === null;
    const stream = session.request(headers, { endStream });
    let status = null;
    let respHeaders = null;
    let rawPairs = [];
    let endStreamOnHeaders = false;
    let sawTrailers = false;
    let dataChunks = 0;
    const chunks = [];
    let settled = false;
    const timer = setTimeout(() => {
      if (!settled) {
        settled = true;
        stream.destroy();
        reject(new Error(`timeout on ${method} ${path}`));
      }
    }, timeoutMs);

    stream.on('response', (h, flags, raw) => {
      status = h[':status'];
      respHeaders = h;
      rawPairs = headerList(raw);
      endStreamOnHeaders = Boolean(flags & h2.constants.NGHTTP2_FLAG_END_STREAM);
    });
    stream.on('trailers', () => { sawTrailers = true; });
    stream.on('data', chunk => {
      dataChunks++;
      chunks.push(chunk);
    });
    stream.on('end', () => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        resolve({
          status,
          headers: respHeaders,
          rawPairs,
          body: Buffer.concat(chunks),
          dataChunks,
          endStreamOnHeaders,
          sawTrailers,
          rstCode: stream.rstCode,
        });
      }
    });
    stream.on('error', err => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        reject(err);
      }
    });
    stream.on('close', () => {
      if (stream.rstCode) {
        rstObservations.push({ op: `${method} ${path}`, rstCode: stream.rstCode });
      }
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        if (status !== null) {
          resolve({
            status,
            headers: respHeaders,
            rawPairs,
            body: Buffer.concat(chunks),
            dataChunks,
            endStreamOnHeaders,
            sawTrailers,
            rstCode: stream.rstCode,
          });
        } else {
          reject(new Error(`stream closed before response (rstCode=${stream.rstCode})`));
        }
      }
    });

    if (body !== null) {
      let pos = 0;
      function pump() {
        if (stream.destroyed || stream.closed || stream.writableEnded) return;
        while (pos < body.length) {
          const next = Math.min(pos + 65536, body.length);
          const ok = stream.write(body.subarray(pos, next));
          pos = next;
          if (!ok) {
            stream.once('drain', pump);
            return;
          }
        }
        stream.end();
      }
      pump();
    }
  });
}

// Wait for response on an open stream WITHOUT sending any DATA frames.
function exchangePreBody(method, path, extraHeaders = {}, { auth = token, timeoutMs = 10000 } = {}) {
  return new Promise((resolve, reject) => {
    const headers = Object.assign(Object.create(null), {
      ':method': method,
      ':path': `/v1${path}`,
    });
    if (auth !== null) headers.authorization = `Bearer ${auth}`;
    for (const [k, v] of Object.entries(extraHeaders)) headers[k] = v;

    const stream = session.request(headers, { endStream: false });
    let status = null;
    let respHeaders = null;
    let rawPairs = [];
    let sawTrailers = false;
    let dataChunks = 0;
    const chunks = [];
    let settled = false;
    const timer = setTimeout(() => {
      if (!settled) {
        settled = true;
        stream.destroy();
        reject(new Error(`pre-body response timeout on ${method} ${path}`));
      }
    }, timeoutMs);

    stream.on('response', (h, _flags, raw) => {
      status = h[':status'];
      respHeaders = h;
      rawPairs = headerList(raw);
    });
    stream.on('trailers', () => { sawTrailers = true; });
    stream.on('data', chunk => { dataChunks++; chunks.push(chunk); });
    stream.on('end', () => {
      // Response finished before client sent any DATA!
      // Close client write side cleanly if server did not already reset.
      if (!stream.closed && !stream.destroyed) {
        stream.close(h2.constants.NGHTTP2_NO_ERROR);
      }
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        resolve({
          status,
          headers: respHeaders,
          rawPairs,
          body: Buffer.concat(chunks),
          dataChunks,
          sawTrailers,
          rstCode: stream.rstCode,
        });
      }
    });
    stream.on('error', err => {
      if (!settled && status !== null) {
        // Server sent response then reset unfinished request stream (normal RFC 9113 §8.1).
        settled = true;
        clearTimeout(timer);
        resolve({
          status,
          headers: respHeaders,
          rawPairs,
          body: Buffer.concat(chunks),
          dataChunks,
          sawTrailers,
          rstCode: stream.rstCode,
          streamError: err.code || err.name,
        });
      } else if (!settled) {
        settled = true;
        clearTimeout(timer);
        reject(err);
      }
    });
    stream.on('close', () => {
      if (stream.rstCode) {
        rstObservations.push({ op: `pre-body ${method} ${path}`, rstCode: stream.rstCode });
      }
      if (!settled && status !== null) {
        settled = true;
        clearTimeout(timer);
        resolve({
          status,
          headers: respHeaders,
          rawPairs,
          body: Buffer.concat(chunks),
          dataChunks,
          sawTrailers,
          rstCode: stream.rstCode,
        });
      }
    });
  });
}

// Eagerly stream a 1 MiB body while awaiting an early final response.
function exchangeEarlyLargeBody(method, path, extraHeaders = {}, bodyLen = 1048576, { auth = token, timeoutMs = 15000 } = {}) {
  return new Promise((resolve, reject) => {
    const headers = Object.assign(Object.create(null), {
      ':method': method,
      ':path': `/v1${path}`,
      'content-length': String(bodyLen),
    });
    if (auth !== null) headers.authorization = `Bearer ${auth}`;
    for (const [k, v] of Object.entries(extraHeaders)) headers[k] = v;

    const stream = session.request(headers, { endStream: false });
    let status = null;
    let respHeaders = null;
    let rawPairs = [];
    let sawTrailers = false;
    let dataChunks = 0;
    const chunks = [];
    let bytesWritten = 0;
    let settled = false;
    let responseEnded = false;
    let streamError = null;
    const timer = setTimeout(() => {
      if (!settled) {
        settled = true;
        stream.destroy();
        reject(new Error(`early large-body timeout on ${method} ${path}`));
      }
    }, timeoutMs);

    function finish() {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      const observedRst = stream.rstCode;
      if (!stream.closed && !stream.destroyed) {
        stream.close(h2.constants.NGHTTP2_NO_ERROR);
      }
      resolve({
        status,
        headers: respHeaders,
        rawPairs,
        body: Buffer.concat(chunks),
        dataChunks,
        sawTrailers,
        bytesWritten,
        rstCode: observedRst,
        streamError,
      });
    }

    stream.on('response', (h, _flags, raw) => {
      status = h[':status'];
      respHeaders = h;
      rawPairs = headerList(raw);
    });
    stream.on('trailers', () => { sawTrailers = true; });
    stream.on('data', chunk => { dataChunks++; chunks.push(chunk); });
    stream.on('end', () => {
      responseEnded = true;
      finish();
    });
    stream.on('error', err => {
      streamError = err.code || err.name;
      if (responseEnded || status !== null) {
        finish();
      } else if (!settled) {
        settled = true;
        clearTimeout(timer);
        reject(err);
      }
    });
    stream.on('close', () => {
      if (stream.rstCode) {
        rstObservations.push({ op: `early-large ${method} ${path}`, rstCode: stream.rstCode });
      }
      if (!settled && status !== null) {
        finish();
      } else if (!settled) {
        settled = true;
        clearTimeout(timer);
        reject(new Error(`closed before response on ${method} ${path} (rstCode=${stream.rstCode})`));
      }
    });

    const chunk64k = Buffer.alloc(65536, 0);
    function pump() {
      if (stream.destroyed || stream.closed || stream.writableEnded || settled) return;
      while (bytesWritten < bodyLen) {
        if (stream.destroyed || stream.closed || stream.writableEnded || settled) return;
        const n = Math.min(chunk64k.length, bodyLen - bytesWritten);
        const slice = n === chunk64k.length ? chunk64k : chunk64k.subarray(0, n);
        let ok;
        try {
          ok = stream.write(slice);
        } catch {
          return;
        }
        bytesWritten += n;
        if (!ok) {
          stream.once('drain', pump);
          return;
        }
      }
      if (!stream.destroyed && !stream.closed && !stream.writableEnded) {
        try { stream.end(); } catch {}
      }
    }
    pump();
  });
}

async function getStats() {
  const r = await exchange('GET', '/stats');
  assert.equal(r.status, 200);
  return JSON.parse(r.body.toString('utf8'));
}

// ---------------------------------------------------------------------------
// Structured check runner with explicit separate buckets
// ---------------------------------------------------------------------------
const counts = {
  stock_equivalent: { passed: 0, failed: 0 },
  not_applicable_h1_wire: 0,
  mapped_native_h2: { passed: 0, failed: 0 },
};

async function runStockEquiv(stockName, fn) {
  try {
    const detail = await fn();
    counts.stock_equivalent.passed++;
    console.log(`PASS [stock-equiv] ${stockName}${detail ? ` (${detail})` : ''}`);
  } catch (err) {
    counts.stock_equivalent.failed++;
    console.log(`FAIL [stock-equiv] ${stockName}: ${err.message}`);
  }
}

function recordNotApplicable(stockName, reason) {
  counts.not_applicable_h1_wire++;
  console.log(`N/A  [h1-wire-only] ${stockName}: ${reason}`);
}

async function runMappedNative(name, fn) {
  try {
    const detail = await fn();
    counts.mapped_native_h2.passed++;
    console.log(`PASS [mapped-h2]   ${name}${detail ? ` (${detail})` : ''}`);
  } catch (err) {
    counts.mapped_native_h2.failed++;
    console.log(`FAIL [mapped-h2]   ${name}: ${err.message}`);
  }
}

// ---------------------------------------------------------------------------
// Execute the 27-case matrix + mapped native HTTP/2 invariants
// ---------------------------------------------------------------------------
const statsBefore = await getStats();
assert.equal(statsBefore.vault_initialized, false, 'requires fresh vault');
assert.equal(statsBefore.blob_count, 0, 'requires empty blob store');
assert.equal(statsBefore.log_head, 0, 'requires empty log');

const framingBlob = crypto.randomBytes(64);
const framingBlobId = blake3Hex(framingBlob);

// --- Group A: 4 stock cases — Missing Content-Length (Direct H2 equivalent) ---
await runStockEquiv('vault.no_content_length_or_te.411', async () => {
  const r = await exchange('PUT', '/vault', { 'if-none-match': '*' }, null, { autoCL: false });
  assertErrorReply(r, 'PUT', 411, 'length_required');
  return `status=411 code=length_required`;
});

await runStockEquiv('blob.no_content_length_or_te.411', async () => {
  const r = await exchange('PUT', `/blobs/${framingBlobId}`, {}, null, { autoCL: false });
  assertErrorReply(r, 'PUT', 411, 'length_required');
  return `status=411 code=length_required`;
});

await runStockEquiv('missing.no_content_length_or_te.411', async () => {
  const r = await exchange('POST', '/blobs/missing', { 'content-type': JSON_CT }, null, { autoCL: false });
  assertErrorReply(r, 'POST', 411, 'length_required');
  return `status=411 code=length_required`;
});

await runStockEquiv('log.no_content_length_or_te.411', async () => {
  const r = await exchange('POST', '/log', { 'x-ssync-record-id': randomRecordId() }, null, { autoCL: false });
  assertErrorReply(r, 'POST', 411, 'length_required');
  return `status=411 code=length_required`;
});

// --- Group B: 6 stock cases — Transfer-Encoding / chunked (N/A on HTTP/2 wire) ---
recordNotApplicable(
  'blob.other_transfer_coding.411_or_bare_400_and_close',
  'RFC 9113 §8.2.2 forbids transfer-encoding in HTTP/2; standard client API rejects transfer-encoding: gzip locally',
);
recordNotApplicable(
  'blob.put.chunked_without_content_length.411_length_required',
  'RFC 9113 §8.2.2 forbids transfer-encoding: chunked in HTTP/2; mapped to h2.blob.streamed_data_no_content_length.411',
);
recordNotApplicable(
  'blob.missing.chunked_without_length.411',
  'RFC 9113 §8.2.2 forbids transfer-encoding: chunked in HTTP/2; mapped to h2.missing.streamed_data_no_content_length.411',
);
recordNotApplicable(
  'vault.transfer_coding.rejected_before_body',
  'RFC 9113 §8.2.2 forbids transfer-encoding: chunked in HTTP/2; mapped to h2.vault.no_content_length_open_stream.rejected_before_body',
);
recordNotApplicable(
  'vault.chunked.411_length_required',
  'RFC 9113 §8.2.2 forbids transfer-encoding: chunked in HTTP/2; mapped to h2.vault.streamed_data_no_content_length.411',
);
recordNotApplicable(
  'log.chunked.411_length_required',
  'RFC 9113 §8.2.2 forbids transfer-encoding: chunked in HTTP/2; mapped to h2.log.streamed_data_no_content_length.411',
);

// Mapped native HTTP/2 invariants for Group B (counted separately)
await runMappedNative('h2.client.forbids_transfer_encoding_gzip', async () => {
  assert.throws(
    () => session.request({ ':method': 'PUT', ':path': `/v1/blobs/${framingBlobId}`, 'transfer-encoding': 'gzip' }),
    { code: 'ERR_HTTP2_INVALID_CONNECTION_HEADERS' },
  );
  return 'ERR_HTTP2_INVALID_CONNECTION_HEADERS';
});

await runMappedNative('h2.client.forbids_transfer_encoding_chunked', async () => {
  assert.throws(
    () => session.request({ ':method': 'PUT', ':path': '/v1/vault', 'transfer-encoding': 'chunked' }),
    { code: 'ERR_HTTP2_INVALID_CONNECTION_HEADERS' },
  );
  return 'ERR_HTTP2_INVALID_CONNECTION_HEADERS';
});

await runMappedNative('h2.vault.no_content_length_open_stream.rejected_before_body', async () => {
  const r = await exchangePreBody('PUT', '/vault', { 'if-none-match': '*' });
  assertErrorReply(r, 'PUT', 411, 'length_required');
  return `status=411 pre-body rst=${r.rstCode}`;
});

await runMappedNative('h2.vault.streamed_data_no_content_length.411', async () => {
  const r = await exchange('PUT', '/vault', { 'if-none-match': '*', 'content-type': OCTETS }, Buffer.from('wrapped'), { autoCL: false });
  assertErrorReply(r, 'PUT', 411, 'length_required');
  return `status=411 code=length_required`;
});

await runMappedNative('h2.blob.streamed_data_no_content_length.411', async () => {
  const r = await exchange('PUT', `/blobs/${framingBlobId}`, { 'content-type': OCTETS }, framingBlob, { autoCL: false });
  assertErrorReply(r, 'PUT', 411, 'length_required');
  return `status=411 code=length_required`;
});

await runMappedNative('h2.missing.streamed_data_no_content_length.411', async () => {
  const r = await exchange('POST', '/blobs/missing', { 'content-type': JSON_CT }, Buffer.from('{"ids":[]}'), { autoCL: false });
  assertErrorReply(r, 'POST', 411, 'length_required');
  return `status=411 code=length_required`;
});

await runMappedNative('h2.log.streamed_data_no_content_length.411', async () => {
  const r = await exchange('POST', '/log', { 'x-ssync-record-id': randomRecordId(), 'content-type': OCTETS }, Buffer.from('record'), { autoCL: false });
  assertErrorReply(r, 'POST', 411, 'length_required');
  return `status=411 code=length_required`;
});

// --- Group C: 1 stock case — Content-Encoding rejected before body ---
await runStockEquiv('vault.content_coding.rejected_before_body', async () => {
  const r = await exchangePreBody('PUT', '/vault', {
    'if-none-match': '*',
    'content-encoding': 'gzip',
    'content-length': '1',
  });
  assertErrorReply(r, 'PUT', 400, 'bad_request');
  return `status=400 pre-body rst=${r.rstCode}`;
});

// Verify zero storage mutation from all framing rejections
await runMappedNative('h2.framing.rejected_writes_leave_storage_unchanged', async () => {
  const v = await exchange('GET', '/vault');
  assertErrorReply(v, 'GET', 404, 'not_found');
  const b = await exchange('GET', `/blobs/${framingBlobId}`);
  assertErrorReply(b, 'GET', 404, 'not_found');
  const after = await getStats();
  for (const k of ['blob_count', 'blob_bytes', 'log_head', 'log_bytes', 'vault_initialized']) {
    assert.equal(after[k], statsBefore[k], `stats.${k} changed`);
  }
  return 'vault=404 blob=404 stats=unchanged';
});

// --- Group D: 2 stock cases — HEAD zero-body invariant ---
const headBlob = crypto.randomBytes(193);
const headBlobId = blake3Hex(headBlob);
const absentBlobId = blake3Hex(crypto.randomBytes(32));
{
  const putRes = await exchange('PUT', `/blobs/${headBlobId}`, { 'content-type': OCTETS }, headBlob);
  assert.equal(putRes.status, 201);
  checkResponseEnvelope(putRes, 'PUT');
}

await runStockEquiv('blob.head.no_body', async () => {
  const r = await exchange('HEAD', `/blobs/${headBlobId}`);
  assert.equal(r.status, 200);
  checkResponseEnvelope(r, 'HEAD');
  assert.deepEqual(getAllHeaders(r.rawPairs, 'content-length'), [String(headBlob.length)]);
  assert.deepEqual(getAllHeaders(r.rawPairs, 'etag'), [`"${headBlobId}"`]);
  assert.deepEqual(getAllHeaders(r.rawPairs, 'accept-ranges'), ['bytes']);
  assert.equal(r.dataChunks, 0);
  assert.equal(r.body.length, 0);
  return `status=200 cl=${headBlob.length} data_chunks=0 end_stream_on_headers=${r.endStreamOnHeaders}`;
});

await runStockEquiv('blob.head.error_no_body', async () => {
  const r = await exchange('HEAD', `/blobs/${absentBlobId}`);
  assert.equal(r.status, 404);
  checkResponseEnvelope(r, 'HEAD');
  assert.equal(r.dataChunks, 0);
  assert.equal(r.body.length, 0);
  return `status=404 data_chunks=0 end_stream_on_headers=${r.endStreamOnHeaders}`;
});

// --- Group E (part 1): 1 stock case — missing >1MiB 413 before body ---
await runStockEquiv('blob.missing.over_one_mib.413_before_body', async () => {
  const r = await exchangePreBody('POST', '/blobs/missing', {
    'content-type': JSON_CT,
    'content-length': '1048577',
  });
  assertErrorReply(r, 'POST', 413, 'too_large');
  return `status=413 pre-body rst=${r.rstCode}`;
});

// --- Group F: 9 stock cases — Partial and truncated upload visibility & retry ---
{
  // Prefix itself hashes to partialId so mistaken EOF completion would publish it.
  const partialBody = crypto.randomBytes(4096);
  const partialId = blake3Hex(partialBody);
  const partialPath = `/blobs/${partialId}`;
  let partialStream = null;
  let partialStatus = null;
  let partialClosed = null;

  await runStockEquiv('blob.partial_upload.send_prefix', async () => {
    partialStream = session.request(
      {
        ':method': 'PUT',
        ':path': `/v1${partialPath}`,
        authorization: `Bearer ${token}`,
        'content-type': OCTETS,
        'content-length': String(partialBody.length * 2),
      },
      { endStream: false },
    );
    partialStream.on('response', h => { partialStatus = h[':status']; });
    partialStream.on('error', () => {});
    partialClosed = once(partialStream, 'close');
    await new Promise((resolve, reject) => {
      partialStream.write(partialBody, err => (err ? reject(err) : resolve()));
    });
    // Allow prefix DATA frame to cross loopback/proxy and reach server handler.
    await new Promise(r => setTimeout(r, 100));
    assert.equal(partialStatus, null, 'partial upload must not be acknowledged mid-body');
    return `sent=${partialBody.length}/${partialBody.length * 2}`;
  });

  await runStockEquiv('blob.in_progress.invisible_to_get', async () => {
    assert.ok(partialStream, 'partial upload stream not open');
    const r = await exchange('GET', partialPath);
    assertErrorReply(r, 'GET', 404, 'not_found');
    return 'status=404';
  });

  await runStockEquiv('blob.in_progress.invisible_to_head', async () => {
    assert.ok(partialStream, 'partial upload stream not open');
    const r = await exchange('HEAD', partialPath);
    assert.equal(r.status, 404);
    checkResponseEnvelope(r, 'HEAD');
    return 'status=404 data_chunks=0';
  });

  await runStockEquiv('blob.in_progress.reported_missing', async () => {
    assert.ok(partialStream, 'partial upload stream not open');
    const r = await exchange('POST', '/blobs/missing', { 'content-type': JSON_CT }, Buffer.from(JSON.stringify({ ids: [partialId] })));
    assert.equal(r.status, 200);
    assert.deepEqual(JSON.parse(r.body.toString('utf8')).missing, [partialId]);
    return 'missing=[id]';
  });

  await runStockEquiv('blob.truncated_upload.not_acknowledged', async () => {
    assert.ok(partialStream, 'partial upload stream not open');
    // Native HTTP/2 mid-body abort: RST_STREAM(CANCEL)
    partialStream.close(h2.constants.NGHTTP2_CANCEL);
    await partialClosed;
    assert.ok(partialStatus === null || (partialStatus >= 400 && partialStatus < 600),
      `truncated upload must not return 2xx, got ${partialStatus}`);
    return `rst=CANCEL(8) status=${partialStatus ?? 'none'}`;
  });

  await runStockEquiv('blob.truncated.invisible_to_get', async () => {
    const r = await exchange('GET', partialPath);
    assertErrorReply(r, 'GET', 404, 'not_found');
    return 'status=404';
  });

  await runStockEquiv('blob.truncated.invisible_to_head', async () => {
    const r = await exchange('HEAD', partialPath);
    assert.equal(r.status, 404);
    checkResponseEnvelope(r, 'HEAD');
    return 'status=404 data_chunks=0';
  });

  await runStockEquiv('blob.truncated.reported_missing', async () => {
    const r = await exchange('POST', '/blobs/missing', { 'content-type': JSON_CT }, Buffer.from(JSON.stringify({ ids: [partialId] })));
    assert.equal(r.status, 200);
    assert.deepEqual(JSON.parse(r.body.toString('utf8')).missing, [partialId]);
    return 'missing=[id]';
  });

  await runStockEquiv('blob.truncated_upload.full_retry_new_201', async () => {
    const putR = await exchange('PUT', partialPath, { 'content-type': OCTETS }, partialBody);
    assert.equal(putR.status, 201);
    checkResponseEnvelope(putR, 'PUT');
    const getR = await exchange('GET', partialPath);
    assert.equal(getR.status, 200);
    assert.equal(Buffer.compare(getR.body, partialBody), 0, 'retry GET bytes mismatch');
    return 'retry=201 get=exact';
  });

  // Mapped native H2 check: premature END_STREAM with DATA < declared content-length
  await runMappedNative('h2.blob.truncated_short_end_stream.not_acknowledged', async () => {
    const shortBody = crypto.randomBytes(4096);
    const shortId = blake3Hex(shortBody);
    const shortPath = `/blobs/${shortId}`;
    const outcome = await new Promise(resolve => {
      const s = session.request(
        {
          ':method': 'PUT',
          ':path': `/v1${shortPath}`,
          authorization: `Bearer ${token}`,
          'content-type': OCTETS,
          'content-length': String(shortBody.length * 2),
        },
        { endStream: false },
      );
      let status = null;
      let errCode = null;
      s.on('response', h => { status = h[':status']; });
      s.on('error', err => { errCode = err.code || err.name; });
      s.on('close', () => resolve({ status, rstCode: s.rstCode, errCode }));
      s.end(shortBody);
    });
    assert.ok(
      outcome.status === null || (outcome.status >= 400 && outcome.status < 600),
      `short END_STREAM must not be acknowledged with 2xx, got ${JSON.stringify(outcome)}`,
    );
    const g = await exchange('GET', shortPath);
    assertErrorReply(g, 'GET', 404, 'not_found');
    return `status=${outcome.status ?? 'none'} rst=${outcome.rstCode} err=${outcome.errCode ?? 'none'} get=404`;
  });
}

// --- Group E (part 2): 3 stock cases — Large body early 401 / 404 / 412 ---
const vaultBytes = crypto.randomBytes(64);
{
  const vPut = await exchange('PUT', '/vault', { 'if-none-match': '*', 'content-type': OCTETS }, vaultBytes);
  assert.equal(vPut.status, 201);
  checkResponseEnvelope(vPut, 'PUT');
}

await runStockEquiv('transport.large_body_early_401', async () => {
  const r = await exchangeEarlyLargeBody('PUT', '/vault', {}, 1048576, { auth: 'invalid' });
  assertErrorReply(r, 'PUT', 401, 'unauthorized');
  return `status=401 written=${r.bytesWritten} rst=${r.rstCode}`;
});

await runStockEquiv('transport.large_body_early_404', async () => {
  const r = await exchangeEarlyLargeBody('PUT', '/absent', {}, 1048576);
  assertErrorReply(r, 'PUT', 404, 'not_found');
  return `status=404 written=${r.bytesWritten} rst=${r.rstCode}`;
});

await runStockEquiv('transport.large_body_early_412', async () => {
  const r = await exchangeEarlyLargeBody('PUT', '/vault', { 'if-none-match': '*' }, 1048576);
  assertErrorReply(r, 'PUT', 412, 'precondition_failed');
  const v = await exchange('GET', '/vault');
  assert.equal(v.status, 200);
  assert.equal(Buffer.compare(v.body, vaultBytes), 0, 'vault bytes changed after 412');
  return `status=412 written=${r.bytesWritten} rst=${r.rstCode} vault=unchanged`;
});

// --- Group G: 1 stock case — Multiplexed wait wake on append ---
await runStockEquiv('log.wait.wakes_on_append_with_new_seq', async () => {
  const headR = await exchange('GET', '/log/head');
  assert.equal(headR.status, 200);
  const before = JSON.parse(headR.body.toString('utf8')).seq;
  const baselinePolls = (await getStats()).waiting_polls;

  const waitPromise = exchange('GET', `/log/wait?after=${before}&timeout_s=15`, {}, null, { timeoutMs: 20000 });
  const deadline = Date.now() + 10000;
  let observedPending = false;
  while (Date.now() < deadline) {
    const st = await getStats();
    if (st.waiting_polls > baselinePolls) {
      observedPending = true;
      break;
    }
    await new Promise(r => setTimeout(r, 25));
  }
  assert.equal(observedPending, true, 'long poll did not become pending');

  const t0 = Date.now();
  const appendR = await exchange('POST', '/log', {
    'x-ssync-record-id': randomRecordId(),
    'content-type': OCTETS,
  }, Buffer.from('wake'));
  assert.equal(appendR.status, 201);
  const appendedSeq = JSON.parse(appendR.body.toString('utf8')).seq;

  const wakeR = await waitPromise;
  const elapsedMs = Date.now() - t0;
  assert.equal(wakeR.status, 200);
  assert.equal(JSON.parse(wakeR.body.toString('utf8')).seq, appendedSeq);
  assert.ok(elapsedMs <= 5000, `wake took ${elapsedMs}ms > 5000ms`);
  return `before=${before} woke_seq=${appendedSeq} elapsed_ms=${elapsedMs}`;
});

// --- Final session health invariant ---
await runMappedNative('h2.session.reusable_after_all_cases', async () => {
  assert.equal(session.destroyed, false, 'session destroyed');
  assert.equal(goaways, 0, `unexpected GOAWAY count=${goaways}`);
  const h = await exchange('GET', '/health', {}, null, { auth: null });
  assert.equal(h.status, 200);
  assert.equal(JSON.parse(h.body.toString('utf8')).status, 'ok');
  return `goaways=0 session_errors=${sessionErrors} rst_events=${rstObservations.length}`;
});

session.close();
await once(session, 'close');

const totalStock = counts.stock_equivalent.passed + counts.stock_equivalent.failed + counts.not_applicable_h1_wire;
console.log(
  `SUMMARY mode=${mode}`
  + ` stock_skipped_mapped=${totalStock}`
  + ` stock_equiv_passed=${counts.stock_equivalent.passed}`
  + ` stock_equiv_failed=${counts.stock_equivalent.failed}`
  + ` stock_na_h1_wire=${counts.not_applicable_h1_wire}`
  + ` mapped_h2_passed=${counts.mapped_native_h2.passed}`
  + ` mapped_h2_failed=${counts.mapped_native_h2.failed}`
  + ` session_errors=${sessionErrors}`
  + ` goaways=${goaways}`,
);
if (
  totalStock !== 27
  || counts.stock_equivalent.failed > 0
  || counts.mapped_native_h2.failed > 0
  || sessionErrors > 0
) {
  process.exitCode = 1;
}
