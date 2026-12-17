"""Independent integrated client-transport qualification at server 3e29cc7 and client 5d55f895.

Archives exact unmodified server (3e29cc7) and client (5d55f895) sources into a
disposable /tmp directory (no active worktree edits), builds unmodified binaries
offline with pinned lockfiles, runs loopback-only experiments with disposable
credentials/certificates, and records text-only evidence logs.
"""
import argparse
import hashlib
import io
import json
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

SERVER_CODE = '3e29cc7a9108e350cc5dbaf12f37f6a8b5474d6d'
CLIENT_CODE = '5d55f8954a974dafedb2b94576cd06a2b835a2fb'
HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
DEFAULT_CLIENT_REPO = Path('/Users/acaz/projects/sSync-client')

LIMITS_TOML = """[limits]
requests_per_second = 10
request_burst = 10
global_requests_per_second = 100
global_request_burst = 100
auth_denials_per_second = 10
auth_denial_burst = 20
uploads_per_credential = 2
uploads_global = 4
"""


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open('rb') as f:
        for chunk in iter(lambda: f.read(65536), b''):
            h.update(chunk)
    return h.hexdigest()


def extract_archive(repo: Path, rev: str, paths: list[str], dest: Path):
    dest.mkdir(parents=True, exist_ok=True)
    blob = sp.check_output(['git', 'archive', rev, *paths], cwd=repo)
    with tarfile.open(fileobj=io.BytesIO(blob)) as archive:
        for member in archive:
            rel = Path(member.name)
            if rel.is_absolute() or '..' in rel.parts or not (member.isfile() or member.isdir()):
                raise ValueError(f'unexpected archive entry: {member.name}')
            archive.extract(member, dest)


def ready(child, pattern, record=None, timeout_s=15):
    with selectors.DefaultSelector() as selector:
        selector.register(child.stdout, selectors.EVENT_READ)
        deadline = time.monotonic() + timeout_s
        while selector.select(timeout=max(0, deadline - time.monotonic())):
            line = child.stdout.readline()
            if not line:
                break
            text = line.decode('utf-8', errors='replace')
            if record is not None:
                record.write(text)
            m = re.fullmatch(pattern, text.strip())
            if m:
                return m[1]
    raise RuntimeError(f'process did not report readiness matching {pattern}')


def stop(child):
    if child.poll() is None:
        child.terminate()
    try:
        return child.wait(timeout=5)
    except sp.TimeoutExpired:
        child.kill()
        return child.wait()


def build_corpus(root: Path, count: int = 48) -> dict[str, str]:
    """Deterministic multi-file corpus (small, medium, multi-MiB; ~8.5 MiB total)."""
    root.mkdir(parents=True, exist_ok=True)
    manifest = {}
    for i in range(count):
        subdir = root / f'dir_{i % 6}'
        subdir.mkdir(exist_ok=True)
        if i % 16 == 0:
            size = 1024 * 1024  # 1 MiB (3 files -> 3 MiB)
        elif i % 4 == 0:
            size = 256 * 1024   # 256 KiB (9 files -> 2.25 MiB)
        elif i % 2 == 0:
            size = 64 * 1024    # 64 KiB (12 files -> 768 KiB)
        else:
            size = 8 * 1024 + (i * 137)  # ~8-14 KiB (24 files -> ~270 KiB)
        path = subdir / f'file_{i:03d}.bin'
        # Fast deterministic PRNG stream
        seed = (i + 1) * 0x9E3779B97F4A7C15
        buf = bytearray(size)
        x = seed & 0xFFFFFFFFFFFFFFFF
        for off in range(0, size, 8):
            x = (x * 6364136223846793005 + 1442695040888963407) & 0xFFFFFFFFFFFFFFFF
            chunk = x.to_bytes(8, 'little')
            end = min(off + 8, size)
            buf[off:end] = chunk[: end - off]
        path.write_bytes(buf)
        rel = str(path.relative_to(root))
        manifest[rel] = hashlib.sha256(buf).hexdigest()
    return manifest


