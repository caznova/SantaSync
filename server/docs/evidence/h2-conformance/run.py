"""Rebuild exact server source, patch only a scratch driver, and run one fresh vault."""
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
    build_env = {**os.environ, 'CARGO_TARGET_DIR': str(ROOT / 'target' / 'h2-fixture')}
    fixture_env = {'PATH': os.environ['PATH'], 'TOKIO_WORKER_THREADS': '2'}
    target = Path(build_env['CARGO_TARGET_DIR']) / 'debug'
    server_bin = target / 'ssync-server'
    suite_bin = target / 'ssync-conformance'
    for package in ('ssync-server', 'ssync-conformance'):
        if package == 'ssync-conformance':
            sp.run(['git', 'apply', str(HERE / 'driver.patch')], cwd=source, check=True)
        sp.run(['nice', '-n', '15', 'cargo', 'build', '--locked', '--offline', '-j2',
                '-p', package, '--bin', package], cwd=source, env=build_env, check=True)
    sp.run(['openssl', 'req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256',
            '-nodes', '-days', '1', '-subj', '/CN=loopback-fixture',
            '-addext', 'subjectAltName=IP:127.0.0.1', '-keyout', str(work / 'key'),
            '-out', str(work / 'cert')], check=True, stdout=sp.DEVNULL, stderr=sp.DEVNULL)
    token = secrets.token_urlsafe(36)
    (work / 'token').write_text(token + '\n')
    with (out / 'versions.txt').open('w') as log:
        log.write(f'server source {CODE}\n')
        for cmd in (['uname', '-smr'], ['rustc', '-Vv'], ['cargo', '-V'],
                    ['node', '-p', 'JSON.stringify(process.versions)'], ['openssl', 'version']):
            log.write(sp.check_output(cmd, text=True))
        for path in (source / 'Cargo.lock', server_bin, suite_bin, HERE / 'driver.patch', HERE / 'adapter.mjs'):
            log.write(f'{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n')
    with (out / 'protocols.txt').open('wb') as wire:
        server = sp.Popen([server_bin, '--listen', '127.0.0.1:0', '--data-dir', work / 'data',
                           '--tokens-file', work / 'token'], env=fixture_env, stdout=sp.PIPE,
                          stderr=sp.DEVNULL, bufsize=0)
        try:
            origin = ready(server, r'listening on (127\.0\.0\.1:\d+)')
            wire.flush()
            adapter = sp.Popen(['node', HERE / 'adapter.mjs', f'http://{origin}', work],
                               env=fixture_env, stdout=sp.PIPE, stderr=wire, bufsize=0)
            try:
                address = ready(adapter, r'READY (127\.0\.0\.1:\d+)', wire)
                wire.flush()
                with (out / 'suite.txt').open('wb') as log:
                    # The stock CLI shape takes the disposable bearer in argv. Do not log argv.
                    suite = sp.run([suite_bin, '--url', f'http://{address}', '--token', token, '--fresh'],
                                   env=fixture_env, stdout=log, stderr=sp.STDOUT, timeout=180)
                    log.write(f'fixture suite exit={suite.returncode}\n'.encode())
            finally:
                adapter_rc = stop(adapter)
                shutil.copyfileobj(adapter.stdout, wire)
                adapter.stdout.close()
                wire.write(f'fixture adapter exit={adapter_rc}\n'.encode())
        finally:
            stop(server)
            server.stdout.close()
    return int(suite.returncode != 0 or adapter_rc != 0)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('output', type=Path, help='New directory for evidence logs')
    args = parser.parse_args()
    os.umask(0o077)
    args.output.mkdir()
    with tempfile.TemporaryDirectory(prefix='sqh2.', dir='/tmp') as tmp:
        raise SystemExit(run(Path(tmp), args.output))
