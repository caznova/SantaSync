"""Run from the pinned worktree root after the locked debug build."""
import os
from pathlib import Path
import re
import secrets
import subprocess as sp
import tempfile

out = Path(__file__).resolve().parent
os.umask(0o077)
with tempfile.TemporaryDirectory(prefix='ssync-transport-') as tmp:
    d = Path(tmp)
    token = secrets.token_urlsafe(36)
    (d / 'token').write_text(token + '\n')
    sp.run(['openssl', 'req', '-x509', '-newkey',
            'ec', '-pkeyopt', 'ec_paramgen_curve:P-256', '-nodes', '-days', '1',
            '-subj', '/CN=loopback-fixture', '-addext', 'subjectAltName=IP:127.0.0.1',
            '-keyout', d/'key', '-out', d/'cert'], check=True)
    with sp.Popen(['target/debug/ssync-server', '--listen', '127.0.0.1:0',
                   '--data-dir', d/'data', '--tokens-file', d/'token'], stdout=sp.PIPE,
                  text=True, env={'PATH':os.environ['PATH'], 'TOKIO_WORKER_THREADS':'2'}) as server:
        try:
            line = server.stdout.readline().strip()
            origin = 'http://' + re.fullmatch(r'listening on (127\.0\.0\.1:\d+)', line)[1]
            with (out/'transport.txt').open('w') as log:
                sp.run(['node', out/'probe.mjs', origin, d], check=True, timeout=15, stdout=log)
            with (out/'conformance.txt').open('w') as log:
                # This CLI accepts its token only via argv; never print that argv.
                rc = sp.run(['target/debug/ssync-conformance', '--url', origin, '--token', token,
                             '--fresh'], stdout=log, stderr=sp.STDOUT, timeout=180).returncode
            assert rc == 0, f'conformance exit {rc}'
        finally:
            server.terminate()
            try:
                server.wait(timeout=5)
            except sp.TimeoutExpired:
                server.kill()