def verify_restored_tree(restored: Path, expected: dict[str, str]) -> tuple[int, int, list[str]]:
    actual = {}
    for p in sorted(restored.rglob('*')):
        if p.is_file():
            rel = str(p.relative_to(restored))
            actual[rel] = sha256_file(p)
    mismatches = []
    for rel, digest in sorted(expected.items()):
        if rel not in actual:
            mismatches.append(f'MISSING {rel}')
        elif actual[rel] != digest:
            mismatches.append(f'HASH_MISMATCH {rel}: expected={digest} actual={actual[rel]}')
    for rel in sorted(actual):
        if rel not in expected:
            mismatches.append(f'EXTRA {rel}')
    return len(actual), len(expected), mismatches


def start_server(server_bin: Path, data_dir: Path, token_file: Path, extra_args: list[str], env: dict):
    data_dir.mkdir(parents=True, exist_ok=True)
    cmd = [
        str(server_bin),
        '--listen', '127.0.0.1:0',
        '--data-dir', str(data_dir),
        '--tokens-file', str(token_file),
        '--ops-stats',
        *extra_args,
    ]
    proc = sp.Popen(cmd, env=env, stdout=sp.PIPE, stderr=sp.PIPE, bufsize=0)
    origin = ready(proc, r'listening on (127\.0\.0\.1:\d+)')
    return proc, origin


def start_proxy(mode: str, origin: str, work: Path, extra_args: list[str], env: dict, log_buf):
    cmd = ['node', str(HERE / 'proxy.mjs'), mode, f'http://{origin}', str(work), *extra_args]
    proc = sp.Popen(cmd, env=env, stdout=sp.PIPE, stderr=sp.STDOUT, bufsize=0)
    addr = ready(proc, r'READY (127\.0\.0\.1:\d+)', record=log_buf)
    return proc, addr


def stop_proxy(proc, log_buf):
    rc = stop(proc)
    rem = proc.stdout.read().decode('utf-8', errors='replace')
    if rem:
        log_buf.write(rem)
    proc.stdout.close()
    log_buf.write(f'proxy exit={rc}\n')
    return rc


def build_net_probe(work: Path, client_src: Path, target_dir: Path) -> Path:
    probe_dir = work / 'net_probe_crate'
    (probe_dir / 'src').mkdir(parents=True)
    shutil.copy2(HERE / 'net_probe.rs', probe_dir / 'src' / 'main.rs')
    cargo_toml = f"""[package]
name = "net_probe"
version = "0.1.0"
edition = "2024"

[dependencies]
ssync-net = {{ path = "{client_src / 'crates' / 'ssync-net'}" }}
blake3 = "1.8.7"
hex = "0.4.3"
"""
    (probe_dir / 'Cargo.toml').write_text(cargo_toml)
    shutil.copy2(client_src / 'Cargo.lock', probe_dir / 'Cargo.lock')
    build_env = {**os.environ, 'CARGO_TARGET_DIR': str(target_dir)}
    sp.run(
        ['nice', '-n', '15', 'cargo', 'build', '--offline', '-j4',
         '--manifest-path', str(probe_dir / 'Cargo.toml')],
        env=build_env,
        check=True,
    )
    return target_dir / 'debug' / 'net_probe'


