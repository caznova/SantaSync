#!/usr/bin/env python3
"""Native app + real DocumentsUI Forget replay. Run after export-r10.py, without reinstall/reset.
Only synthetic provider park/deny faults and validated app-PID deaths are injected. No debugger.
All snapshots, UI XML, provider inventories and raw W4 findings remain in --out.
"""
import argparse
import hashlib
import json
import re
import shlex
import subprocess as sp
import sys
import tarfile
import time
import uuid
import xml.etree.ElementTree as ET
from pathlib import Path

APP = 'io.acaz.ssync'
TEST = APP + '.test'
CONTROL = 'content://' + TEST + '.r10.control'
PASSWORD = 'R10-only-synthetic-vault-password'


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--serial', required=True)
    p.add_argument('--session', type=Path, required=True)
    p.add_argument('--out', type=Path, required=True)
    p.add_argument('--scanner', type=Path, required=True)
    p.add_argument('--resume-picker', action='store_true', help='Continue an unconfirmed real picker after a host UI timeout; no reset or reinstall')
    args = p.parse_args()
    out = args.out.resolve(); out.mkdir(parents=True, exist_ok=False)
    adb = ['adb', '-s', args.serial]
    session = dict(line.split('=', 1) for line in args.session.read_text().splitlines())
    assert session['SRV_SHA256'] == '31864ef7af54ed951597c3db43bc263e40bba9b9bc361caf97f486f8ca6b2f81'
    assert hashlib.sha256(args.scanner.read_bytes()).hexdigest() == '189cf9061fef9ed84510a18c365ca41bd2d5a5397d770d5c20daf285cd4d441a'

    def call(*cmd):
        return sp.check_output([*adb, *cmd], timeout=90).decode(errors='replace').strip()

    assert call('emu', 'avd', 'name').splitlines()[0].startswith('ssync-r10-')
    assert call('shell', 'getprop', 'ro.build.version.sdk') == '36'

    def until(label, check, seconds=45):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            value = check()
            if value: return value
            time.sleep(.3)
        raise AssertionError('Timeout: ' + label)

    def tree():
        # A transient accessibility-service restart is not a reason to reset app/provider state.
        for attempt in range(4):
            try:
                call('shell', 'uiautomator', 'dump', '/data/local/tmp/r12-ui.xml')
                return ET.fromstring(call('exec-out', 'cat', '/data/local/tmp/r12-ui.xml'))
            except (sp.CalledProcessError, ET.ParseError):
                if attempt == 3: raise
                time.sleep(1)

    def node(label):
        matches = [n for n in tree().iter('node') if n.get('enabled') == 'true'
                   and label in (n.get('text'), n.get('content-desc'))]
        # DocumentsUI exposes the covered current root as well as the open drawer. The
        # drawer/dialog is last in drawing order; tapping the background dismisses it.
        return matches[-1] if matches else None

    def tap(n):
        x1, y1, x2, y2 = map(int, re.findall(r'\d+', n.get('bounds')))
        call('shell', 'input', 'tap', str((x1+x2)//2), str((y1+y2)//2))
        time.sleep(.5)

    def click(label):
        # ElementTree nodes with no children are falsey.
        found = []
        def locate():
            n = node(label)
            if n is not None: found.append(n); return True
            return False
        until(label, locate)
        tap(found[0])

    def fill(label, value):
        n = next(n for n in tree().iter('node') if n.get('class') == 'android.widget.EditText'
                 and any(c.get('text') == label for c in n.iter('node')))
        tap(n); call('shell', 'input', 'text', value); call('shell', 'input', 'keyevent', '111')

    def control(method, arg='clear'):
        return call('shell', shlex.join(['content', 'call', '--uri', CONTROL, '--method', method, '--arg', arg]))

    def events():
        return call('exec-out', 'run-as', TEST, 'cat', 'files/r10-saf/events').splitlines()

    def snapshot(name):
        for suffix, cmd in [('private', ['run-as', APP, 'tar', '-cf', '-', '.']),
                            ('shared', ['tar', '-C', '/sdcard', '-cf', '-', '.']),
                            ('provider', ['run-as', TEST, 'tar', '-C', 'files/r10-saf', '-cf', '-', '.'])]:
            path = out / (name + '.' + suffix + '.tar')
            with path.open('wb') as f: sp.run([*adb, 'exec-out', *cmd], stdout=f, check=True, timeout=120)
            with tarfile.open(path) as archive:
                for m in archive.getmembers():
                    assert not Path(m.name).is_absolute() and '..' not in Path(m.name).parts and (m.isfile() or m.isdir())
                archive.extractall(out / (name + '.' + suffix))
        (out / (name + '.permissions')).write_text(call('shell', 'dumpsys', 'activity', 'permissions'))
        (out / (name + '.xml')).write_text(ET.tostring(tree(), encoding='unicode'))
        print(name, flush=True)

    def kill(name):
        pid = call('shell', 'pidof', APP)
        provider = call('shell', 'pidof', TEST + ':r10saf')
        assert pid.isdecimal() and provider.isdecimal() and pid != provider
        assert call('shell', 'ps', '-p', pid, '-o', 'NAME').splitlines()[-1] == APP
        call('shell', 'run-as', APP, 'kill', '-9', pid)
        until('app died', lambda: sp.run([*adb, 'shell', 'pidof', APP], capture_output=True).returncode != 0)
        assert call('shell', 'pidof', TEST + ':r10saf') == provider
        (out / (name + '.kill.txt')).write_text(f'SIGKILL validated app PID {pid}; provider {provider} survives\n')

    def start(): call('shell', 'am', 'start', '-n', APP + '/.MainActivity')

    def join():
        start(); click('Server address')
        fill('Server address', session['URL']); fill('Token', session['TOK'])
        click('Connect'); click('OK'); click('Password'); fill('Password', PASSWORD); click('Unlock')
        until('native browser', lambda: node('r10-large.bin') is not None)

    def begin(name):
        # Select both nodes via the shipping browser; a multi-selection uses OpenDocumentTree.
        if not (args.resume_picker and name == 'denial'):
            row = node('r10-large.bin'); assert row is not None
            x1,y1,x2,y2 = map(int,re.findall(r'\d+',row.get('bounds')))
            call('shell','input','swipe',str((x1+x2)//2),str((y1+y2)//2),str((x1+x2)//2),str((y1+y2)//2),'900')
            click('Select multiple'); click('r10-first.bin'); click('Export')
        # Choose the real provider root, never grant access from shell.
        click('Show roots'); click('R10 Second Tree')
        until('selected original provider root', lambda: node('Files from R10 Second Tree') is not None)
        snapshot(name + '-before')
        labels = [f.read_text() for f in (out/(name+'-before.provider/b')).glob('*/label')]
        label = next(x for x in ['r10-large.bin'] + [f'r10-large ({i}).bin' for i in range(1,100)] if x not in labels)
        event_start = len(events())
        control('park', label); control('deny', 'b')
        click('USE THIS FOLDER'); click('ALLOW')
        until('real provider write parked', lambda: any(e.startswith('park ') for e in events()[event_start:]))
        snapshot(name + '-live')
        click('Menu'); click('Storage')
        for _ in range(5):
            if node('Forget this device copy?') is not None: break
            call('shell','input','swipe','650','2100','650','600','200')
        click('Forget this device copy?'); click('OK')

    def pending(name):
        until('truthful pending state', lambda: node('Forget is not finished') is not None)
        snapshot(name)
        assert 'Connect to a server' not in (out/(name+'.xml')).read_text()
        private = out/(name+'.private')
        assert (private/'no_backup/forget-pending').is_file()
        assert list((private/'no_backup/export-staging').glob('*.exp'))
        assert (private/'files/vault/header').is_file()
        assert 'persisted=0x3' in (out/(name+'.permissions')).read_text()

    def inventory(name):
        base = out/(name+'.provider')
        return {str(f.relative_to(base)): hashlib.sha256(f.read_bytes()).hexdigest()
                for root in ('a','b') for f in (base/root).rglob('*') if f.is_file()}

    def verify(name):
        before, after = inventory(name+'-before'), inventory(name+'-done')
        live = out/(name+'-live.provider')
        old_events = (out/(name+'-before.provider/events')).read_text().splitlines()
        delta = (out/(name+'-done.provider/events')).read_text().splitlines()[len(old_events):]
        parked = [e.split(' ')[1] for e in delta if e.startswith('park ')]
        assert len(parked) == 1
        partial = parked[0]
        assert all(after[k] == v for k,v in before.items())
        assert 'delete '+partial in delta
        created = [e.split(' ',2)[1] for e in delta if e.startswith('create ')]
        # The first selected file may publish before Forget is confirmed; nothing after confirmation may publish.
        assert set(after)-set(before) <= {doc+'/'+field for doc in created if doc != partial for field in ('bytes','mime','label')}
        denied = (out/(name+'-denied.provider/events')).read_text().splitlines() if (out/(name+'-denied.provider/events')).exists() else (live/'events').read_text().splitlines()
        tail = (out/(name+'-done.provider/events')).read_text().splitlines()[len(denied):]
        assert not any(e.startswith(('create ', 'write ')) for e in tail), tail
        assert [e for e in delta if e.startswith('delete ')] == ['delete '+partial]
        private = out/(name+'-done.private')
        assert not (private/'no_backup/forget-pending').exists()
        assert not (private/'no_backup/export-staging').exists()
        assert not (private/'files/vault/header').exists()
        assert 'persisted=0x3' not in (out/(name+'-done.permissions')).read_text()
        return dict(partial=partial, unchangedProviderFiles=len(before), delta=delta, noNewPublicationsAfterForget=True)

    results = {}
    try:
        # Create an unowned sibling outside the app. It must remain byte/URI-identical throughout.
        sibling = 'b/'+str(uuid.uuid4())
        script = f'mkdir -p files/r10-saf/{sibling}; printf R12_UNOWNED_SIBLING > files/r10-saf/{sibling}/bytes; printf sibling.txt > files/r10-saf/{sibling}/label; printf text/plain > files/r10-saf/{sibling}/mime'
        call('shell', shlex.join(['run-as', TEST, 'sh', '-c', script]))
        (out/'sibling.json').write_text(json.dumps(dict(document=sibling, sha256=hashlib.sha256(b'R12_UNOWNED_SIBLING').hexdigest()))+'\n')
        if not args.resume_picker: join()
        begin('denial')
        control('park'); pending('denial-denied')
        for i in range(1,4):
            kill(f'denial-{i}'); start(); pending(f'denial-restart-{i}')
        control('deny'); click('Try again')
        until('Forget complete', lambda: node('Connect to a server') is not None)
        snapshot('denial-done'); results['denial'] = verify('denial')

        # Independent cold success: kill the approved reset while its actual SAF write is parked.
        join(); begin('cold')
        until('durable confirmed approval', lambda: sp.run([*adb, 'shell', 'run-as', APP, 'test', '-f', 'no_backup/forget-pending'], capture_output=True).returncode == 0)
        kill('cold-approved'); control('park'); control('deny'); start()
        until('cold cleanup completes', lambda: node('Connect to a server') is not None)
        snapshot('cold-done'); results['cold'] = verify('cold')
        (out/'verdict.json').write_text(json.dumps(results, indent=2)+'\n')
    finally:
        (out/'logcat.txt').write_text(call('logcat','-d','-v','threadtime'))
        needles = {PASSWORD, session['TOK'], 'r10-first.bin', 'r10-large.bin', 'R10_CLEAR_PAYLOAD_r10-first_f571690',
                   'R10_CLEAR_PAYLOAD_r10-large_f571690', 'content://io.acaz.ssync.test.r10'}
        for f in out.glob('*.provider/events'):
            needles.update(re.findall(r'[ab]/[a-f0-9-]{36}', f.read_text()))
        needlefile = out/'needles.txt'; needlefile.write_text('\n'.join(sorted(needles))+'\n')
        summary = []
        for path in sorted(out.iterdir()):
            if path.is_dir() and path.suffix in ('.private','.shared'):
                run = sp.run([sys.executable, str(args.scanner), str(path), '--needles-file', str(needlefile)], stdout=sp.PIPE, stderr=sp.STDOUT, text=True, timeout=900)
                (out/(path.name+'.scan.txt')).write_text(run.stdout)
                summary.append(dict(snapshot=path.name, rawExit=run.returncode))
        (out/'raw-scan-results.json').write_text(json.dumps(summary,indent=2)+'\n')


if __name__ == '__main__': main()
