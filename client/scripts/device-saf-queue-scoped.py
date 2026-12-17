#!/usr/bin/env python3
"""Scoped SAF upload-queue instrumentation. NOT the SSYNC_DEVICE_UPLOADS_ONLY=1 gate.

Use only when scripts/device-test.sh cannot run because the supplied w4-scan.py is
absent. It drives the same named instrumentation cases, in the same order and with the
same wire, kill-barrier, grant and logcat checks as Run.phase3_uploads in
scripts/device/run.py, against the same isolated AVD and disposable authenticated peer.

Every W4 step is omitted and recorded as NOT RUN: the scanner positive control and the
saf-killed, saf-locked, saf-forgotten and admission-cleanup storage scans, together with
the MediaProvider adjudication that depends on them. Nothing stands in for the scanner.
A pass here does not close the gate.

usage: device-saf-queue-scoped.py OUT_DIR     (OUT_DIR is read by the controller too)
env:   SSYNC_SCOPED_CONTROLLER  directory holding the controller modules (run.py ...)
       plus everything scripts/device/run.py needs in isolated mode.
"""
import contextlib
import hashlib
import json
import os
import re
import subprocess as sp
import sys
import tempfile
import time
from pathlib import Path

if len(sys.argv) != 2:
    raise SystemExit(__doc__)
sys.path.insert(0, os.environ['SSYNC_SCOPED_CONTROLLER'])
import fixture  # noqa: E402
import run as controller  # noqa: E402
import scan  # noqa: E402

OUT = controller.OUT
PKG = controller.PKG
W4_NOT_RUN = ['scan-positive-control', 'scan saf-killed', 'scan saf-locked', 'scan saf-forgotten',
              'scan admission-cleanup', 'MediaProvider store adjudication (all four checkpoints)']
# In SafQueueDeviceTest but never launched by the controller at this revision.
UNLISTED = 'consecutiveWifiAndWindowEdits'