def run_all(work: Path, out: Path, client_repo: Path, target_base: Path):
    server_src = work / 'server-src'
    client_src = work / 'client-src'
    extract_archive(ROOT, SERVER_CODE, ['Cargo.toml', 'Cargo.lock', 'crates'], server_src)
    extract_archive(client_repo, CLIENT_CODE, ['Cargo.toml', 'Cargo.lock', 'crates'], client_src)

    server_target = target_base / 'server-target'
    client_target = target_base / 'client-target'
    probe_target = target_base / 'probe-target'
    server_target.mkdir(parents=True, exist_ok=True)
    client_target.mkdir(parents=True, exist_ok=True)
    probe_target.mkdir(parents=True, exist_ok=True)

    sp.run(
        ['nice', '-n', '15', 'cargo', 'build', '--locked', '--offline', '-j4',
         '-p', 'ssync-server', '--bin', 'ssync-server'],
        cwd=server_src,
        env={**os.environ, 'CARGO_TARGET_DIR': str(server_target)},
        check=True,
    )
    sp.run(
        ['nice', '-n', '15', 'cargo', 'build', '--locked', '--offline', '-j4',
         '-p', 'ssync-cli', '--bin', 'ssync'],
        cwd=client_src,
        env={**os.environ, 'CARGO_TARGET_DIR': str(client_target)},
        check=True,
    )
    server_bin = server_target / 'debug' / 'ssync-server'
    cli_bin = client_target / 'debug' / 'ssync'
    probe_bin = build_net_probe(work, client_src, probe_target)

    # Disposable credentials & self-signed loopback cert
    sp.run(
        ['openssl', 'req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256',
         '-nodes', '-days', '1', '-subj', '/CN=loopback-client-transport',
         '-addext', 'subjectAltName=IP:127.0.0.1',
         '-keyout', str(work / 'key'), '-out', str(work / 'cert')],
        check=True, stdout=sp.DEVNULL, stderr=sp.DEVNULL,
    )
    token = secrets.token_urlsafe(36)
    token_file = work / 'token'
    token_file.write_text(token + '\n')
    password = secrets.token_urlsafe(24)
    limits_file = work / 'limits.toml'
    limits_file.write_text(LIMITS_TOML)

    base_env = {'PATH': os.environ['PATH'], 'TOKIO_WORKER_THREADS': '2'}
    cli_env = {**base_env, 'SSYNC_PASSWORD': password}

    # Record versions & hashes
    with (out / 'versions.txt').open('w') as f:
        f.write(f'server source {SERVER_CODE}\n')
        f.write(f'client source {CLIENT_CODE}\n')
        for cmd in (
            ['uname', '-smr'],
            ['rustc', '-Vv'],
            ['cargo', '-V'],
            ['node', '-p', 'JSON.stringify(process.versions)'],
            ['openssl', 'version'],
        ):
            f.write(sp.check_output(cmd, text=True))
        for label, path in (
            ('server Cargo.lock', server_src / 'Cargo.lock'),
            ('client Cargo.lock', client_src / 'Cargo.lock'),
            ('ssync-server', server_bin),
            ('ssync', cli_bin),
            ('net_probe', probe_bin),
            ('proxy.mjs', HERE / 'proxy.mjs'),
            ('net_probe.rs', HERE / 'net_probe.rs'),
            ('run.py', HERE / 'run.py'),
        ):
            f.write(f'{sha256_file(path)}  {label}\n')

    # =========================================================================
    # Experiment 1: Unmodified client vs disposable TLS 1.3 HTTP/2 proxy
    # =========================================================================
    with (out / 'tls_blocker.txt').open('w') as log:
        log.write('=== Experiment 1a/1b: Unmodified ssync CLI & public HttpRemote vs TLS 1.3 ALPN=h2 proxy ===\n')
        srv, origin = start_server(server_bin, work / 'exp1_data', token_file, [], base_env)
        try:
            proxy, paddr = start_proxy('tls-h2', origin, work, [], base_env, log)
            try:
                log.write('\n--- 1a: unmodified `ssync init --server https://<proxy>` ---\n')
                r1 = sp.run(
                    [str(cli_bin), '--state', str(work / 'exp1_state'),
                     'init', '--server', f'https://{paddr}', '--token-file', str(token_file)],
                    env=cli_env, stdout=sp.PIPE, stderr=sp.STDOUT, text=True, timeout=30,
                )
                log.write(f'ssync init exit={r1.returncode}\n')
                log.write(r1.stdout)

                log.write('\n--- 1b: unmodified public `ssync_net::HttpRemote::new("https://<proxy>", ...).health()` ---\n')
                r2 = sp.run(
                    [str(probe_bin), 'tls-blocker', f'https://{paddr}', str(token_file)],
                    env=base_env, stdout=sp.PIPE, stderr=sp.STDOUT, text=True, timeout=30,
                )
                log.write(f'net_probe tls-blocker exit={r2.returncode}\n')
                log.write(r2.stdout)
            finally:
                stop_proxy(proxy, log)
        finally:
            stop(srv)
            srv.stdout.close()
            srv.stderr.close()

        log.write('\n--- 1c: unmodified internal `ssync-net` TLS 1.3 ALPN=h2 unit test ---\n')
        r3 = sp.run(
            ['cargo', 'test', '--locked', '--offline', '-p', 'ssync-net', '--lib',
             'tls_alpn_h2_multiplexes_simultaneous_requests', '--', '--nocapture'],
            cwd=client_src,
            env={**os.environ, 'CARGO_TARGET_DIR': str(client_target)},
            stdout=sp.PIPE, stderr=sp.STDOUT, text=True, timeout=180,
        )
        log.write(f'cargo test tls_alpn_h2 exit={r3.returncode}\n')
        log.write(r3.stdout)
        assert r3.returncode == 0

    # =========================================================================
    # Experiment 2 & 3: Unmodified ssync CLI direct HTTP/1.1 control + pressure
    # =========================================================================
    corpus = work / 'corpus'
    manifest = build_corpus(corpus, count=48)
    total_corpus_bytes = sum((corpus / rel).stat().st_size for rel in manifest)
    corpus_digest = hashlib.sha256(
        '\n'.join(f'{k}:{v}' for k, v in sorted(manifest.items())).encode()
    ).hexdigest()

    with (out / 'cli_direct_http1.txt').open('w') as log:
        log.write(f'corpus files={len(manifest)} total_bytes={total_corpus_bytes} manifest_sha256={corpus_digest}\n')

        # 2a: Direct cleartext control
        log.write('\n=== Experiment 2a: Unmodified ssync CLI direct HTTP/1.1 control ===\n')
        srv, origin = start_server(server_bin, work / 'exp2a_data', token_file, [], base_env)
        try:
            state = work / 'exp2a_state'
            restore = work / 'exp2a_restore'
            for label, cmd in (
                ('init', [str(cli_bin), '--state', str(state), 'init', '--server', f'http://{origin}', '--token-file', str(token_file)]),
                ('import', [str(cli_bin), '--state', str(state), 'import', str(corpus), '--to', '/', '--jobs', '8', '--no-thumbs']),
                ('sync', [str(cli_bin), '--state', str(state), 'sync']),
                ('get', [str(cli_bin), '--state', str(state), 'get', '/', str(restore), '--jobs', '8']),
                ('verify', [str(cli_bin), '--state', str(state), 'verify', '--deep']),
                ('scrub', [str(cli_bin), '--state', str(state), 'scrub']),
                ('status', [str(cli_bin), '--state', str(state), 'status']),
            ):
                t0 = time.monotonic()
                res = sp.run(cmd, env=cli_env, stdout=sp.PIPE, stderr=sp.STDOUT, text=True, timeout=180)
                dt = int((time.monotonic() - t0) * 1000)
                # Redact recovery key line from init output if present
                filtered = '\n'.join(
                    '[recovery-key redacted]' if 'recovery key' in ln.lower() or re.fullmatch(r'[A-Z2-7-]{20,}', ln.strip()) else ln
                    for ln in res.stdout.splitlines()
                )
                log.write(f'[{label}] exit={res.returncode} elapsed_ms={dt}\n{filtered}\n')
                assert res.returncode == 0, f'{label} failed: {res.stdout}'
            got_n, exp_n, mismatches = verify_restored_tree(restore, manifest)
            log.write(f'roundtrip_verify files={got_n}/{exp_n} mismatches={len(mismatches)}\n')
            assert not mismatches, f'mismatches: {mismatches[:5]}'
        finally:
            stop(srv)
            srv.stdout.close()
            srv.stderr.close()

        # 2b: Same CLI flow through http1-observe proxy to prove HTTP/1.1 vs h2c on the wire
        log.write('\n=== Experiment 2b: Unmodified ssync CLI via http1-observe proxy (protocol verification) ===\n')
        srv, origin = start_server(server_bin, work / 'exp2b_data', token_file, [], base_env)
        try:
            proxy, paddr = start_proxy('http1-observe', origin, work, [], base_env, log)
            try:
                state = work / 'exp2b_state'
                restore = work / 'exp2b_restore'
                for label, cmd in (
                    ('init', [str(cli_bin), '--state', str(state), 'init', '--server', f'http://{paddr}', '--token-file', str(token_file)]),
                    ('import', [str(cli_bin), '--state', str(state), 'import', str(corpus), '--to', '/', '--jobs', '8', '--no-thumbs']),
                    ('sync', [str(cli_bin), '--state', str(state), 'sync']),
                    ('get', [str(cli_bin), '--state', str(state), 'get', '/', str(restore), '--jobs', '8']),
                ):
                    t0 = time.monotonic()
                    res = sp.run(cmd, env=cli_env, stdout=sp.PIPE, stderr=sp.STDOUT, text=True, timeout=180)
                    dt = int((time.monotonic() - t0) * 1000)
                    log.write(f'[{label}] exit={res.returncode} elapsed_ms={dt}\n')
                    assert res.returncode == 0, f'{label} failed: {res.stdout}'
                got_n, exp_n, mismatches = verify_restored_tree(restore, manifest)
                log.write(f'roundtrip_verify files={got_n}/{exp_n} mismatches={len(mismatches)}\n')
                assert not mismatches
            finally:
                stop_proxy(proxy, log)
        finally:
            stop(srv)
            srv.stdout.close()
            srv.stderr.close()

        # 3: Unmodified ssync CLI under server --enable-limits pressure
        log.write('\n=== Experiment 3: Unmodified ssync CLI import --jobs 8 under --enable-limits ===\n')
        log.write(LIMITS_TOML)
        srv, origin = start_server(
            server_bin, work / 'exp3_data', token_file,
            ['--enable-limits', '--ops-config-file', str(limits_file)], base_env,
        )
        try:
            state = work / 'exp3_state'
            r_init = sp.run(
                [str(cli_bin), '--state', str(state), 'init', '--server', f'http://{origin}', '--token-file', str(token_file)],
                env=cli_env, stdout=sp.PIPE, stderr=sp.STDOUT, text=True, timeout=30,
            )
            assert r_init.returncode == 0
            t0 = time.monotonic()
            r_imp = sp.run(
                [str(cli_bin), '--state', str(state), 'import', str(corpus), '--to', '/', '--jobs', '8', '--no-thumbs'],
                env=cli_env, stdout=sp.PIPE, stderr=sp.STDOUT, text=True, timeout=120,
            )
            dt = int((time.monotonic() - t0) * 1000)
            log.write(f'[import under limits] exit={r_imp.returncode} elapsed_ms={dt}\n')
            # Keep output concise
            lines = r_imp.stdout.splitlines()
            if len(lines) > 40:
                log.write('\n'.join(lines[:20] + [f'... ({len(lines) - 40} lines omitted) ...'] + lines[-20:]) + '\n')
            else:
                log.write(r_imp.stdout + '\n')
            # Query server /v1/stats after pressure to capture ops rejection counters
            time.sleep(1.1)
            import urllib.request
            req = urllib.request.Request(
                f'http://{origin}/v1/stats',
                headers={'Authorization': f'Bearer {token}'},
            )
            with urllib.request.urlopen(req, timeout=15) as resp:
                stats_body = resp.read().decode('utf-8', errors='replace').strip()
            log.write(f'server /v1/stats after cli pressure: {stats_body}\n')
        finally:
            stop(srv)
            srv.stdout.close()
            srv.stderr.close()

    # =========================================================================
    # Experiment 4a: Unmodified ssync-net phase3_real integration tests
    # =========================================================================
    with (out / 'h2c_phase3_real.txt').open('w') as log:
        r_p3 = sp.run(
            ['cargo', 'test', '--locked', '--offline', '-p', 'ssync-net',
             '--test', 'phase3_real', '--', '--ignored', '--nocapture'],
            cwd=client_src,
            env={**os.environ, 'CARGO_TARGET_DIR': str(client_target), 'SSYNC_SERVER_BIN': str(server_bin)},
            stdout=sp.PIPE, stderr=sp.STDOUT, text=True, timeout=180,
        )
        log.write(f'phase3_real exit={r_p3.returncode}\n')
        log.write(r_p3.stdout)
        assert r_p3.returncode == 0

    # =========================================================================
    # Experiment 4b: Public ssync-net h2c concurrent upload/download (direct vs proxy)
    # =========================================================================
    with (out / 'h2c_direct_vs_proxy.txt').open('w') as log:
        log.write('=== Experiment 4b-1: Direct h2c control (public ssync_net::HttpRemote::with_h2c(true)) ===\n')
        srv, origin = start_server(server_bin, work / 'exp4b1_data', token_file, [], base_env)
        try:
            r = sp.run(
                [str(probe_bin), 'h2c-concurrent', f'http://{origin}', str(token_file), '8', '64', '128'],
                env=base_env, stdout=sp.PIPE, stderr=sp.STDOUT, text=True, timeout=180,
            )
            log.write(f'exit={r.returncode}\n{r.stdout}')
            assert r.returncode == 0
        finally:
            stop(srv)
            srv.stdout.close()
            srv.stderr.close()

        log.write('\n=== Experiment 4b-2: Disposable h2c -> h2c proxy (both legs HTTP/2) ===\n')
        srv, origin = start_server(server_bin, work / 'exp4b2_data', token_file, [], base_env)
        try:
            proxy, paddr = start_proxy('h2c', origin, work, [], base_env, log)
            try:
                r = sp.run(
                    [str(probe_bin), 'h2c-concurrent', f'http://{paddr}', str(token_file), '8', '64', '128'],
                    env=base_env, stdout=sp.PIPE, stderr=sp.STDOUT, text=True, timeout=180,
                )
                log.write(f'exit={r.returncode}\n{r.stdout}')
                assert r.returncode == 0
            finally:
                stop_proxy(proxy, log)
        finally:
            stop(srv)
            srv.stdout.close()
            srv.stderr.close()

    # =========================================================================
    # Experiment 4c & 4d: RetryRemote fault injection & --enable-limits pressure
    # =========================================================================
    with (out / 'h2c_retry_pressure.txt').open('w') as log:
        log.write('=== Experiment 4c: RetryRemote (retries=3, initial=100ms, max=1s) via h2c proxy RST_STREAM ===\n')
        srv, origin = start_server(server_bin, work / 'exp4c_data', token_file, [], base_env)
        try:
            for case, n_resets, method in (
                ('put-recover', '2', 'PUT'),
                ('get-recover', '2', 'GET'),
                ('get-exhaust', '4', 'GET'),
            ):
                log.write(f'\n--- case={case} inject_resets={n_resets} method={method} ---\n')
                proxy, paddr = start_proxy(
                    'h2c', origin, work,
                    ['--inject-reset', n_resets, '--reset-prefix', '/v1/blobs/', '--reset-method', method],
                    base_env, log,
                )
                try:
                    r = sp.run(
                        [str(probe_bin), 'h2c-retry', f'http://{paddr}', str(token_file), case],
                        env=base_env, stdout=sp.PIPE, stderr=sp.STDOUT, text=True, timeout=60,
                    )
                    log.write(f'exit={r.returncode}\n{r.stdout}')
                    assert r.returncode == 0
                finally:
                    stop_proxy(proxy, log)
        finally:
            stop(srv)
            srv.stdout.close()
            srv.stderr.close()

        log.write('\n=== Experiment 4d: Pressure semantics under --enable-limits (direct h2c vs proxied h2c) ===\n')
        log.write(LIMITS_TOML)
        for label, use_proxy in (('direct-h2c', False), ('proxied-h2c', True)):
            log.write(f'\n--- pressure mode={label} ---\n')
            srv, origin = start_server(
                server_bin, work / f'exp4d_{label}_data', token_file,
                ['--enable-limits', '--ops-config-file', str(limits_file)], base_env,
            )
            try:
                if use_proxy:
                    proxy, paddr = start_proxy('h2c', origin, work, [], base_env, log)
                    target_url = f'http://{paddr}'
                else:
                    proxy = None
                    target_url = f'http://{origin}'
                try:
                    r = sp.run(
                        [str(probe_bin), 'h2c-pressure', target_url, str(token_file), '8', '4'],
                        env=base_env, stdout=sp.PIPE, stderr=sp.STDOUT, text=True, timeout=120,
                    )
                    log.write(f'exit={r.returncode}\n{r.stdout}')
                    assert r.returncode == 0
                finally:
                    if proxy is not None:
                        stop_proxy(proxy, log)
            finally:
                stop(srv)
                srv.stdout.close()
                srv.stderr.close()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('output', type=Path, help='Output directory for text evidence logs')
    parser.add_argument('--client-repo', type=Path, default=DEFAULT_CLIENT_REPO)
    parser.add_argument('--target-base', type=Path, default=ROOT / 'target' / 'ct-export')
    args = parser.parse_args()
    os.umask(0o077)
    args.output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='sqct.', dir='/tmp') as tmp:
        run_all(Path(tmp), args.output, args.client_repo, args.target_base)
    print(f'ALL EXPERIMENTS COMPLETED -> {args.output}')
