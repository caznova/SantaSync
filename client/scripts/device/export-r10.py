#!/usr/bin/env python3
"""Export-only replay; use a fresh R10 API-36 AVD and a fresh pinned loopback fixture."""
import argparse
import hashlib
import os
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import time
from urllib.parse import quote

APP = 'io.acaz.ssync'
TEST = APP + '.test'
CONTROL = 'content://' + TEST + '.r10.control'
SERVER_SHA = '31864ef7af54ed951597c3db43bc263e40bba9b9bc361caf97f486f8ca6b2f81'
SCANNER_SHA = '189cf9061fef9ed84510a18c365ca41bd2d5a5397d770d5c20daf285cd4d441a'
TESTS = ['provision', 'failAndRevoke', 'relinkRestore', 'repairCorruption', 'repairMissing',
         'killWhileStreaming', 'recoverKilledExport', 'lockAndForgetWhileStreaming']
CUTS = ['provision', 'killBeforePublicationReceipt', 'retryUnpublishedReadbackTwice',
        'killBeforePublicationReceiptThenRevoke', 'relinkUnpublishedReadback',
        'killBeforeUriReceipt', 'retryUnknownCreationTwice',
        'forgetStuckOnUnresolvedCreation', 'abandonUnresolvedCreationForForget',
        'restartAfterAbandonedForget']
KILL = {
    'killWhileStreaming': ('kill-live', 'park', False),
    'killBeforePublicationReceipt': ('kill-readback', 'park-readback', False),
    'killBeforePublicationReceiptThenRevoke': ('kill-readback-revoke', 'park-readback', True),
    'killBeforeUriReceipt': ('kill-create', 'park-create', False),
}


