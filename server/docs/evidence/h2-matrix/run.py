"""Build unmodified pinned 3e29cc7 ssync-server and run native HTTP/2 matrix suite
over disposable loopback in both direct h2c and proxied TLS 1.3 ALPN h2 -> h2c modes."""
import argparse
import hashlib
import io
import os
from pathlib import Path
import re
import secrets
import selectors
import shutil
import subprocess as sp
import tarfile
import tempfile
import time

CODE = '3e29cc7a9108e350cc5dbaf12f37f6a8b5474d6d'
HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]


def ready(child, pattern, record=None):
    with selectors.DefaultSelector() as selector:
        selector.register(child.stdout, selectors.EVENT_READ)
        deadline = time.monotonic() + 10
        while selector.select(timeout=max(0, deadline - time.monotonic())):
            line = child.stdout.readline()
            if not line:
                break
            match = re.fullmatch(pattern, line.decode().strip())
            if match:
                return match[1]
            if record:
                record.write(line)
    raise RuntimeError('fixture did not report readiness')


def stop(child):
    if child.poll() is None:
        child.terminate()
    try:
        return child.wait(timeout=5)
    except sp.TimeoutExpired:
        child.kill()
        return child.wait()


def run(work, out):
    source = work / 'source'
    source.mkdir()
    tree = sp.check_output(['git', 'archive', CODE, 'Cargo.toml', 'Cargo.lock', 'crates'], cwd=ROOT)
    with tarfile.open(fileobj=io.BytesIO(tree)) as archive:
        for member in archive:
            dest = Path(member.name)
            if dest.is_absolute() or '..' in dest.parts or not (member.isfile() or member.isdir()):
                raise ValueError('unexpected entry in pinned source archive')
            archive.extract(member, source)

    build_env = {**os.environ, 'CARGO_TARGET_DIR': str(ROOT / 'target' / 'h2-matrix-fixture')}
    fixture_env = {'PATH': os.environ['PATH'], 'TOKIO_WORKER_THREADS': '2'}
    server_bin = Path(build_env['CARGO_TARGET_DIR']) / 'debug' / 'ssync-server'
    sp.run(
        ['nice', '-n', '15', 'cargo', 'build', '--locked', '--offline', '-j2',
         '-p', 'ssync-server', '--bin', 'ssync-server'],
        cwd=source, env=build_env, check=True,
    )

    sp.run(
        ['openssl', 'req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256',
         '-nodes', '-days', '1', '-subj', '/CN=loopback-h2-matrix',
         '-addext', 'subjectAltName=IP:127.0.0.1',
         '-keyout', str(work / 'key'), '-out', str(work / 'cert')],
        check=True, stdout=sp.DEVNULL, stderr=sp.DEVNULL,
    )
    token_file = work / 'token'
    token_file.write_text(secrets.token_urlsafe(36) + '\n')

    with (out / 'versions.txt').open('w') as log:
        log.write(f'server source {CODE}\n')
        for cmd in (
            ['uname', '-smr'],
            ['rustc', '-Vv'],
            ['cargo', '-V'],
            ['node', '-p', 'JSON.stringify(process.versions)'],
            ['openssl', 'version'],
        ):
            log.write(sp.check_output(cmd, text=True))
        for path in (
            source / 'Cargo.lock',
            server_bin,
            HERE / 'suite.mjs',
            HERE / 'proxy.mjs',
            HERE / 'run.py',
        ):
            log.write(f'{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n')

    # Mode 1: Direct cleartext HTTP/2 prior knowledge (h2c)
    server_h2c = sp.Popen(
        [server_bin, '--listen', '127.0.0.1:0', '--data-dir', work / 'data-h2c',
         '--tokens-file', token_file],
        env=fixture_env, stdout=sp.PIPE, stderr=sp.DEVNULL, bufsize=0,
    )
    try:
        origin_h2c = ready(server_h2c, r'listening on (127\.0\.0\.1:\d+)')
        with (out / 'h2c.txt').open('wb') as log:
            res_h2c = sp.run(
                ['node', HERE / 'suite.mjs', '--mode', 'h2c',
                 '--url', f'http://{origin_h2c}', '--token-file', token_file],
                env=fixture_env, stdout=log, stderr=sp.STDOUT, timeout=120,
            )
            log.write(f'h2c suite exit={res_h2c.returncode}\n'.encode())
    finally:
        stop(server_h2c)
        server_h2c.stdout.close()

    # Mode 2: Proxied TLS 1.3 ALPN h2 -> h2c
    with (out / 'protocols.txt').open('wb') as wire:
        server_tls = sp.Popen(
            [server_bin, '--listen', '127.0.0.1:0', '--data-dir', work / 'data-tls',
             '--tokens-file', token_file],
            env=fixture_env, stdout=sp.PIPE, stderr=sp.DEVNULL, bufsize=0,
        )
        try:
            origin_tls = ready(server_tls, r'listening on (127\.0\.0\.1:\d+)')
            proxy = sp.Popen(
                ['node', HERE / 'proxy.mjs', f'http://{origin_tls}', work / 'cert', work / 'key'],
                env=fixture_env, stdout=sp.PIPE, stderr=wire, bufsize=0,
            )
            try:
                proxy_addr = ready(proxy, r'READY (127\.0\.0\.1:\d+)', wire)
                wire.flush()
                with (out / 'tls_h2.txt').open('wb') as log:
                    res_tls = sp.run(
                        ['node', HERE / 'suite.mjs', '--mode', 'tls-h2',
                         '--url', f'https://{proxy_addr}', '--token-file', token_file,
                         '--ca', work / 'cert'],
                        env=fixture_env, stdout=log, stderr=sp.STDOUT, timeout=120,
                    )
                    log.write(f'tls-h2 suite exit={res_tls.returncode}\n'.encode())
            finally:
                proxy_rc = stop(proxy)
                shutil.copyfileobj(proxy.stdout, wire)
                proxy.stdout.close()
                wire.write(f'proxy exit={proxy_rc}\n'.encode())
        finally:
            stop(server_tls)
            server_tls.stdout.close()

    return int(res_h2c.returncode != 0 or res_tls.returncode != 0 or proxy_rc != 0)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('output', type=Path, help='Output directory for evidence logs')
    args = parser.parse_args()
    os.umask(0o077)
    args.output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='sqh2m.', dir='/tmp') as tmp:
        raise SystemExit(run(Path(tmp), args.output))
