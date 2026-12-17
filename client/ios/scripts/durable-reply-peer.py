"""Loopback simulator fixture: hold one successful blob reply, count subsequent writes."""
import http.client
import http.server
import sys
import threading
import urllib.parse

upstream = urllib.parse.urlsplit(sys.argv[1])
assert upstream.hostname in ('localhost', '127.0.0.1')
held, release, replied = threading.Event(), threading.Event(), threading.Event()
lock = threading.Lock()
armed = False
writes = 0


class Peer(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'
    def log_message(self, *args):
        pass

    def reply(self, status, data):
        self.send_response(status)
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        if self.command != 'HEAD':
            self.wfile.write(data)

    def dispatch(self):
        global writes, armed
        with lock:
            if self.path.startswith('/probe/'):
                op = self.path[7:]
                if op == 'arm':
                    held.clear(); release.clear(); replied.clear(); armed = True; writes = 0
                elif op == 'release':
                    release.set()
                elif op == 'replied':
                    return self.reply(200, str(int(replied.is_set())).encode())
                elif op not in ('held', 'writes'):
                    return self.reply(404, b'')
                return self.reply(200, str(int(held.is_set()) if op == 'held' else writes).encode())
            stall = armed and self.command in ('POST', 'PUT') and self.path.startswith('/v1/blobs')
            if stall:
                armed = False
            if held.is_set() and self.command in ('PUT', 'POST', 'DELETE', 'PATCH'):
                writes += 1
        body = self.rfile.read(int(self.headers.get('Content-Length', 0)))
        conn = http.client.HTTPConnection(upstream.hostname, upstream.port, timeout=15)
        try:
            conn.request(self.command, self.path, body, dict(self.headers))
            response = conn.getresponse(); data = response.read()
            print(self.command, self.path.split('?')[0][:18], response.status, file=sys.stderr, flush=True)
            if stall and 200 <= response.status < 300:
                held.set()
                if not release.wait(30):
                    raise RuntimeError('app did not release reply')
            self.send_response_only(response.status)
            self.close_connection = True
            self.send_header('Connection', 'close')
            for k, v in response.getheaders():
                if k.lower() not in ('connection', 'transfer-encoding', 'content-length'):
                    self.send_header(k, v)
            self.send_header('Content-Length', str(len(data)) if self.command != 'HEAD' else response.getheader('Content-Length', '0'))
            self.end_headers()
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError):
            if not stall:
                raise
        finally:
            if stall and release.is_set():
                replied.set()
            conn.close()

    do_GET = do_POST = do_PUT = do_HEAD = do_DELETE = dispatch


server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Peer)
print('http://127.0.0.1:' + str(server.server_port), flush=True)
server.serve_forever()
