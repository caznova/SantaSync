"""Integrated TLS (ALPN h2 and http/1.1) qualification: client a5e0d5f5, server 3e29cc7.

Exports exact sources with `git archive` into a disposable /tmp directory, builds
  * the STOCK client `ssync` (unmodified a5e0d5f5, WebPKI roots only), and
  * the TEST-TRUST client `ssync` (a5e0d5f5 + test_trust_root.patch, built with the
    default-off `test-trust-root` feature; root store replaced, nothing else),
and the unmodified server 3e29cc7. Generates a disposable 3-tier PKI
(root -> intermediate -> leaf, SAN=IP:127.0.0.1), runs a loopback-only TLS
terminating proxy (proxy_tls.mjs) with an h2c prior-knowledge upstream, and drives
the real `ssync` CLI through it. Trust is injected only via the process
environment of the client child (SSYNC_TEST_TRUST_ROOT_PEM); no OS trust store,
no insecure flags, no production code path or default build is changed.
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
import threading
import time
import urllib.request

SERVER_CODE = '3e29cc7a9108e350cc5dbaf12f37f6a8b5474d6d'
CLIENT_CODE = 'a5e0d5f5ddfef7180088e91524a4f4473d27b8f3'
HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
PREV_COMMIT = '176b0fd5824d19004a4671050d1ccec45cf275f6'  # docs/evidence/client-transport
DEFAULT_CLIENT_REPO = Path('/Users/acaz/projects/sSync-client')
TRUST_ENV = 'SSYNC_TEST_TRUST_ROOT_PEM'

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

def sha256_file(p: Path) -> str:
    h = hashlib.sha256()
    with p.open('rb') as f:
        for c in iter(lambda: f.read(1 << 16), b''):
            h.update(c)
    return h.hexdigest()

def extract(repo: Path, rev: str, dest: Path):
    dest.mkdir(parents=True)
    blob = sp.check_output(['git', 'archive', rev, 'Cargo.toml', 'Cargo.lock', 'crates'], cwd=repo)
    with tarfile.open(fileobj=io.BytesIO(blob)) as a:
        for m in a:
            rel = Path(m.name)
            if rel.is_absolute() or '..' in rel.parts or not (m.isfile() or m.isdir()):
                raise ValueError(m.name)
            a.extract(m, dest)

def cargo(cwd, target, *args):
    sp.run(['nice', '-n', '15', 'cargo', 'build', '--locked', '--offline', '-j4', *args],
           cwd=cwd, env={**os.environ, 'CARGO_TARGET_DIR': str(target)}, check=True)

def ready(child, pattern, log=None, timeout_s=20):
    with selectors.DefaultSelector() as sel:
        sel.register(child.stdout, selectors.EVENT_READ)
        deadline = time.monotonic() + timeout_s
        while sel.select(timeout=max(0, deadline - time.monotonic())):
            line = child.stdout.readline()
            if not line:
                break
            text = line.decode('utf-8', 'replace')
            if log is not None:
                log.write(text)
            m = re.fullmatch(pattern, text.strip())
            if m:
                return m[1]
    raise RuntimeError(f'no readiness {pattern}')

def stop(child):
    if child.poll() is None:
        child.terminate()
    try:
        return child.wait(timeout=5)
    except sp.TimeoutExpired:
        child.kill()
        return child.wait()

# ---------------------------------------------------------------- disposable PKI
def openssl(*a):
    sp.run(['openssl', *a], check=True, stdout=sp.DEVNULL, stderr=sp.DEVNULL)

def make_pki(d: Path):
    """root A -> intermediate A -> leaf(127.0.0.1); root A -> int A -> leaf(127.0.0.2);
    unrelated root B. P-256, 1 day. Returns paths; private keys never leave /tmp."""
    d.mkdir()
    ext = d / 'ext.cnf'
    ext.write_text(
        '[ca]\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\n'
        'subjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid:always\n'
        '[int]\nbasicConstraints=critical,CA:TRUE,pathlen:0\nkeyUsage=critical,keyCertSign,cRLSign\n'
        'subjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid:always\n'
        '[leaf]\nbasicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\n'
        'extendedKeyUsage=serverAuth\nsubjectAltName=IP:127.0.0.1\n'
        'subjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid:always\n'
        '[leafwrong]\nbasicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\n'
        'extendedKeyUsage=serverAuth\nsubjectAltName=IP:127.0.0.2,DNS:wrong-host.invalid\n'
        'subjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid:always\n'
    )
    def key(n):
        openssl('genpkey', '-algorithm', 'EC', '-pkeyopt', 'ec_paramgen_curve:P-256', '-out', str(d / f'{n}.key'))
    def selfsigned(n, cn):
        key(n)
        openssl('req', '-x509', '-new', '-key', str(d / f'{n}.key'), '-subj', f'/CN={cn}', '-days', '1',
                '-sha256', '-config', str(ext), '-extensions', 'ca', '-out', str(d / f'{n}.pem'))
    def signed(n, cn, issuer, section):
        key(n)
        openssl('req', '-new', '-key', str(d / f'{n}.key'), '-subj', f'/CN={cn}', '-out', str(d / f'{n}.csr'))
        openssl('x509', '-req', '-in', str(d / f'{n}.csr'), '-CA', str(d / f'{issuer}.pem'),
                '-CAkey', str(d / f'{issuer}.key'), '-CAcreateserial', '-days', '1', '-sha256',
                '-extfile', str(ext), '-extensions', section, '-out', str(d / f'{n}.pem'))
    # minimal config for self-signed root (req needs a [req] section)
    ext.write_text('[req]\ndistinguished_name=dn\n[dn]\n' + ext.read_text())
    selfsigned('rootA', 'sSync disposable qual root A')
    selfsigned('rootB', 'sSync disposable qual root B (untrusted control)')
    signed('intA', 'sSync disposable qual intermediate A', 'rootA', 'int')
    signed('leaf', 'loopback qual leaf', 'intA', 'leaf')
    signed('leafwrong', 'loopback wrong-host leaf', 'intA', 'leafwrong')
    (d / 'chain.pem').write_bytes((d / 'leaf.pem').read_bytes() + (d / 'intA.pem').read_bytes())
    (d / 'chain_wronghost.pem').write_bytes((d / 'leafwrong.pem').read_bytes() + (d / 'intA.pem').read_bytes())
    (d / 'garbage.pem').write_text('-----BEGIN NOT A CERT-----\nAAAA\n-----END NOT A CERT-----\n')
    # Independent sanity: OpenSSL itself must accept the full chain for 127.0.0.1 and reject the others.
    checks = {}
    def verify(label, args):
        r = sp.run(['openssl', 'verify', *args], capture_output=True, text=True)
        checks[label] = 'OK' if r.returncode == 0 else 'REJECTED'
    verify('chain_rootA_ip127.0.0.1', ['-CAfile', str(d / 'rootA.pem'), '-untrusted', str(d / 'intA.pem'), '-verify_ip', '127.0.0.1', str(d / 'leaf.pem')])
    verify('leaf_only_no_intermediate', ['-CAfile', str(d / 'rootA.pem'), '-verify_ip', '127.0.0.1', str(d / 'leaf.pem')])
    verify('chain_rootB', ['-CAfile', str(d / 'rootB.pem'), '-untrusted', str(d / 'intA.pem'), '-verify_ip', '127.0.0.1', str(d / 'leaf.pem')])
    verify('wronghost_leaf_ip127.0.0.1', ['-CAfile', str(d / 'rootA.pem'), '-untrusted', str(d / 'intA.pem'), '-verify_ip', '127.0.0.1', str(d / 'leafwrong.pem')])
    desc = {}
    for n in ('rootA', 'intA', 'leaf', 'leafwrong', 'rootB'):
        out = sp.check_output(['openssl', 'x509', '-in', str(d / f'{n}.pem'), '-noout', '-subject', '-issuer', '-ext',
                               'basicConstraints,subjectAltName,extendedKeyUsage'], text=True)
        desc[n] = ' | '.join(l.strip() for l in out.splitlines() if l.strip())
    return checks, desc

# ---------------------------------------------------------------- corpus
def build_corpus(root: Path, count: int, salt: int) -> dict:
    root.mkdir(parents=True)
    man = {}
    for i in range(count):
        sub = root / f'dir_{i % 6}'
        sub.mkdir(exist_ok=True)
        size = 1 << 20 if i % 16 == 0 else 256 << 10 if i % 4 == 0 else 64 << 10 if i % 2 == 0 else 8192 + i * 137
        x = ((i + 1 + salt * 1000) * 0x9E3779B97F4A7C15) & 0xFFFFFFFFFFFFFFFF
        buf = bytearray(size)
        for off in range(0, size, 8):
            x = (x * 6364136223846793005 + 1442695040888963407) & 0xFFFFFFFFFFFFFFFF
            c = x.to_bytes(8, 'little')
            e = min(off + 8, size)
            buf[off:e] = c[:e - off]
        p = sub / f'file_{salt}_{i:03d}.bin'
        p.write_bytes(buf)
        man[str(p.relative_to(root))] = hashlib.sha256(buf).hexdigest()
    return man

def verify_tree(restored: Path, expected: dict):
    actual = {str(p.relative_to(restored)): sha256_file(p) for p in sorted(restored.rglob('*')) if p.is_file()}
    bad = [k for k in expected if actual.get(k) != expected[k]] + [k for k in actual if k not in expected]
    return len(actual), sum(Path(restored / k).stat().st_size for k in actual), bad

def manifest_digest(m):
    return hashlib.sha256('\n'.join(f'{k}:{v}' for k, v in sorted(m.items())).encode()).hexdigest()

# ---------------------------------------------------------------- run
class Ctx:
    pass

def redact(text, c):
    text = text.replace(str(c.work), '<tmp>').replace(c.token, '<token>').replace(c.password, '<password>')
    return re.sub(r'[A-Za-z0-9]{4,}(-[A-Za-z0-9]{4,}){3,}', '<recovery-key-redacted>', text)

def start_server(c, name, extra=()):
    p = sp.Popen([str(c.server_bin), '--listen', '127.0.0.1:0', '--data-dir', str(c.work / name),
                  '--tokens-file', str(c.token_file), '--ops-stats', *extra],
                 env=c.base_env, stdout=sp.PIPE, stderr=sp.STDOUT, bufsize=0)
    return p, ready(p, r'listening on (127\.0\.0\.1:\d+)')

def stop_server(p):
    stop(p)
    p.stdout.close()

def start_proxy(c, mode, origin, chain, log):
    p = sp.Popen(['node', str(HERE / 'proxy_tls.mjs'), mode, f'http://{origin}', str(chain), str(c.pki / 'leaf.key'
                  if 'wronghost' not in chain.name else c.pki / 'leafwrong.key')],
                 env=c.base_env, stdout=sp.PIPE, stderr=sp.STDOUT, bufsize=0)
    addr = ready(p, r'READY (127\.0\.0\.1:\d+)', log)
    return p, addr

def stop_proxy(p, log):
    stop(p)
    rest = p.stdout.read().decode('utf-8', 'replace')
    p.stdout.close()
    summary = None
    for line in rest.splitlines():
        if line.startswith('SUMMARY '):
            summary = json.loads(line[8:])
        log.write(line + '\n')
    return summary

def cli(c, binary, state, args, trust, log, label, timeout=300):
    env = dict(c.cli_env)
    if trust is not None:
        env[TRUST_ENV] = str(trust)
    t0 = time.monotonic()
    r = sp.run([str(binary), '--state', str(state), *args], env=env, stdout=sp.PIPE, stderr=sp.STDOUT,
               text=True, timeout=timeout)
    ms = int((time.monotonic() - t0) * 1000)
    trust_desc = 'unset' if trust is None else f'{TRUST_ENV}=<tmp>/pki/{Path(trust).name}'
    out = redact(r.stdout, c).strip()
    lines = out.splitlines()
    if len(lines) > 12:
        out = '\n'.join(lines[:6] + [f'... ({len(lines) - 12} lines omitted) ...'] + lines[-6:])
    log.write(f'[{label}] bin={binary.parent.parent.name} trust={trust_desc} exit={r.returncode} elapsed_ms={ms}\n')
    if out:
        log.write('  ' + out.replace('\n', '\n  ') + '\n')
    return r.returncode, r.stdout

def server_stats(c, origin):
    req = urllib.request.Request(f'http://{origin}/v1/stats', headers={'Authorization': f'Bearer {c.token}'})
    with urllib.request.urlopen(req, timeout=15) as r:
        s = json.loads(r.read())
    keep = {k: s.get(k) for k in ('blob_count', 'blob_bytes', 'log_head')}
    keep['ops'] = s.get('ops')
    return keep

def controls(c, log, results):
    """Negative controls against the TLS-h2 proxy: each must fail at the TLS handshake (0 requests)."""
    root_a = c.pki / 'rootA.pem'
    cases = [
        # label, binary, trust file, chain served, url host, expect: 'accept' | 'tls-reject' | 'no-dial'
        ('stock-webpki gate (unmodified a5e0d5f5, full valid private chain)', c.stock_bin, None, 'chain.pem', '127.0.0.1', 'tls-reject'),
        ('stock-webpki gate, stock binary ignores SSYNC_TEST_TRUST_ROOT_PEM=rootA', c.stock_bin, root_a, 'chain.pem', '127.0.0.1', 'tls-reject'),
        ('test-trust build, env unset (stays on WebPKI)', c.feat_bin, None, 'chain.pem', '127.0.0.1', 'tls-reject'),
        ('wrong-root (trust=rootB)', c.feat_bin, c.pki / 'rootB.pem', 'chain.pem', '127.0.0.1', 'tls-reject'),
        ('wrong-host (leaf SAN=IP:127.0.0.2,DNS:wrong-host.invalid; dial 127.0.0.1)', c.feat_bin, root_a, 'chain_wronghost.pem', '127.0.0.1', 'tls-reject'),
        ('wrong-host (valid leaf IP:127.0.0.1; dial name "localhost")', c.feat_bin, root_a, 'chain.pem', 'localhost', 'tls-reject'),
        ('incomplete chain (leaf only, intermediate withheld)', c.feat_bin, root_a, 'leaf.pem', '127.0.0.1', 'tls-reject'),
        ('trust=intermediate only (not a self-signed root; rustls accepts any trust anchor)', c.feat_bin, c.pki / 'intA.pem', 'chain.pem', '127.0.0.1', 'accept'),
        ('trust file not a certificate (fails closed before dialing)', c.feat_bin, c.pki / 'garbage.pem', 'chain.pem', '127.0.0.1', 'no-dial'),
        ('positive control: trust=rootA, leaf+intermediate served, dial 127.0.0.1', c.feat_bin, root_a, 'chain.pem', '127.0.0.1', 'accept'),
    ]
    for i, (label, binary, trust, chain, host, expect) in enumerate(cases):
        # Fresh server per control so an accepted `init` cannot affect the next case.
        srv, origin = start_server(c, f'ctl_data_{i}')
        try:
            log.write(f'\n--- control {i + 1}: {label} ---\n')
            proxy, paddr = start_proxy(c, 'tls-h2', origin, c.pki / chain, log)
            try:
                port = paddr.split(':')[1]
                rc, _ = cli(c, binary, c.work / f'ctl_state_{i}',
                            ['init', '--server', f'https://{host}:{port}', '--token-file', str(c.token_file)],
                            trust, log, 'ssync init', timeout=60)
            finally:
                s = stop_proxy(proxy, log)
            nothing = s['upstream_streams'] == 0 and s['tls_handshakes_ok'] == 0 \
                and s['downstream_sessions'] == 0 and s['downstream_requests'] == 0
            if expect == 'accept':
                ok = rc == 0 and s['downstream_requests'] > 0 and s['tls_client_errors'] == 0 \
                    and s['downstream_alpn'] == {'h2': s['tls_handshakes_ok']}
            elif expect == 'tls-reject':
                ok = rc != 0 and nothing and s['tls_client_errors'] >= 1
            else:
                ok = rc != 0 and nothing and s['tls_client_errors'] == 0
            line = (f'CONTROL {"PASS" if ok else "FAIL"} expect={expect} exit={rc} '
                    f'tls_handshakes_ok={s["tls_handshakes_ok"]} tls_client_errors={s["tls_client_errors"]} '
                    f'tls_error_codes={json.dumps(s["tls_error_codes"], sort_keys=True)} '
                    f'requests={s["downstream_requests"]} upstream_streams={s["upstream_streams"]}')
            log.write(line + '\n')
            results.append((f'control: {label}', ok, line))
            assert ok, line
        finally:
            stop_server(srv)

def workload(c, mode, log, results):
    """Two devices through the TLS proxy: A imports corpus1; B joins; then CONCURRENTLY
    A imports corpus2 while B restores corpus1 (--jobs 8 each). B then restores corpus2."""
    trust = c.pki / 'rootA.pem'
    srv, origin = start_server(c, f'wl_{mode}_data')
    try:
        proxy, paddr = start_proxy(c, mode, origin, c.pki / 'chain.pem', log)
        url = f'https://{paddr}'
        A, B = c.work / f'wl_{mode}_A', c.work / f'wl_{mode}_B'
        r1, r2 = c.work / f'wl_{mode}_r1', c.work / f'wl_{mode}_r2'
        try:
            def run(state, args, label):
                rc, out = cli(c, c.feat_bin, state, args, trust, log, label)
                assert rc == 0, f'{label}: {redact(out, c)[-800:]}'
            run(A, ['init', '--server', url, '--token-file', str(c.token_file), '--device-name', 'devA'], 'A init')
            run(A, ['import', str(c.corpus1), '--to', '/c1', '--jobs', '8', '--no-thumbs'], 'A import c1 --jobs 8')
            run(B, ['join', '--server', url, '--token-file', str(c.token_file), '--device-name', 'devB'], 'B join')
            run(B, ['sync'], 'B sync')
            # Concurrent upload (A) and download (B) through the same proxy.
            errs = []
            def bg():
                try:
                    run(A, ['import', str(c.corpus2), '--to', '/c2', '--jobs', '8', '--no-thumbs'], 'A import c2 --jobs 8 (concurrent)')
                except BaseException as e:  # noqa: BLE001
                    errs.append(e)
            t0 = time.monotonic()
            th = threading.Thread(target=bg)
            th.start()
            run(B, ['get', '/c1', str(r1), '--jobs', '8'], 'B get c1 --jobs 8 (concurrent)')
            th.join()
            log.write(f'concurrent_window_ms={int((time.monotonic() - t0) * 1000)}\n')
            assert not errs, errs
            run(B, ['sync'], 'B sync')
            run(B, ['get', '/c2', str(r2), '--jobs', '8'], 'B get c2 --jobs 8')
            run(B, ['verify', '--deep'], 'B verify --deep')
            run(A, ['scrub'], 'A scrub')
            run(A, ['status'], 'A status')
        finally:
            s = stop_proxy(proxy, log)
        stats = server_stats(c, origin)
    finally:
        stop_server(srv)
    n1, b1, bad1 = verify_tree(r1, c.man1)
    n2, b2, bad2 = verify_tree(r2, c.man2)
    want_alpn = 'h2' if mode == 'tls-h2' else 'http/1.1'
    ok = (not bad1 and not bad2 and n1 == len(c.man1) and n2 == len(c.man2)
          and set(s['downstream_alpn']) == {want_alpn} and s['tls_client_errors'] == 0
          and s['transport_errors'] == 0 and s['upstream_streams'] == s['downstream_requests'] == s['replies']
          and s['max_inflight_requests'] > 1 and set(s['downstream_tls_versions']) == {'TLSv1.3'})
    line = (f'WORKLOAD {mode} {"PASS" if ok else "FAIL"}: c1 {n1}/{len(c.man1)} files {b1} B mismatches={len(bad1)}; '
            f'c2 {n2}/{len(c.man2)} files {b2} B mismatches={len(bad2)}; alpn={s["downstream_alpn"]} '
            f'tls={s["downstream_tls_versions"]} handshakes={s["tls_handshakes_ok"]} downstream_sessions={s["downstream_sessions"]} '
            f'max_conc_conns={s["max_concurrent_downstream_connections"]} requests={s["downstream_requests"]} '
            f'upstream_streams={s["upstream_streams"]} replies={s["replies"]} max_inflight={s["max_inflight_requests"]} '
            f'upstream={s["upstream_protocol"]!r} upstream_sessions={s["upstream_sessions"]} '
            f'methods={json.dumps(s["methods"], sort_keys=True)} statuses={json.dumps(s["statuses"], sort_keys=True)} '
            f'req_bytes={s["request_bytes"]} resp_bytes={s["response_bytes"]} transport_errors={s["transport_errors"]}')
    log.write(f'SUMMARY_JSON {json.dumps(s, sort_keys=True)}\nserver_stats {json.dumps(stats, sort_keys=True)}\n{line}\n')
    results.append((f'workload {mode}', ok, line))
    assert ok, line

def pressure(c, mode, log, results):
    """--enable-limits through the TLS proxy: real CLI import, then net_probe (public HttpRemote,
    same patched ssync-net) burst classifying 429s and checking UploadAdmission + recovery."""
    trust = c.pki / 'rootA.pem'
    srv, origin = start_server(c, f'pr_{mode}_data', ['--enable-limits', '--ops-config-file', str(c.limits)])
    try:
        proxy, paddr = start_proxy(c, mode, origin, c.pki / 'chain.pem', log)
        url = f'https://{paddr}'
        try:
            rc, _ = cli(c, c.feat_bin, c.work / f'pr_{mode}_A',
                        ['init', '--server', url, '--token-file', str(c.token_file)], trust, log, 'init')
            assert rc == 0
            rc_imp, out = cli(c, c.feat_bin, c.work / f'pr_{mode}_A',
                              ['import', str(c.corpus1), '--to', '/', '--jobs', '8', '--no-thumbs'], trust, log,
                              'import --jobs 8 under limits')
            time.sleep(1.2)
            env = {**c.base_env, TRUST_ENV: str(trust)}
            r = sp.run([str(c.probe_bin), 'h2c-pressure', url, str(c.token_file), '8', '4'], env=env,
                       stdout=sp.PIPE, stderr=sp.STDOUT, text=True, timeout=120)
            log.write(f'[net_probe pressure jobs=8 x 4 x 64KiB via {url.split(":")[0]}://<proxy>] exit={r.returncode}\n')
            log.write('  ' + redact(r.stdout, c).strip().replace('\n', '\n  ') + '\n')
        finally:
            s = stop_proxy(proxy, log)
        time.sleep(1.2)
        stats = server_stats(c, origin)
    finally:
        stop_server(srv)
    m = re.search(r'h2c_pressure_result=PASS .*?rate_limited=(\d+) upload_busy=(\d+) other_err=(\d+) '
                  r'admission_floor_nonzero_hits=(\d+).*?post_recovery=(\w+)', r.stdout)
    st429 = s['statuses'].get('429', 0)
    rate_limited_cli = 'rate limited' in out
    ok = (r.returncode == 0 and m is not None and int(m[1]) + int(m[2]) > 0
          and m[5] in ('Created', 'Exists') and st429 > 0 and s['tls_client_errors'] == 0
          and set(s['downstream_alpn']) == {'h2' if mode == 'tls-h2' else 'http/1.1'})
    line = (f'PRESSURE {mode} {"PASS" if ok else "FAIL"}: cli_import_exit={rc_imp} cli_rate_limited_msg={rate_limited_cli} '
            f'probe={m[0] if m else "NO-MATCH"} proxy_statuses={json.dumps(s["statuses"], sort_keys=True)} '
            f'alpn={s["downstream_alpn"]} transport_errors={s["transport_errors"]} upstream_goaways={s["upstream_goaways"]} '
            f'server_ops={json.dumps(stats["ops"], sort_keys=True)}')
    log.write(f'SUMMARY_JSON {json.dumps(s, sort_keys=True)}\n{line}\n')
    results.append((f'429 pressure {mode}', ok, line))
    assert ok, line

def run_all(c):
    w = c.work
    extract(ROOT, SERVER_CODE, w / 'server-src')
    extract(c.client_repo, CLIENT_CODE, w / 'client-stock')
    extract(c.client_repo, CLIENT_CODE, w / 'client-test')
    sp.run(['patch', '-p1', '--forward', '--quiet', '-i', str(HERE / 'test_trust_root.patch')],
           cwd=w / 'client-test', check=True)
    t = c.target
    cargo(w / 'server-src', t / 'server', '-p', 'ssync-server', '--bin', 'ssync-server')
    cargo(w / 'client-stock', t / 'stock', '-p', 'ssync-cli', '--bin', 'ssync')
    cargo(w / 'client-test', t / 'feat', '-p', 'ssync-cli', '--bin', 'ssync', '--features', 'test-trust-root')
    # External probe linking the patched public ssync-net (feature on), same source as 176b0fd.
    probe = w / 'probe'
    (probe / 'src').mkdir(parents=True)
    (probe / 'src' / 'main.rs').write_bytes(sp.check_output(
        ['git', 'show', f'{PREV_COMMIT}:docs/evidence/client-transport/net_probe.rs'], cwd=ROOT))
    (probe / 'Cargo.toml').write_text(
        '[package]\nname = "net_probe"\nversion = "0.1.0"\nedition = "2024"\n\n[dependencies]\n'
        f'ssync-net = {{ path = "{w / "client-test" / "crates" / "ssync-net"}", features = ["test-trust-root"] }}\n'
        'blake3 = "1.8.7"\nhex = "0.4.3"\n')
    shutil.copy2(w / 'client-test' / 'Cargo.lock', probe / 'Cargo.lock')
    sp.run(['nice', '-n', '15', 'cargo', 'build', '--offline', '-j4', '--manifest-path', str(probe / 'Cargo.toml')],
           env={**os.environ, 'CARGO_TARGET_DIR': str(t / 'probe')}, check=True)
    c.server_bin = t / 'server' / 'debug' / 'ssync-server'
    c.stock_bin = t / 'stock' / 'debug' / 'ssync'
    c.feat_bin = t / 'feat' / 'debug' / 'ssync'
    c.probe_bin = t / 'probe' / 'debug' / 'net_probe'

    c.pki = w / 'pki'
    checks, desc = make_pki(c.pki)
    c.token = secrets.token_urlsafe(36)
    c.token_file = w / 'token'
    c.token_file.write_text(c.token + '\n')
    c.password = secrets.token_urlsafe(24)
    c.limits = w / 'limits.toml'
    c.limits.write_text(LIMITS_TOML)
    c.base_env = {'PATH': os.environ['PATH'], 'TOKIO_WORKER_THREADS': '2'}
    c.cli_env = {**c.base_env, 'SSYNC_PASSWORD': c.password, 'HOME': str(w / 'home')}
    (w / 'home').mkdir()
    c.corpus1, c.corpus2 = w / 'corpus1', w / 'corpus2'
    c.man1 = build_corpus(c.corpus1, 48, 1)
    c.man2 = build_corpus(c.corpus2, 48, 2)

    out = c.out
    with (out / 'versions.txt').open('w') as f:
        f.write(f'server source {SERVER_CODE} (unmodified git archive)\nclient source {CLIENT_CODE} (git archive)\n')
        f.write(f'stock client: unmodified; test-trust client: + test_trust_root.patch, --features test-trust-root\n')
        for cmd in (['uname', '-smr'], ['rustc', '-V'], ['cargo', '-V'], ['node', '-v'], ['openssl', 'version']):
            f.write(sp.check_output(cmd, text=True))
        for label, p in (('server Cargo.lock', w / 'server-src' / 'Cargo.lock'),
                         ('client Cargo.lock', w / 'client-stock' / 'Cargo.lock'),
                         ('client ssync-net/src/http.rs (stock)', w / 'client-stock' / 'crates/ssync-net/src/http.rs'),
                         ('client ssync-net/src/http.rs (test-trust)', w / 'client-test' / 'crates/ssync-net/src/http.rs'),
                         ('ssync-server', c.server_bin), ('ssync (stock)', c.stock_bin),
                         ('ssync (test-trust)', c.feat_bin), ('net_probe (test-trust ssync-net)', c.probe_bin),
                         ('test_trust_root.patch', HERE / 'test_trust_root.patch'),
                         ('proxy_tls.mjs', HERE / 'proxy_tls.mjs'), ('run.py', HERE / 'run.py'),
                         ('net_probe.rs (git show 176b0fd, unmodified)', probe / 'src' / 'main.rs')):
            f.write(f'{sha256_file(p)}  {label}\n')
        f.write(f'corpus1 files={len(c.man1)} bytes={sum((c.corpus1 / k).stat().st_size for k in c.man1)} '
                f'manifest_sha256={manifest_digest(c.man1)}\n')
        f.write(f'corpus2 files={len(c.man2)} bytes={sum((c.corpus2 / k).stat().st_size for k in c.man2)} '
                f'manifest_sha256={manifest_digest(c.man2)}\n')
        f.write('disposable PKI (P-256, 1 day; keys never leave the temp dir):\n')
        for k, v in desc.items():
            f.write(f'  {k}: {v}\n')
        f.write('openssl verify cross-check: ' + json.dumps(checks, sort_keys=True) + '\n')
    assert checks == {'chain_rootA_ip127.0.0.1': 'OK', 'leaf_only_no_intermediate': 'REJECTED',
                      'chain_rootB': 'REJECTED', 'wronghost_leaf_ip127.0.0.1': 'REJECTED'}, checks

    results = []
    try:
        with (out / 'tls_controls.txt').open('w') as log:
            log.write('=== Trust/identity controls via TLS 1.3 ALPN=h2 proxy (h2c upstream), real `ssync init` ===\n')
            controls(c, log, results)
        with (out / 'tls_workloads.txt').open('w') as log:
            for mode in ('tls-h2', 'tls-h1'):
                log.write(f'\n=== Workload {mode}: two devices, concurrent upload+download, byte checks ===\n')
                workload(c, mode, log, results)
        with (out / 'tls_429_pressure.txt').open('w') as log:
            log.write(LIMITS_TOML)
            for mode in ('tls-h2', 'tls-h1'):
                log.write(f'\n=== 429 pressure {mode} ===\n')
                pressure(c, mode, log, results)
    finally:
        with (out / 'results.txt').open('w') as f:
            for name, ok, line in results:
                f.write(f'{"PASS" if ok else "FAIL"}  {name}\n    {line}\n')

if __name__ == '__main__':
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument('output', type=Path)
    ap.add_argument('--client-repo', type=Path, default=DEFAULT_CLIENT_REPO)
    ap.add_argument('--target-base', type=Path, default=ROOT / 'target' / 'tlsq')
    a = ap.parse_args()
    os.umask(0o077)
    a.output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='sqtls.', dir='/tmp') as tmp:
        c = Ctx()
        c.work, c.out, c.client_repo, c.target = Path(tmp), a.output, a.client_repo, a.target_base
        run_all(c)
    print(f'ALL TLS EXPERIMENTS COMPLETED -> {a.output}')
