"""A JSON extension's number need not fit a local float to be ignored."""
import os
import socket
import subprocess


def first_check():
    with socket.socket() as listener:
        listener.bind(('127.0.0.1', 0))
        listener.listen(1)
        listener.settimeout(10)
        addr = listener.getsockname()
        p = subprocess.Popen([os.environ.get('SSYNC_CONF', 'target/release/ssync-conformance'),
                              '--url', f'http://{addr[0]}:{addr[1]}', '--token', 'x' * 40],
                             stdout=subprocess.PIPE, text=True)
        try:
            s, _ = listener.accept()
            with s, s.makefile('rb') as r:
                assert r.readline().startswith(b'GET /v1/health ')
                while r.readline() not in (b'\r\n', b''):
                    pass
                body = b'{"status":"ok","protocol":1,"head":1e400}'
                s.sendall(b'HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: '
                          + str(len(body)).encode() + b'\r\nConnection: close\r\n\r\n' + body)
            line = p.stdout.readline().strip()
            print(line)
            assert line == 'PASS health.no_auth.status_ok'
        finally:
            p.kill()
            p.wait(timeout=10)


if __name__ == '__main__':
    first_check()