class ScopedRun(controller.Run):
    def scan_positive_control(self):
        print('W4 positive control: NOT RUN (scanner absent)', flush=True)

    def locked_session_check(self):
        # The controller reads these two files out of its W4 pull. Take only them, into
        # the private temporary directory, so the Lock assertion itself is not dropped.
        d, root = self.d, self.tmp/'locked-pull'
        (root/'private/no_backup').mkdir(parents=True); (root/'private/shared_prefs').mkdir()
        home = f'/data/data/{PKG}'
        d.call('pull', f'{home}/no_backup/session-locked', root/'private/no_backup/session-locked')
        if d.call('shell', f'test -f {home}/shared_prefs/session.xml && echo present', check=False) == 'present':
            d.call('pull', f'{home}/shared_prefs/session.xml', root/'private/shared_prefs/session.xml')
        scan.require_locked_session(root)

    def unlisted(self, name, seconds=1500):
        d = self.d; log = OUT/f'unlisted-{name}.txt'; start = time.monotonic()
        cmd = [*d.adb, 'shell', 'am', 'instrument', '-w', '-r', '-e', 'class', f'{PKG}.SafQueueDeviceTest#{name}']
        for key, val in self.args.items(): cmd += ['-e', key, controller.shlex.quote(val)]
        cmd += [PKG+'.test/androidx.test.runner.AndroidJUnitRunner']
        passed = False
        try:
            with log.open('w') as f, controller.instrumentation(d, cmd, f) as p:
                p.wait(timeout=seconds)
            passed = p.returncode == 0 and 'OK (1 test)' in log.read_text()
        finally:
            row = dict(test='unlisted-'+name, passed=passed, seconds=round(time.monotonic()-start, 2))
            (OUT/f'unlisted-{name}.json').write_text(json.dumps(row, indent=2) + '\n')
            print(row, flush=True)
        if not passed: raise RuntimeError(f'Instrumentation failed; see {log}')

    def scoped_uploads(self):
        d = self.d = controller.Device(self.cleanup); d.install()
        identity = {key: d.call('shell', 'getprop', key) for key in
                    ('ro.build.fingerprint', 'ro.build.version.sdk', 'ro.product.cpu.abi')}
        identity.update(avd=d.call('emu', 'avd', 'name').splitlines()[0], serial=d.serial,
                        adbServerPort=os.environ.get('ANDROID_ADB_SERVER_PORT'))
        (OUT/'device-identity.json').write_text(json.dumps(identity, indent=2) + '\n')
        self.test('firstRunAndSync')
        self.args['vaultRootMarker'] = fixture.PIN
        rng = controller.random.Random(7301)
        sources = [('safLarge', 48 * (1 << 20) + 137), ('safRelink', 21_723),
                   ('safTimed', 38_879), ('safNetwork', 11_357), ('safCancel', 20 * (1 << 20) + 313)]
        for key, size in sources:
            name = 'Cedar-' + key + '-730a.bin'; path = self.tmp / name
            payload = rng.randbytes(size)
            path.write_bytes(payload)
            self.args.update({key: name, key+'Hash': hashlib.sha256(payload).hexdigest(), key+'Size': str(size)})
            d.call('push', path, '/sdcard/Download/'+name)
            assert d.call('shell', 'sha256sum', '/data/media/0/Download/'+name).split()[0] == self.args[key+'Hash']
        picked_sources = {self.args[key] for key, _ in sources}
        d.call('shell', 'svc', 'wifi', 'enable')
        d.call('shell', 'cmd', 'wifi', 'connect-network', 'AndroidWifi', 'open', check=False)
        logcat = d.stream_log('saf')
        wire = self.wire
        try:
            self.test('utcPolicyEditsSurviveRecreation', standalone=True)
            self.test('queueSafBehindUtcWindow')
            self.test('serverCooldownFencesProductionOwnerAndWakeReplacement', standalone=True)
            assert not wire.upload_attempts, 'Upload reached wire outside the UTC window'
            self.audit_transfer_grants('queued', 1, self.args['safLarge'])
            cut = wire.arm('/v1/blobs/', controller.SAF_KILL_ACK_THRESHOLD, method='PUT')
            self.test('startSafBeforeProcessKill', interrupt='kill -9', cut=cut, retain_cut=True)
            with wire.lock:
                acked = set(cut.acked)
                assert len(acked) == controller.SAF_KILL_ACK_THRESHOLD
                attempts = {path: wire.upload_attempts[path] for path in acked}
            # W4 scan 'saf-killed': NOT RUN.
            self.audit_transfer_grants('killed', 1, self.args['safLarge'])
            wire.disarm()
            def published_by_cold_worker():
                with wire.lock:
                    return wire.transfer_routes['POST /v1/log', 201] > 0
            # No Activity start or app command between kill and publication.
            controller.until('cold worker published upload', 420, published_by_cold_worker)
            with wire.lock:
                assert all(wire.upload_attempts[path] == count for path, count in attempts.items()), 'Journaled blobs were resent'
                evidence = dict(acknowledged_before_kill=len(acked), repeated_after_kill=0,
                                attempts=sum(wire.upload_attempts.values()),
                                replies=dict(controller.Counter(status for _, status in wire.upload_replies.elements())),
                                refusals=dict(wire.upload_refusals),
                                reads=[(route, status, count) for (route, status), count in wire.transfer_routes.items()])
            (OUT/'saf-wire.json').write_text(json.dumps(evidence, indent=2))
            self.audit_transfer_grants('completed', 0)
            self.test('resumedSafHasExactBytesAndNoGrant')
            self.test('queueSafForTimedWake')
            self.test('timedSafWakeDrainsWithoutActivity')
            self.audit_transfer_grants('timed-wake', 0)
            d.call('shell', 'svc', 'wifi', 'disable')
            with wire.lock:
                self.network_block_before = sum(wire.transfer_routes.values())
            self.test('queueSafDuringNetworkTransition')
            self.audit_transfer_grants('network-wake', 0)
            self.test('revokedSafGrantCanBeRelinked')
            self.audit_transfer_grants('relinked', 0)
            cut = wire.arm('/v1/blobs/', 0, method='PUT')
            try: self.test('cancelStalledSafThenLock', cut=cut)
            finally: wire.disarm()
            # W4 scan 'saf-locked': NOT RUN.
            self.locked_session_check()
            self.audit_transfer_grants('locked', 1, self.args['safCancel'])
            self.test('forgetLockedSaf')
            self.audit_transfer_grants('forgotten', 0)
            # W4 scan 'saf-forgotten': NOT RUN.
            d.log_boundary(logcat, 'saf', 'end')
        finally:
            with wire.lock:
                observed = dict(put_attempts=sum(wire.upload_attempts.values()),
                                put_statuses=dict(controller.Counter(status for _, status in wire.upload_replies.elements())),
                                put_refusals=dict(wire.upload_refusals),
                                routes=[(route, status, count) for (route, status), count in wire.transfer_routes.items()])
            (OUT/'saf-wire-observed.json').write_text(json.dumps(observed, indent=2))
            controller.stop(logcat)
        logpath = OUT/'logcat-saf.txt'
        scan.check_raw_key(logpath, self.raw_key)
        for source in picked_sources:
            scan.check_patterns(logpath, [source.encode()], 'SAF filename')
        self.test('storageSecurityAndChangePasswordScreens')
        d.install()
        self.test('clearForgetReopenAndConcurrentWorkLeaveNoAdmissionFile', standalone=True)
        # W4 scan 'admission-cleanup': NOT RUN.

    def unlisted_session(self):
        # Separate fresh installation after the controller's sequence, so that this
        # additional case cannot change the state or order of the cases above.
        d = self.d; d.install()
        with self.wire.lock: self.wire.auth_requests = 0
        self.args.pop('safKillBarrier', None)
        self.test('firstRunAndSync', standalone=True)
        d.call('shell', 'svc', 'wifi', 'enable')
        d.call('shell', 'cmd', 'wifi', 'connect-network', 'AndroidWifi', 'open', check=False)
        self.unlisted(UNLISTED)

    def sanitize(self):
        # Committed copies only: instrumentation output with no run secret in it.
        secrets_ = [s.encode() for s in (self.token, self.new_token, self.password, self.new)]
        key = getattr(self, 'raw_key', None)
        if key: secrets_ += [key, key.hex().encode()]
        dest = OUT/'sanitized'; dest.mkdir(exist_ok=True)
        report = {}
        for log in sorted(OUT.glob('*.txt')):
            if not re.match(r'(\d\d-|gate-|unlisted-)', log.name): continue
            data = log.read_bytes()
            hits = sum(data.count(s) for s in secrets_)
            for s in secrets_: data = data.replace(s, b'<redacted>')
            data, fingerprints = re.subn(rb'(sessionFingerprint=)[0-9a-f]{64}', rb'\1<redacted>', data)
            (dest/log.name).write_bytes(data)
            report[log.name] = dict(secret_redactions=hits, fingerprint_redactions=fingerprints)
        (OUT/'sanitized/redactions.json').write_text(json.dumps(report, indent=2) + '\n')


