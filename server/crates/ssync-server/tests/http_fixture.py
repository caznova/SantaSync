"""HTTP helpers for disposable release-server subprocesses."""
import http.client
import os

BIN = os.environ.get('SSYNC_BIN', 'target/release/ssync-server')
TOKEN = 't' * 40


def cmd(root):
    return [BIN, '--data-dir', str(root), '--listen', '127.0.0.1:0']


def request(addr, method, path, body=None, **headers):
    conn = http.client.HTTPConnection(addr, timeout=30)
    try:
        conn.request(method, '/v1/' + path, body, {'Authorization': 'Bearer ' + TOKEN, **headers})
        reply = conn.getresponse()
        return reply.status, reply.read()
    finally:
        conn.close()
