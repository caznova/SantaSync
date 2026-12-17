"""Loopback-only integration fixture. Delay the first N requests matching a path."""
import http.client
import http.server
import pathlib
import sys
import threading
import time
import urllib.parse

upstream = urllib.parse.urlparse(sys.argv[1])
assert upstream.hostname in ('127.0.0.1', 'localhost')
root = pathlib.Path(sys.argv[2])
lock = threading.Lock()
entered = 0


class Relay(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def log_message(self, *args):
        pass

    def dispatch(self):
        global entered
        marker = None
        mode = '503'
        with lock:
            if (root / 'arm').exists():
                count, path, *options = (root / 'arm').read_text().split()
                mode = options[0] if options else '503'
                assert mode in ('503', 'drop_reply')
                matches = path in self.path if mode == '503' else self.path == path and self.command == 'POST'
                if matches and entered < int(count):
                    entered += 1
                    marker = root / str(entered)
        if marker and mode == '503':
            marker.touch()
            deadline = time.monotonic() + 12
            while not (root / 'release').exists():
                if time.monotonic() > deadline:
                    (root / 'timeout').touch()
                    break
                time.sleep(.005)
            self.send_error(503)
            return
        body = self.rfile.read(int(self.headers.get('Content-Length', '0')))
        conn = http.client.HTTPConnection(upstream.hostname, upstream.port, timeout=15)
        try:
            conn.request(self.command, self.path, body, dict(self.headers))
            reply = conn.getresponse()
            data = reply.read()
            if marker and mode == 'drop_reply':
                assert 200 <= reply.status < 300
                marker.touch()
                self.send_error(503)
                return
            self.send_response_only(reply.status)
            self.send_header('Connection', 'close')
            self.close_connection = True
            for k, v in reply.getheaders():
                if k.lower() not in ('connection', 'transfer-encoding', 'content-length'):
                    self.send_header(k, v)
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        finally:
            conn.close()

    do_GET = do_POST = do_PUT = do_HEAD = dispatch


server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Relay)
(root / 'port').write_text(str(server.server_port))
server.serve_forever()