def sha(path):
    digest = hashlib.sha256()
    with path.open('rb') as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b''):
            digest.update(block)
    return digest.hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('app', 'test', 'server', 'session', 'scanner', 'out'):
        parser.add_argument('--' + name, type=Path, required=True)
    parser.add_argument('--serial', required=True)
    parser.add_argument('--adb', default='adb')
    parser.add_argument('--cuts-only', action='store_true', help='Replay the receipt cuts on a separate disposable vault')
    parser.add_argument('--server-sha256', default=SERVER_SHA, help='Expected hash for an alternate local fixture server')
    parser.add_argument('--scanner-sha256', default=SCANNER_SHA, help='Expected hash for an alternate local scanner')
    resume = parser.add_mutually_exclusive_group()
    resume.add_argument('--resume-provisioned', type=Path, help='Resume after a verified provision transcript; do not reinstall')
    resume.add_argument('--resume-killed', type=Path, help='Resume the owned-PID interruption in a prior run directory')
    args = parser.parse_args()
    assert sha(args.server) == args.server_sha256 and sha(args.scanner) == args.scanner_sha256
    assert not (args.cuts_only and args.resume_killed), '--resume-killed resumes the streaming cut only'
    session = dict(line.split('=', 1) for line in args.session.read_text().splitlines())
    assert session['SRV_SHA256'] == args.server_sha256 and session['MODE'] in ('strict', 'ext')
    port = int(session['PORT'])
    assert session['URL'] == f'http://127.0.0.1:{port}'
    token = session['TOK']
    assert re.fullmatch('[a-f0-9]{64}', token)
    assert re.fullmatch(r'emulator-\d+', args.serial)
    os.umask(0o077)
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    (out / 'tools.sha256').write_text(f'{args.server_sha256}  server\n{args.scanner_sha256}  scanner\n')
    adb = [args.adb, '-s', args.serial]
    password = 'R10-only-synthetic-vault-password'
    needles = {'r10-first.bin', 'r10-large.bin', 'r10-first (', 'r10-large (',
               'R10_CLEAR_PAYLOAD_r10-first_f571690', 'R10_CLEAR_PAYLOAD_r10-large_f571690',
               'content://io.acaz.ssync.test.r10', 'r10-synthetic-device', 'unrelated R10 collision', password, token}

    def capture(*cmd, timeout=60):
        return subprocess.check_output([*adb, *cmd], timeout=timeout).decode(errors='replace').strip()

    def file(path, *cmd):
        with path.open('wb') as stream:
            subprocess.run([*adb, *cmd], stdout=stream, check=True, timeout=120)

    def control(method, arg):
        assert re.fullmatch(r'[a-z-]+', arg)
        result = capture('shell', 'content', 'call', '--uri', CONTROL, '--method', method, '--arg', arg)
        assert result.startswith('Result: Bundle'), result

    def record_tree(name, *cmd):
        path = out / (name + '.tar')
        file(path, 'exec-out', *cmd)
        with tarfile.open(path) as archive:
            for member in archive.getmembers():
                relative = Path(member.name)
                assert not relative.is_absolute() and '..' not in relative.parts, member.name
                assert member.isdir() or member.isfile(), member.name
            archive.extractall(out / name)

    def snapshot(phase, live_pid=None):
        if live_pid:
            file(out / (phase + '.meminfo'), 'shell', 'dumpsys', 'meminfo', live_pid)
        file(out / (phase + '.permissions'), 'shell', 'dumpsys', 'activity', 'permissions')
        record_tree(phase + '.private', 'run-as', APP, 'tar', '-cf', '-', '.')
        record_tree(phase + '.shared', 'tar', '-C', '/sdcard', '-cf', '-', '.')
        record_tree(phase + '.provider', 'run-as', TEST, 'tar', '-C', 'files/r10-saf', '-cf', '-', '.')
        events = out / (phase + '.provider') / 'events'
        if events.is_file():
            for doc in re.findall(r'[ab]/[a-f0-9-]{36}', events.read_text()):
                needles.add(doc)
                needles.add(quote(doc, safe=''))

    def scan():
        (out / 'needles.txt').write_text('\n'.join(sorted(needles)) + '\n')
        positive = out / 'positive'
        positive.mkdir()
        (positive / 'canary').write_bytes('R10_CLEAR_PAYLOAD_r10-first_f571690'.encode('utf-16-be'))
        summary = []
        snapshots = sorted(p for p in out.iterdir() if p.is_dir() and p.suffix in ('.private', '.shared'))
        for path in [positive, *snapshots]:
            run = subprocess.run([sys.executable, args.scanner, path, '--needles-file', out / 'needles.txt'],
                                 stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=900)
            (out / (path.name + '.scan.txt')).write_text(run.stdout)
            summary.append(f'{path.name}: exit={run.returncode} {run.stdout.strip().splitlines()[-1]}')
            print(summary[-1], flush=True)
            if path == positive:
                idx = sorted(needles).index('R10_CLEAR_PAYLOAD_r10-first_f571690')
                assert run.returncode == 1 and f'canary contains needle #{idx} (utf-16-be)' in run.stdout
        (out / 'scan-summary.txt').write_text('\n'.join(summary) + '\n')

    name = capture('emu', 'avd', 'name').splitlines()[0]
    assert name.startswith('ssync-r10-'), f'Refusing non-disposable AVD: {name}'
    assert capture('shell', 'getprop', 'ro.build.version.sdk') == '36'
    file(out / 'device-build.txt', 'shell', 'getprop')
    if args.resume_provisioned or args.resume_killed:
        prior = (args.resume_provisioned or (args.resume_killed / 'provision.instrument.txt')).read_text()
        assert 'OK (1 test)' in prior and 'r10Phase=provisioned' in prior
        needles.update(re.findall(r'r10Node=([a-f0-9]{32})', prior))
        (out / 'prior-provision.instrument.txt').write_text(prior)
    else:
        assert f'package:{APP}' not in capture('shell', 'pm', 'list', 'packages', APP).splitlines(), 'AVD already has app state'
    hashes = []
    for apk, package, label in [(args.app, APP, 'app'), (args.test, TEST, 'test')]:
        expected = sha(apk)
        if not (args.resume_provisioned or args.resume_killed):
            install = capture('install', str(apk), timeout=120)
            assert install.splitlines()[-1:] == ['Success'], install
        remote = capture('shell', 'pm', 'path', package).removeprefix('package:')
        assert remote.endswith('/base.apk') and '\n' not in remote
        installed = out / f'{label}.installed.apk'
        file(installed, 'exec-out', 'cat', remote)
        actual = sha(installed)
        hashes.extend([f'{expected}  {label}.built.apk', f'{actual}  {installed.name}'])
        (out / 'apks.sha256').write_text('\n'.join(hashes) + '\n')
        assert expected == actual, (label, expected, actual)
    # Only the notification prompt is bypassed. SAF permissions still come from DocumentsUI.
    capture('shell', 'pm', 'grant', APP, 'android.permission.POST_NOTIFICATIONS')
    capture('reverse', f'tcp:{port}', f'tcp:{port}')
    capture('shell', 'input', 'keyevent', '82')
    def stopped(pid):
        assert pid.isdecimal()
        ps = subprocess.run([*adb, 'shell', 'ps', '-p', pid, '-o', 'STAT,NAME'],
                            text=True, capture_output=True, timeout=10)
        assert ps.returncode in (0, 1) and ps.stdout.startswith('STAT'), ps.stderr
        state = ps.stdout.strip()
        # A zombie has exited but zygote has not reaped it. There is no live writer.
        assert len(state.splitlines()) <= 1 or state.splitlines()[-1].split()[0].startswith('Z'), state
        assert subprocess.run([*adb, 'shell', 'pidof', APP], capture_output=True).returncode != 0
        return state

    job = ''
    try:
        tests = CUTS if args.cuts_only else TESTS
        if args.resume_provisioned:
            tests = tests[1:]
        if args.resume_killed:
            transcript = (args.resume_killed / 'killWhileStreaming.instrument.txt').read_text()
            assert 'r10Phase=kill-live' in transcript and 'OK (1 test)' not in transcript
            pid, = re.findall(r'^INSTRUMENTATION_STATUS: r10Pid=(\d+)$', transcript, re.M)
            job, = re.findall(r'^INSTRUMENTATION_STATUS: r10Job=(exp-[a-f0-9-]+)$', transcript, re.M)
            (out / 'prior-kill.instrument.txt').write_text(transcript)
            (out / 'prior-kill-process.txt').write_text(stopped(pid) + '\n')
            needles.update((args.resume_killed / 'needles.txt').read_text().splitlines())
            snapshot('killed')
            control('park', 'clear')
            tests = TESTS[TESTS.index('recoverKilledExport'):]
        for test in tests:
            print(test, flush=True)
            control('ack', 'clear')
            cmd = [*adb, 'shell', 'am', 'instrument', '-w', '-r', '-e', 'class',
                   f'{APP}.ExportR10DeviceTest#{test}', '-e', 'url', session['URL'],
                   '-e', 'token', token, '-e', 'password', password]
            if job:
                cmd += ['-e', 'job', job]
            cmd += [TEST + '/androidx.test.runner.AndroidJUnitRunner']
            log = out / f'{test}.instrument.txt'
            with log.open('wb') as stream:
                run = subprocess.Popen(cmd, stdout=stream, stderr=subprocess.STDOUT)
                handled = set()
                killed = False
                deadline = time.monotonic() + 300
                while run.poll() is None:
                    assert time.monotonic() < deadline, f'Instrumentation timeout: {test}'
                    for status in log.read_text(errors='replace').split('INSTRUMENTATION_STATUS_CODE: 2\n')[:-1]:
                        values = dict(re.findall(r'^INSTRUMENTATION_STATUS: (r10\w+)=(.*)$', status, re.M))
                        if 'r10Node' in values:
                            needles.add(values['r10Node'])
                        if 'r10Phase' not in values or values['r10Phase'] in handled:
                            continue
                        phase, pid = values['r10Phase'], values['r10Pid']
                        assert re.fullmatch(r'[a-z-]+', phase) and pid.isdecimal()
                        assert capture('shell', 'pidof', APP) == pid
                        handled.add(phase)
                        if values.get('r10Job'):
                            needles.add(values['r10Job'])
                            if phase == 'revoked':
                                job = values['r10Job']
                        for value in values.values():
                            needles.update(re.findall(r'content://[^\s,}=\]]+', value))
                        print(f'  {phase} pid={pid}', flush=True)
                        snapshot(phase, pid)
                        if test in KILL:
                            expected_phase, fault, revoke = KILL[test]
                            assert phase == expected_phase and values['r10Job'].startswith('exp-')
                            job = values['r10Job']
                            provider_before = capture('shell', 'pidof', TEST + ':r10saf')
                            assert provider_before.isdecimal() and provider_before != pid
                            capture('shell', 'run-as', APP, 'kill', '-9', pid)
                            stop_deadline = time.monotonic() + 10
                            while subprocess.run([*adb, 'shell', 'pidof', APP], capture_output=True).returncode == 0:
                                assert time.monotonic() < stop_deadline, 'App PID did not stop'
                                time.sleep(0.1)
                            state = stopped(pid)
                            provider_after = capture('shell', 'pidof', TEST + ':r10saf')
                            assert provider_before == provider_after
                            killed_phase = 'killed' if phase == 'kill-live' else phase + '-stopped'
                            kill_log = out / ('kill.txt' if phase == 'kill-live' else phase + '.txt')
                            kill_log.write_text(f'SIGKILL {pid}; provider pid before/after {provider_after}; job {job}\n{state}\n')
                            snapshot(killed_phase)
                            control(fault, 'clear')
                            if revoke:
                                control('revoke', 'b')
                                snapshot(phase + '-revoked')
                            try:
                                run.wait(timeout=15)
                            except subprocess.TimeoutExpired:
                                # AMS/adb can keep the instrumentation pipe open after its target exits.
                                run.terminate()
                                run.wait(timeout=10)
                                with kill_log.open('a') as log_stream:
                                    log_stream.write('Terminated only the host adb client after target exit.\n')
                            killed = True
                            break
                        control('ack', phase)
                    time.sleep(0.1)
            transcript = log.read_text(errors='replace')
            if test in KILL:
                assert killed and 'OK (1 test)' not in transcript, log
            else:
                if run.returncode != 0 or 'OK (1 test)' not in transcript:
                    snapshot('failed-' + test)
                    raise AssertionError(log)
    finally:
        file(out / 'logcat.txt', 'logcat', '-d', '-v', 'threadtime')
        scan()


if __name__ == '__main__':
    main()