def main():
    if not __debug__: raise SystemExit('Python assertions must be enabled')
    outcome = dict(scope='scoped instrumentation; SSYNC_DEVICE_UPLOADS_ONLY=1 gate NOT RUN', w4_not_run=W4_NOT_RUN,
                   controller_sequence='not started', unlisted_case='not started')
    try:
        with tempfile.TemporaryDirectory(prefix='ssync-safq-') as tmp, contextlib.ExitStack() as cleanup:
            r = ScopedRun(Path(tmp), cleanup)
            try:
                r.prepare()
                try:
                    r.scoped_uploads()
                    outcome['controller_sequence'] = 'passed'
                except BaseException as error:
                    outcome['controller_sequence'] = f'failed: {type(error).__name__}: {error}'
                    raise
                try:
                    r.unlisted_session()
                    outcome['unlisted_case'] = 'passed'
                except (AssertionError, RuntimeError, OSError, sp.SubprocessError) as error:
                    outcome['unlisted_case'] = f'failed: {type(error).__name__}: {error}'
            finally:
                r.sanitize()
        outcome['cleanup'] = 'owned emulator, adb server, peer and temporary directory released'
    finally:
        (OUT/'scoped-outcome.json').write_text(json.dumps(outcome, indent=2) + '\n')
        print(json.dumps(outcome, indent=2), flush=True)
    return 0 if outcome['controller_sequence'] == outcome['unlisted_case'] == 'passed' else 1


if __name__ == '__main__':
    sys.exit(main())
