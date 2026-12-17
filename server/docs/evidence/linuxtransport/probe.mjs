// Disposable implementation of the reverse-proxy topology in PROTOCOL.md section 2.
import h2 from 'node:http2';
import {readFileSync} from 'node:fs';
import {once} from 'node:events';
import assert from 'node:assert/strict';
const [origin, dir] = process.argv.slice(2);
const cert = readFileSync(`${dir}/cert`);
const token = readFileSync(`${dir}/token`, 'utf8').trim();
const upstream = h2.connect(origin);
const proxy = h2.createSecureServer({cert, key: readFileSync(`${dir}/key`)});
proxy.on('stream', (stream, headers) => {
  const req = upstream.request({...headers, ':scheme':'http', ':authority':new URL(origin).host});
  req.on('response', h => stream.respond(h));
  stream.pipe(req); req.pipe(stream);
});
proxy.listen(0, '127.0.0.1'); await once(proxy, 'listening');
try {
  for (const tls of [false, true]) {
    const client = tls ? h2.connect(`https://127.0.0.1:${proxy.address().port}`, {ca:cert}) : h2.connect(origin);
    try {
      await once(client, 'connect');
      if (tls) {
        assert.equal(client.socket.authorized, true); assert.equal(client.alpnProtocol, 'h2');
        console.log(`proxy: verified IP SAN; ${client.socket.getProtocol()} ALPN=${client.alpnProtocol}`);
      }
      await Promise.all([['health', false, 200], ['stats', false, 401], ['stats', true, 200]].map(async ([route, auth, code]) => {
        const req = client.request({':path':`/v1/${route}`, ...(auth ? {authorization:`Bearer ${token}`} : {})});
        req.end(); const [headers] = await once(req, 'response'); let body = '';
        for await (const chunk of req) body += chunk;
        assert.equal(headers[':status'], code); const data = JSON.parse(body);
        if (code === 200) assert.ok(data.capabilities.includes('h2'));
        console.log(`${tls?'proxy h2 -> h2c':'direct h2c'} stream=${req.id} GET ${route} auth=${auth} status=${code}`);
      }));
    } finally { client.destroy(); }
  }
} finally { upstream.destroy(); proxy.close(); }
