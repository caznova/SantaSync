"""Controller for device-test.sh. Never targets hardware or a non-test AVD."""
import base64
import blake3
import contextlib
from collections import Counter
import hashlib
import json
import os
from pathlib import Path
import re
import random
import secrets
import shlex
import shutil
import socket
import subprocess as sp
import sys
import tempfile
import time
import urllib.request
import xml.etree.ElementTree as ET

import fixture
import managed
import phase3
import scan
from wire import Wire

OUT = Path(sys.argv[1]).resolve() if __name__ == '__main__' or len(sys.argv) > 1 else Path.cwd()
AVD = os.environ.get('SSYNC_AVD_NAME', 'ssync-api36')
PKG = 'io.acaz.ssync'
SAF_KILL_ACK_THRESHOLD = 4
# Accept both launchers' isolated APK directories; prefer the explicit APK_DIR.
APK = Path(os.environ.get('SSYNC_DEVICE_APK_DIR') or os.environ.get('SSYNC_DEVICE_APKS')
           or 'android/app/build/outputs/apk')
TOOLS = os.environ.get('SSYNC_DEVICE_TOOLS')
CLI = Path(TOOLS or 'target/release') / 'ssync'
REPLACEMENT = Path(TOOLS or 'target/release/examples') / 'device_replacement'
PIN_INVENTORY = Path(TOOLS or 'target/release/examples') / 'device_pin_inventory'
SCANNER = Path(os.environ.get('SSYNC_SCAN') or Path(__file__).with_name('w4-scan.py'))


def until(description, seconds, check):
    limit = time.monotonic() + seconds
    while time.monotonic() < limit:
        if check():
            return
        time.sleep(.2)
    raise RuntimeError('Timed out: ' + description)


def text(*args, check=True, timeout=180):
    return sp.run(args, stdout=sp.PIPE, stderr=sp.STDOUT, text=True, check=check, timeout=timeout).stdout.strip()


def stop(p, grace=5):
    if p is not None and p.poll() is None:
        p.terminate()
        try:
            p.wait(timeout=grace)
        except sp.TimeoutExpired:
            p.kill()
            p.wait(timeout=10)


@contextlib.contextmanager
def instrumentation(device, cmd, output):
    # Popen's context manager waits without a deadline on exceptional exits.
    client = sp.Popen(cmd, stdout=output, stderr=sp.STDOUT)
    try:
        yield client
    except BaseException:
        try:
            stop(client)
        finally:
            # Closing adb shell alone need not stop the runner on the validated test AVD.
            device.call('shell', 'am', 'force-stop', PKG)
        raise


class Device:
    def __init__(self, cleanup):
        # Own the server process if no server was listening. Never shut down one we reused.
        port = int(os.environ.get('ANDROID_ADB_SERVER_PORT', '5037'))
        requested_port = os.environ.get('SSYNC_DEVICE_AVD_PORT')
        isolated = bool(requested_port) or os.environ.get('SSYNC_DEVICE_REQUIRE_ISOLATED') == '1'
        if isolated and (port == 5037 or not os.environ.get('ANDROID_AVD_HOME') or os.environ.get('ADB_SERVER_SOCKET')):
            raise RuntimeError('Set a private ANDROID_AVD_HOME and ANDROID_ADB_SERVER_PORT for isolated evidence')
        def listening():
            try:
                with socket.create_connection(('127.0.0.1', port), .5): return True
            except OSError: return False
        already_listening = listening()
        if isolated and already_listening:
            raise RuntimeError('Private ADB server port is already in use')
        if not already_listening:
            with (OUT/'adb.log').open('w') as output:
                server = sp.Popen(['adb', 'server', 'nodaemon'], stdout=output, stderr=sp.STDOUT)
            cleanup.callback(stop, server)
            until('owned adb server', 60, listening)
        emus = re.findall(r'^(emulator-\d+)\s+device$', text('adb', 'devices'), re.M)
        if isolated and emus:
            raise RuntimeError('Refusing to reuse an emulator for isolated evidence')
        for serial in emus:
            if text('adb', '-s', serial, 'emu', 'avd', 'name').splitlines()[0] == AVD:
                self.serial = serial
                break
        else:
            if emus:
                raise RuntimeError('A different emulator is running; refusing to modify it')
            # Allocate a console port explicitly: never allow adb to guess the target, even during boot.
            ports = [int(requested_port)] if requested_port else range(5554, 5682, 2)
            if requested_port and (ports[0] not in range(5554, 5682, 2)):
                raise RuntimeError('SSYNC_DEVICE_AVD_PORT must be an even console port from 5554 through 5680')
            for port in ports:
                try:
                    with socket.socket() as a, socket.socket() as b:
                        a.bind(('127.0.0.1', port)); b.bind(('127.0.0.1', port+1))
                    break
                except OSError:
                    continue
            else:
                raise RuntimeError('No emulator port available')
            self.serial = f'emulator-{port}'
            emulator = Path(os.environ['ANDROID_HOME'])/'emulator/emulator'
            with (OUT/'emulator.log').open('w') as f:
                p = sp.Popen([emulator, '-avd', AVD, '-port', str(port), '-no-window', '-no-audio',
                              '-no-boot-anim', '-no-snapshot', '-gpu', 'host', '-cores', '2', '-memory', '4096'], stdout=f, stderr=sp.STDOUT)
            # The launcher waits up to 20 seconds for its owned emulator child.
            cleanup.callback(stop, p, 30)
            def connected():
                if p.poll() is not None:
                    raise RuntimeError(f'Owned emulator exited during startup; see {OUT / "emulator.log"}')
                return text('adb', '-s', self.serial, 'get-state', check=False) == 'device'
            until('owned emulator registered with ADB', 180, connected)
        self.adb = ['adb', '-s', self.serial]
        self.boot()
        assert self.call('emu', 'avd', 'name').splitlines()[0] == AVD

    def call(self, *cmd, check=True, deadline=None):
        timeout = 180 if deadline is None else min(10, deadline - time.monotonic())
        if timeout <= 0: raise sp.TimeoutExpired(cmd, 0)
        return text(*self.adb, *cmd, check=check, timeout=timeout)

    @contextlib.contextmanager
    def run_periodic_job(self, namespace, job_id, due_ms):
        # cmd jobscheduler -f bypasses platform timing, not WorkManager's own wall-clock
        # earliest-run check. Advance just the disposable AVD, and restore it even on failure.
        old_sec = int(self.call('shell', 'date', '+%s')); start = time.monotonic()
        auto = self.call('shell', 'settings', 'get', 'global', 'auto_time')
        assert auto in ('0', '1') and due_ms < (old_sec + 7200)*1000
        try:
            self.call('shell', 'settings', 'put', 'global', 'auto_time', '0')
            if due_ms > old_sec*1000: self.call('shell', 'cmd', 'alarm', 'set-time', str(due_ms+1000))
            assert int(self.call('shell', 'date', '+%s'))*1000 >= due_ms
            self.call('shell', 'cmd', 'jobscheduler', 'run', '-f', '-n', namespace, PKG, job_id)
            yield
        finally:
            try: self.call('shell', 'cmd', 'alarm', 'set-time', str(int(old_sec + time.monotonic()-start)*1000))
            finally: self.call('shell', 'settings', 'put', 'global', 'auto_time', auto)

    @contextlib.contextmanager
    def unavailable_work_db(self):
        # Cold process; preserve Room's DB *and* journals. SQLite cannot open or unlink
        # a nonempty directory as a database. Only obstruct WorkManager, not the vault.
        self.call('shell', 'am', 'force-stop', PKG)
        home = f'/data/data/{PKG}/no_backup'
        db = 'androidx.work.workdb'
        self.call('shell', f'cd {home} && test -f {db} && mkdir saved-workdb && mv {db}* saved-workdb/')
        try:
            self.call('shell', f'cd {home} && mkdir {db} && touch {db}/blocked')
            yield
        finally:
            self.call('shell', 'am', 'force-stop', PKG)
            self.call('shell', f'cd {home} && rm -f {db}/blocked && rmdir {db} && mv saved-workdb/* . && rmdir saved-workdb')

    def palette(self, *, deadline=None):
        # API 36 SystemUI replaces the fabricated wallpaper palette as a transaction.
        dump = self.call('shell', 'cmd', 'overlay', 'dump', '--user', '0', 'com.android.systemui:neutral', check=False, deadline=deadline)
        path = re.search(r'mBaseCodePath\.+: (\S+\.frro)', dump)
        state = re.search(r'mState\.+: (STATE_(?:ENABLED|DISABLED))', dump)
        if not path or not state: return None
        # A cold-started AVD can still expose last boot's disabled palette before
        # SystemUI first enables the new one. Check its creation on the device clock.
        clocks = self.call('shell', f"stat -c %Y {shlex.quote(path[1])}; grep '^btime ' /proc/stat", check=False, deadline=deadline)
        times = re.fullmatch(r'(\d+)\s+btime (\d+)', clocks)
        if not times or int(times[1]) < int(times[2]): return None
        return path[1], state[1]

    def boot_ready(self, previous_palette, deadline):
        # Stock API 36 can settle ENABLED or DISABLED. Neither the overlay state
        # nor boot_completed proves input delivery. Observe a real shade/Back
        # round trip, without starting an Activity or changing any overlay.
        def call(*cmd):
            return self.call('shell', *cmd, deadline=deadline)
        def focus(end=deadline):
            dump = self.call('shell', 'dumpsys', 'window', 'displays', deadline=end)
            line = re.search(r'mCurrentFocus=([^\n]+)', dump)
            match = line and re.fullmatch(r'Window\{[^}]+ u0 ([^}]+)\}', line[1].strip())
            return match[1] if match else None
        def launcher(window):
            return window and re.fullmatch(r'com\.android\.launcher3/[\w.]+', window)
        shade = 'NotificationShade'
        def transition(cmd, source, target):
            end = min(deadline, time.monotonic() + 3)
            self.call('shell', 'input', *cmd, deadline=end)
            while time.monotonic() < end:
                window = focus(end)
                if target(window): return time.monotonic() < end
                if window != source: return False
                time.sleep(min(.2, max(0, end - time.monotonic())))
            return False
        try:
            if call('getprop', 'sys.boot_completed') != '1': return False
            if call('getprop', 'sys.user.0.ce_available') != 'true': return False
            if call('am', 'get-started-user-state', '0') != 'RUNNING_UNLOCKED': return False
            current = self.palette(deadline=deadline)
            if not current: return False
            if previous_palette and (current[0] == previous_palette[0] or current[1] != previous_palette[1]):
                return False
            size = re.search(r'(\d+)x(\d+)', call('wm', 'size'))
            if not size: return False
            w, h = map(int, size.groups())
            swipe = ('swipe', str(w//2), '1', str(w//2), str(h*4//5), '400')
            home = None
            for attempt in range(2):
                window = focus()
                if window != shade and (not launcher(window) or (home and window != home)):
                    return False
                # Home is a reset only from the stock launcher or shade. Never
                # send recovery input to unknown windows or dismiss a fault.
                if attempt or window == shade:
                    if not transition(('keyevent', 'KEYCODE_HOME'), window,
                                      lambda f: f == home if home else launcher(f)):
                        return False
                    window = focus()
                if not launcher(window) or (home and window != home): return False
                home = window
                if (transition(swipe, home, lambda f: f == shade)
                        and transition(('keyevent', 'KEYCODE_BACK'), shade, lambda f: f == home)):
                    break
            else:
                return False
            # Reject a palette transaction/restart during the UI probe, including
            # reboot state changes; freshness is rechecked on the device clock.
            return (self.palette(deadline=deadline) == current
                    and call('getprop', 'sys.boot_completed') == '1'
                    and call('getprop', 'sys.user.0.ce_available') == 'true'
                    and call('am', 'get-started-user-state', '0') == 'RUNNING_UNLOCKED'
                    and time.monotonic() < deadline)
        except (sp.CalledProcessError, sp.TimeoutExpired):
            return False

    def boot(self, previous_palette=None):
        until('AVD boot', 1200, lambda: self.call('shell', 'getprop', 'sys.boot_completed', check=False) == '1')
        def rooted():
            if self.call('shell', 'id', '-u', check=False) == '0': return True
            self.call('root', check=False)  # adbd may still be restarting after boot
            return False
        until('working root shell after adb root', 180, rooted)
        # sys.boot_completed can precede delivery of BOOT_COMPLETED to apps and schedulers.
        # On a loaded AVD system_server can still restart after the property is set. Require
        # a completed AM barrier, not a delay or a single optimistic binder transaction.
        def barrier():
            result = sp.run([*self.adb, 'shell', 'am', 'wait-for-broadcast-barrier'],
                            stdout=sp.PIPE, stderr=sp.STDOUT, timeout=180)
            return result.returncode == 0 and self.call('shell', 'getprop', 'sys.boot_completed', check=False) == '1'
        until('ActivityManager boot broadcast barrier', 600, barrier)
        deadline = time.monotonic() + 180
        while time.monotonic() < deadline:
            if self.boot_ready(previous_palette, deadline): return
            time.sleep(min(.2, max(0, deadline - time.monotonic())))
        raise RuntimeError('Timed out: SystemUI fresh boot palette and functional input/UI')

    def dismiss_platform_boot_dialog(self):
        # Under host contention the AOSP image can leave its own System UI startup ANR in front
        # of the launcher. Interact only with that OS dialog, never dismiss an sSync ANR or
        # retry a failed test. Don't save a UI hierarchy (it can contain vault text).
        def focused_fault():
            windows = self.call('shell', 'dumpsys', 'window', 'displays')
            line = next((s for s in windows.splitlines() if 'mCurrentFocus=' in s), '')
            fault = re.search(r'(?:Application Not Responding|Application Error): ([\w.:]+)\}', line)
            if not fault: return None
            package = fault[1]
            if package.startswith(PKG) or not package.startswith(('com.android.', 'com.google.android.')):
                raise RuntimeError('Unexpected fault dialog: ' + package)
            return package

        def clear():
            package = focused_fault()
            if not package: return True
            xml = self.call('exec-out', 'uiautomator', 'dump', '/proc/self/fd/1', check=False)
            match = re.search(r'(<hierarchy\b.*?</hierarchy>)', xml, re.S)
            if not match: return False  # window changed during dump
            root = ET.fromstring(match[1])
            for action in ('aerr_close', 'aerr_wait'):
                button = root.find(f'.//node[@resource-id="android:id/{action}"]')
                if button is None: continue
                if focused_fault() != package: return False
                x1, y1, x2, y2 = map(int, re.findall(r'\d+', button.attrib['bounds']))
                self.call('shell', 'input', 'tap', str((x1+x2)//2), str((y1+y2)//2))
                print(f'Platform startup fault: {package}, {action}', flush=True)
                break
            return False
        until('platform window ready', 180, clear)

    def snapshot(self, label):
        self.dismiss_platform_boot_dialog()
        shot = OUT/f'{label}.png'
        with shot.open('wb') as f:
            sp.run([*self.adb, 'exec-out', 'screencap', '-p'], stdout=f, check=True, timeout=30)
        # System bars are not app content. The middle of the secure task must be black.
        pixels = sp.check_output(['ffmpeg', '-v', 'error', '-i', shot, '-vf', 'crop=iw/2:ih/2',
                                  '-f', 'rawvideo', '-pix_fmt', 'rgb24', '-frames:v', '1', '-'])
        if not pixels or max(pixels) > 1: raise RuntimeError('Secure content visible in screenshot')

    def log_boundary(self, process, label, end):
        path = OUT/f'logcat-{label}.txt'
        marker = f'ssync-capture-{label}-{end}-{secrets.token_hex(8)}'
        def captured():
            if process.poll() is not None: raise RuntimeError('App UID logcat exited early')
            if marker.encode() in path.read_bytes(): return True
            # logd need not deliver a single diagnostic write. Keep the original stream
            # running; only an observed post-phase marker establishes the boundary.
            self.call('shell', 'run-as', PKG, 'log', '-t', 'sSyncTest', marker)
            return False
        until('app UID logcat boundary', 30, captured)

    def stream_log(self, label):
        with (OUT/f'logcat-{label}.txt').open('w') as f:
            p = sp.Popen([*self.adb, 'logcat', '-b', 'all', '--uid='+self.uid], stdout=f)
        try: self.log_boundary(p, label, 'start')
        except BaseException:
            stop(p); raise
        return p

    def shared_files(self):
        # Compare content, not (mtime,size). The disposable AVD is rooted. Preserve every
        # directory name (including an empty vault-named directory outside package paths).
        rows = self.call('exec-out', 'find /data/media/0 -type f -exec sha256sum {} +')
        files = {}
        for row in rows.splitlines():
            digest, path = row.split(None, 1)
            if not re.fullmatch('[0-9a-f]{64}', digest): raise RuntimeError('Incomplete shared inventory')
            files[path] = digest
        return files

    def install(self):
        until('owner credential-encrypted storage unlocked', 180,
              lambda: self.call('shell', 'am', 'get-started-user-state', '0', check=False) == 'RUNNING_UNLOCKED')
        for pkg in [PKG+'.test', PKG]:
            if 'package:' in self.call('shell', 'pm', 'path', pkg, check=False):
                self.call('uninstall', pkg)
        for apk in (APK/'debug/app-debug.apk', APK/'androidTest/debug/app-debug-androidTest.apk'):
            result = self.call('install', '-g', apk, check=False)
            print(f'{apk.name} install: {result}', flush=True)
            if not result.endswith('Success'):
                raise RuntimeError(f'APK install failed: {apk.name}')
        # A successful install after cold boot can be a replacement (pm path was
        # empty during startup). Never run firstRunAndSync on last run's vault.
        for pkg in [PKG+'.test', PKG]:
            assert self.call('shell', 'pm', 'clear', '--user', '0', pkg) == 'Success'
        until('fresh installation without a configured vault', 60, lambda:
              self.call('shell', 'test ! -e /data/data/'+PKG+'/files/vault && echo clean', check=False) == 'clean')
        self.call('shell', 'pm', 'grant', PKG, 'android.permission.POST_NOTIFICATIONS')
        self.uid = re.search(r'uid:(\d+)', self.call('shell', 'cmd', 'package', 'list', 'packages', '-U', PKG).split('package:'+PKG+' ')[1])[1]
        self.shared_before = self.shared_files()
        self.call('logcat', '-b', 'all', '-c')

    def require_plan_removed(self):
        self.call('shell', f'cd /data/data/{PKG}/no_backup && test ! -e forget-pending && test ! -e forget-staging')

    def scan(self, label, needles, raw_key, media, approved=None, native_reset=False, picked_sources=()):
        dest = OUT/('snapshot-'+label); dest.mkdir()
        for base, sub in [('/data/data/', 'private'), ('/data/user_de/0/', 'device-protected'),
                          ('/sdcard/Android/data/', 'external'), ('/sdcard/Android/media/', 'media'), ('/sdcard/Android/obb/', 'obb')]:
            remote = base+PKG
            if self.call('shell', f'test -d {remote} && echo present', check=False) == 'present':
                self.call('pull', remote, str(dest/sub))
        dirs = self.call('exec-out', 'find /data/media/0 -type d -print0').split('\0')
        for path in filter(None, dirs): (dest/'shared'/Path(path).relative_to('/data/media/0')).mkdir(parents=True, exist_ok=True)
        for path, attrs in self.shared_files().items():
            if self.shared_before.get(path) != attrs:
                # MediaProvider itself updates its ownership journal on package installs. It
                # is outside app storage. Prove the app UID cannot write it, and scan it too.
                if scan.media_provider_file(path.removeprefix('/data/media/0/')):
                    public = path.replace('/data/media/0/', '/sdcard/', 1)
                    for entry in (public, str(Path(public).parent)):
                        self.call('shell', f'run-as {PKG} test ! -w {entry}')
                shared = dest/'shared'/Path(path).relative_to('/data/media/0')
                shared.parent.mkdir(parents=True, exist_ok=True)
                self.call('pull', path, shared)
        db = dest/'private/files/vault/store.db'
        if native_reset: assert not db.exists()
        else: assert db.stat().st_size > 0
        # w4-scan scans *all* bytes, including prefs, cache, code_cache, DB side files and WorkManager.
        # Its SQLite-magic warning is required for store.db but expected for WorkManager's own job DB.
        # Admission exercises a fresh install; previous picks are provider history only.
        scan.scan(SCANNER, dest, needles, OUT/f'scan-{label}.txt', raw_key, media, approved,
                  picked_sources=() if label == 'admission-cleanup' else picked_sources)
        # MediaStore queries omit BLOBs, free pages and the journal. Inspect the actual databases.
        stores = self.call('shell', 'find /data/user/0 /data/user_de/0 -path "*/com.*providers.media*/databases/*" -type f').splitlines()
        assert any('/external' in s for s in stores), 'missing MediaProvider store'
        all_needles = scan.read_needles(needles)
        pulled = []
        for remote in stores:
            rel = Path(remote).relative_to('/')
            target = OUT/('mediastore-'+label)/rel
            target.parent.mkdir(parents=True, exist_ok=True)
            self.call('pull', remote, target)
            pulled.append((target, rel.as_posix()))
        prior_wal_paths = {}
        # Reprove each checkpoint against the retained killed generation, not a prior verdict.
        if label in ('saf-locked', 'saf-forgotten') or (label == 'admission-cleanup' and picked_sources):
            prior_wal_paths = self.saf_provider_wals
            for wal in prior_wal_paths.values():
                for path in (wal, wal.with_name('external.db'), wal.with_name('external.db-shm')):
                    if hashlib.sha256(scan.wal_attribution._read_bounded_regular(
                            path, scan.wal_attribution.MAX_MAIN_BYTES)).digest() != self.saf_provider_hashes[path]:
                        raise RuntimeError('Retained same-run MediaProvider snapshot changed')
        mediastore_disposition = scan.adjudicate_mediastore(
            label, pulled, all_needles, raw_key, media, picked_sources=picked_sources,
            prior_wal_paths=prior_wal_paths,
        )
        (OUT/f'mediastore-{label}-disposition.json').write_text(json.dumps(mediastore_disposition, indent=2) + '\n')
        if mediastore_disposition['blocking_findings']:
            raise RuntimeError('Found unattributed needle in MediaStore file_id=' + mediastore_disposition['blocking_findings'][0]['file_id'])
        if label == 'saf-killed':
            self.saf_provider_wals = {rel: path for path, rel in pulled
                                      if rel.endswith('/external.db-wal')}
            self.saf_provider_hashes = {
                path: hashlib.sha256(scan.wal_attribution._read_bounded_regular(
                    path, scan.wal_attribution.MAX_MAIN_BYTES)).digest()
                for path, rel in pulled if rel.endswith(('/external.db', '/external.db-wal', '/external.db-shm'))
            }
        for f in dest.rglob('*'):
            if f.is_file() and f.suffix.lower() in {'.jpg','.jpeg','.gif','.png','.mp4','.webp','.mov'}:
                raise RuntimeError('Unexpected media file in app storage')


    def scan_system_records(self, needles):
        # Separate from package layout: these are OS records, not files the app owns.
        patterns = needles.read_text().splitlines()
        counts = {}
        for volume in ('internal', 'external'):
            data = self.call('shell', 'content', 'query', '--uri', f'content://media/{volume}/file',
                             '--projection', '_id:_data:_display_name:relative_path')
            assert data == 'No result found.' or data.startswith('Row:'), 'MediaStore query failed'
            folded = data.casefold()
            assert not any(p.casefold() in folded for p in patterns), 'Fixture data in MediaStore'
            counts['media-' + volume] = data.count('Row:')
        forms = [p.encode(enc).lower() for p in patterns for enc in ('utf-8', 'utf-16-le', 'utf-16-be')]
        for directory in ('anr', 'tombstones'):
            paths = self.call('shell', 'find', '/data/' + directory, '-type', 'f').splitlines()
            for path in paths:
                data = sp.check_output([*self.adb, 'exec-out', 'cat', shlex.quote(path)], timeout=60).lower()
                assert not any(p in data for p in forms), 'Fixture data in platform diagnostic'
            counts[directory] = len(paths)
        (OUT/'locked-system-records.json').write_text(json.dumps(counts))

class Run:
    def __init__(self, tmp, cleanup):
        self.tmp, self.cleanup = tmp, cleanup
        self.password, self.new = secrets.token_hex(16), secrets.token_hex(16)
        self.new_token = secrets.token_hex(24)
        self.token = secrets.token_hex(24); (tmp/'token').write_text(self.token+'\n')
        self.env = dict(os.environ, SSYNC_STATE=str(tmp/'state'), SSYNC_PASSWORD=self.password, SSYNC_NEW_PASSWORD=self.new)
        self.binary = tmp/'ssync-server'
        shutil.copy2(Path(os.environ['SSYNC_SERVER_ROOT'])/'target/release/ssync-server', self.binary)
        self.server = None
        self.results = []
        self.extensions = os.environ.get('SSYNC_DEVICE_EXTENSIONS') == '1'
        self.client_sha = os.environ.get('SSYNC_DEVICE_CLIENT_SHA') or text('git', 'rev-parse', 'HEAD')

    def prepare(self):
        focused = os.environ.get('SSYNC_DEVICE_UPLOADS_ONLY') == '1'
        fixture.create(self.tmp/'src', page_files=32 if focused else 2000)
        with socket.socket() as sock:
            sock.bind(('127.0.0.1', 0)); self.port = sock.getsockname()[1]
        self.cleanup.callback(self.stop_server)
        self.start_server()
        url = f'http://127.0.0.1:{self.port}'
        with urllib.request.urlopen(url+'/v1/health', timeout=15) as response:
            health = json.load(response)
        request = urllib.request.Request(url+'/v1/stats', headers={'Authorization': 'Bearer '+self.token})
        with urllib.request.urlopen(request, timeout=15) as response:
            stats = json.load(response)
        (OUT/'fixture-capabilities.json').write_text(json.dumps({'health': health, 'stats': stats}, indent=2) + '\n')
        self.writer_url = url
        if self.extensions:
            # The pinned limit is 20 requests/s per credential. Pace host setup
            # independently; the phone tap stays unpaced and the limit stays on.
            writer_wire = Wire(self.port, min_interval=1/15)
            self.cleanup.callback(writer_wire.close)
            self.cleanup.callback(self.write_writer_evidence, writer_wire)
            self.writer_url = f'http://127.0.0.1:{writer_wire.server_port}'
            print('Fixture writer paced at 15 requests/sec with peer limits enabled', flush=True)
        self.cli('init', '--server', self.writer_url, '--token-file', self.tmp/'token', '--device-name', fixture.WRITER)
        self.cli('import', self.tmp/'src')
        # Independent oracle: authenticated writer manifests and actual remote blob lengths,
        # not the phone's totals or the fixture's logical sizes (v2 zeros compress).
        inventory = sp.check_output([PIN_INVENTORY, self.writer_url, fixture.PIN],
                                    env=dict(self.env, SSYNC_FIXTURE_TOKEN=self.token), text=True, timeout=180)
        (OUT/'pin-fixture-inventory.txt').write_text(inventory)
        expected_pin_bytes = int(re.search(r'^pinnedContentBytes=(\d+)$', inventory, re.M)[1])
        assert int(re.search(r'^pinnedFiles=(\d+)$', inventory, re.M)[1]) == 4
        assert int(re.search(r'^pinnedLogicalBytes=(\d+)$', inventory, re.M)[1]) > 100 * 1024 * 1024
        assert expected_pin_bytes > 0
        import ssync_ffi
        state = str(self.tmp/'state')
        local = ssync_ffi.Vault.open(state, state)
        local.unlock_with_password(self.password)
        self.raw_key = bytes(local.export_session_key())
        local.sync_now()
        self.media = []
        for src in (self.tmp/'src').rglob('*'):
            if src.suffix not in {'.jpg', '.mp4', '.mkv'}: continue
            node, = local.search(src.name, 0, 2)
            thumb = bytes(local.thumbnail(node.id))
            assert len(thumb) >= 256, 'fixture missing writer thumbnail'
            with src.open('rb') as f:
                f.seek(src.stat().st_size // 2)
                self.media.extend([f.read(128), thumb[len(thumb)//2:][:128]])
        local.lock(); del local
        assert len(self.raw_key) == 32
        self.wire = Wire(self.port); self.cleanup.callback(self.wire.close)
        self.cleanup.callback(self.write_wire_evidence)
        self.url = f'http://10.0.2.2:{self.wire.server_port}'
        self.args = dict(url=self.url, password=self.password, newPassword=self.new, token=self.token,
                         newToken=self.new_token, pinnedContentBytes=str(expected_pin_bytes),
                         movieSize=str((self.tmp/'src'/fixture.PIN/fixture.MOVIE).stat().st_size))
        self.needles = self.tmp/'needles'
        self.needles.write_text('\n'.join(sorted({p.name for p in (self.tmp/'src').rglob('*')} | {
            fixture.DEVICE, fixture.WRITER, fixture.BODY, fixture.DELTA, fixture.PIN_DELTA, *fixture.MEDIA_MARKERS, self.token, self.new_token, self.password, self.new,
            'Cedar-missing-730a.txt', 'Cedar-present-730a.txt', 'Cedar-token-730a.txt', 'Cedar-periodic-730a.txt',
            'AlternateCedar.mkv', 'PrivateTrackLabelCedar730b', 'ForegroundFaultProbe.txt', 'WorkerFaultProbe.txt', 'ReviewPinHandoffFolder', 'ReviewPinHandoffChild.txt', 'UnrelatedCity.txt', 'deliberately wrong',
            'Cedar-incorrect-730a', self.url, self.url.removeprefix('http://')}))+'\n')
        self.scan_positive_control()

    def scan_positive_control(self):
        control = self.tmp/'w4-positive-control'; control.mkdir()
        canary = fixture.BODY.encode('utf-16-be')
        (control/'canary.bin').write_bytes(canary)
        result = sp.run([sys.executable, SCANNER, control, '--needles-file', self.needles],
                        capture_output=True, timeout=30)
        scan.archive_scanner(OUT/'scan-positive-control.txt', [result])
        needles = scan.read_needles(self.needles)
        expected = (f'CONTENT LEAK: canary.bin contains needle #{needles.index(fixture.BODY)} (utf-16-be)\n'
                    f'scanned 1 files, {len(canary)} bytes, {len(needles)} needles under {control}: 1 problem(s)\n')
        if result.returncode != 1 or result.stderr or result.stdout != expected.encode('utf-8'):
            raise RuntimeError('W4 did not report the planted canary with exact coverage')

    def start_server(self, *flags, data_dir=None, tokens_file=None, listen=None):
        port = listen or self.port
        if self.extensions and '--enable-managed' not in flags:
            flags = tuple(dict.fromkeys((*flags, '--enable-checkpoint', '--enable-gc', '--enable-scrub', '--enable-limits')))
        # Do not inherit host server configuration (in particular limits or credentials).
        env = {k: v for k, v in os.environ.items() if not k.startswith('SSYNC_')}
        env['SSYNC_TOKENS_FILE'] = str(tokens_file or self.tmp/'token')
        with (OUT/'server.log').open('a') as f:
            recorded_flags = [flag for flag in flags if flag.startswith('--')]
            print(f'device fixture flags: {recorded_flags}', file=f, flush=True)
            proc = sp.Popen([self.binary,
                             '--listen', f'127.0.0.1:{port}', '--data-dir', data_dir or self.tmp/'server', *flags],
                            env=env, stdout=f, stderr=sp.STDOUT)
        if listen is None:
            self.server = proc
        def healthy():
            if proc.poll() is not None: raise RuntimeError('Server exited')
            try:
                with urllib.request.urlopen(f'http://127.0.0.1:{port}/v1/health', timeout=1) as r:
                    return json.load(r)['status'] == 'ok'
            except OSError:
                return False
        try:
            until('server health', 60, healthy)
        except BaseException:
            self.stop_server(proc)
            raise
        return proc

    def stop_server(self, proc=None):
        stop(proc if proc is not None else self.server)
        if proc is None: self.server = None

    def write_writer_evidence(self, wire):
        (OUT/'writer-wire-evidence.json').write_text(json.dumps({
            'requestsPerSecond': 1/wire.min_interval, 'importJobs': 1, 'routes': wire.evidence(),
        }, indent=2) + '\n')

    def write_wire_evidence(self):
        if self.wire:
            (OUT/'wire-evidence.json').write_text(json.dumps({
                'mode': 'extensions' if self.extensions else 'strict',
                'routes': self.wire.evidence(),
                'successfulBlobGets': sum(self.wire.blobs.values()),
                'successfulBlobBytes': self.wire.blob_bytes,
            }, indent=2) + '\n')
            run = {
                'clientSha': self.client_sha,
                'mode': 'extensions' if self.extensions else 'strict',
                'serverSha256': hashlib.sha256(self.binary.read_bytes()).hexdigest(),
                'avd': AVD,
                'adbSerial': getattr(getattr(self, 'd', None), 'serial', None),
                'fixtureServerRevision': os.environ.get('SSYNC_FIXTURE_SERVER_REVISION'),
                'tests': json.loads((OUT/'results.json').read_text()) if (OUT/'results.json').is_file() else [],
                'apk': {},
            }
            for name, path in [('app', APK/'debug/app-debug.apk'),
                               ('androidTest', APK/'androidTest/debug/app-debug-androidTest.apk'),
                               ('unsignedRelease', APK/'release/app-release-unsigned.apk')]:
                if path.is_file(): run['apk'][name] = hashlib.sha256(path.read_bytes()).hexdigest()
            (OUT/'run-provenance.json').write_text(json.dumps(run, indent=2) + '\n')

    def cli(self, *args, env=None):
        # The pinned extension fixture enforces 2 uploads per credential. Match
        # that admission limit for every harness import instead of the CLI's
        # general-purpose default of 16 workers.
        if args and args[0] == 'import' and '--jobs' not in args:
            args = (*args, '--jobs', '1')
        with (OUT/'cli.log').open('a') as f:
            sp.run([CLI, *args], env=self.env if env is None else env,
                   stdout=sp.DEVNULL if args[0]=='init' else f, stderr=f, check=True)

    def checkpoint_get(self):
        """The slot exactly as a client sees it: headers plus the sealed body."""
        req = urllib.request.Request(f'http://127.0.0.1:{self.port}/v1/checkpoint',
                                     headers={'Authorization': 'Bearer ' + self.new_token})
        try:
            with urllib.request.urlopen(req, timeout=30) as r:
                return r.status, r.headers.get('x-ssync-checkpoint-seq'), r.headers.get('etag'), r.read()
        except urllib.error.HTTPError as e:
            return e.code, None, None, e.read()

    def server_head(self):
        import ssync_ffi
        probe_dir = self.tmp/'probe'; probe_dir.mkdir(exist_ok=True)
        probe = ssync_ffi.Vault.open(str(probe_dir), str(probe_dir))
        try:
            return probe.probe_server(f'http://127.0.0.1:{self.port}', self.new_token).log_head
        finally:
            probe.lock(); del probe

    def join_through_wire(self, trusted, tag):
        """Join the phone's vault with the shipped library, reading through the
        wire tap so the controller can count the checkpoint GETs it makes."""
        import ssync_ffi
        state = self.tmp/('join-'+tag); state.mkdir(exist_ok=True)
        v = ssync_ffi.Vault.open(str(state), str(state))
        v.set_checkpoint_trust(trusted)
        v.configure(f'http://127.0.0.1:{self.wire.server_port}', self.new_token, 'Cedar-join-'+tag)
        v.unlock_with_password(self.new)
        result = v.sync_now()
        stats = v.folder_stats('0'*32)
        v.lock(); del v
        return result, stats

    def maintenance(self):
        # Storage-extension phase on the same server binary: the checkpoint slot
        # and the GC plan only, sweep stays off. The phone bearer is the publisher
        # and operator for exactly this phase; every earlier phase ran plain v1.
        (self.tmp/'publishers').write_text(self.new_token+'\n')
        (self.tmp/'operators').write_text(self.new_token+'\n')
        self.stop_server()
        self.start_server('--enable-checkpoint', '--checkpoint-publishers-file', str(self.tmp/'publishers'),
                          '--enable-gc', '--gc-operators-file', str(self.tmp/'operators'))
        try:
            gets = self.wire.checkpoint_gets
            # Test 67 leaves the app process alive with an unlocked session; a
            # force-stop makes the launch state deterministic (locked, as ever).
            self.d.call('shell', 'am', 'force-stop', PKG)
            self.test('maintenancePublishTrustAndGcConsent')
            slot = self.checkpoint_get()
            head = self.server_head()
            status, seq, etag, body = slot
            assert status == 200 and seq == str(head) and etag and body, 'phone publish did not reach the slot'
            # The publisher read the slot exactly once: the GET that decides
            # create-vs-replace before the create-only PUT. Any other slot read
            # outside a first sync would be a probe the flow never needs.
            assert self.wire.checkpoint_gets == gets + 1, 'phone touched the slot beyond the publication read'
            published_gets = self.wire.checkpoint_gets
            # The shipped library joins the phone's vault through the wire tap:
            # without consent the slot is never read; with consent a single GET
            # bootstraps a catalog identical to the full replay.
            full, full_stats = self.join_through_wire(False, 'full-replay')
            assert self.wire.checkpoint_gets == published_gets, 'join without consent read the checkpoint'
            assert full.applied_records == head == full.head_seq, 'full replay did not reach the head'
            fast, fast_stats = self.join_through_wire(True, 'bootstrapped')
            assert self.wire.checkpoint_gets == published_gets + 1, 'expected exactly one checkpoint GET'
            assert fast.applied_records == 0 and fast.head_seq == head, 'bootstrap did not land on the head'
            assert (fast_stats.file_count, fast_stats.dir_count, fast_stats.total_bytes) == \
                   (full_stats.file_count, full_stats.dir_count, full_stats.total_bytes), 'bootstrap catalog differs'
            print(f'Maintenance: slot seq {head}, full replay applied {full.applied_records}, '
                  f'bootstrap applied {fast.applied_records}', flush=True)
            # Negative: a shared bearer alone is never a publisher. The publishers
            # file holds a token the phone does not have (an empty file is rejected
            # at startup), so the phone's PUT is refused per bearer while the slot
            # keeps the phone's publication byte for byte and the UI names it.
            (self.tmp/'publishers').write_text('not-the-phones-token-0123456789abcdef\n')
            self.stop_server()
            self.start_server('--enable-checkpoint', '--checkpoint-publishers-file', str(self.tmp/'publishers'))
            self.d.call('shell', 'am', 'force-stop', PKG)
            self.test('maintenancePublishRefusedForNonPublisher')
            assert self.checkpoint_get() == slot, 'refused publish changed the slot'
        finally:
            # Leave the plain v1 server the suite ran on.
            self.stop_server(); self.start_server()

    # ---- §11 sealed sweep phase: the physical-reclaim positive case ----

    def managed_api(self, method, path, body=None, ctype='application/json', gen=None, extra_headers=None, raw=False):
        """The controller's own direct call to the managed server on its port,
        under the phone's current bearer; phone traffic goes through the wire
        tap and is counted there."""
        headers = {'Authorization': 'Bearer ' + self.args['token']}
        if ctype: headers['Content-Type'] = ctype
        if gen is not None: headers['x-ssync-generation'] = str(gen)
        headers.update(extra_headers or {})
        req = urllib.request.Request(f'http://127.0.0.1:{self.managed_port}{path}',
                                     data=body, method=method, headers=headers)
        try:
            with urllib.request.urlopen(req, timeout=30) as r:
                return r.status, r.read() if raw else json.loads(r.read() or b'{}')
        except urllib.error.HTTPError as e:
            return e.code, json.loads(e.read() or b'{}')

    def managed_inventory(self, root):
        """The allocation facts of the disposable managed store: staging blocks
        with exact sizes, the retained namespace with content digests, the
        checked reservation records, and the sweeps directory."""
        return {
            'allocated_bytes': {p.name: p.stat().st_blocks * 512 for p in sorted((root/'staging').iterdir()) if p.is_file()},
            'staging': {p.name: p.stat().st_size for p in sorted((root/'staging').iterdir()) if p.is_file()},
            'retained': {str(p.relative_to(root/'retained')): [p.stat().st_size, hashlib.sha256(p.read_bytes()).hexdigest()]
                         for p in sorted((root/'retained').rglob('*')) if p.is_file()},
            'records': {r['id']: {'state': r['state'], 'generation': int(r['generation']), 'length': int(r['length']),
                                  'lease_term_micros': int(r['lease_term_micros']),
                                  'grace_term_micros': int(r['grace_term_micros']),
                                  'created_unix_micros': int(r['created_unix_micros'])}
                        for r in (managed.read_record(p) for p in sorted((root/'reservations').glob('*.rec')))},
            'sweeps': sorted(p.name for p in (root/'sweeps').iterdir()),
        }

    def sweep(self):
        """Drive the device sweep against real producer aborts in this run's store."""
        d, root = self.d, self.tmp/'managed'
        sp.run([self.binary, 'init-managed', '--data-dir', str(root)], check=True,
               stdout=sp.DEVNULL, timeout=60)
        # The managed store surface (protocol §11) lives beside /v1 at the same
        # origin, so the wire splits one origin into two real servers: /v1
        # keeps the vault server the suite already runs (the app's sync, stats
        # and feature probes stay on ordinary ground), while /v2/managed/ goes
        # to a managed-only server started for exactly this phase. The phone's
        # bearer is accepted by both, and the managed session reads that same
        # credential from the vault config.
        (self.tmp/'managed-tokens').write_text(self.args['token']+'\n')
        contents = {}
        aborted = {}
        def staged(length, abort=False):
            content = secrets.token_bytes(length)
            status, summary = self.managed_api('POST', '/v2/managed/reservations',
                                               json.dumps({'target': blake3.blake3(content).hexdigest(),
                                                           'length': length}).encode())
            assert status == 201, (status, summary)
            rid, gen = summary['id'], summary['generation']
            status, summary = self.managed_api('PUT', f'/v2/managed/reservations/{rid}/stage',
                                               content, ctype='application/octet-stream', gen=gen)
            assert status == 201 and summary['state'] == 'staged', (status, summary)
            gen = summary['generation']  # staging bumped the checked generation
            if abort:
                status, summary = self.managed_api('POST', f'/v2/managed/reservations/{rid}/abort',
                                                   json.dumps({'generation': gen}).encode())
                assert status == 200 and summary['state'] == 'released' and summary['generation'] == gen+1
                aborted[rid] = summary
                gen = summary['generation']
            contents[rid] = content
            return rid, gen, length
        with socket.socket() as sock:
            sock.bind(('127.0.0.1', 0)); self.managed_port = sock.getsockname()[1]
        def start_managed():
            return self.start_server('--enable-managed', data_dir=root,
                                     tokens_file=self.tmp/'managed-tokens', listen=self.managed_port)
        managed_proc = None
        self.wire.managed_upstream = self.managed_port
        try:
            managed_proc = start_managed()
            aged_a, gen_a, len_a = staged(4103, abort=True)
            aged_b, gen_b, len_b = staged(8211, abort=True)
            # An aborted reservation need not ever have allocated staging bytes.
            never_content = secrets.token_bytes(65536)
            status, never_summary = self.managed_api('POST', '/v2/managed/reservations',
                json.dumps({'target': blake3.blake3(never_content).hexdigest(), 'length': len(never_content)}).encode())
            assert status == 201 and never_summary['state'] == 'reserved'
            never = never_summary['id']
            status, never_summary = self.managed_api('POST', f'/v2/managed/reservations/{never}/abort',
                json.dumps({'generation': never_summary['generation']}).encode())
            assert status == 200 and never_summary['state'] == 'released'
            aborted[never] = never_summary
            contents[never] = never_content
            kept, kept_gen, _ = staged(5120)
            target = blake3.blake3(contents[kept]).hexdigest()
            frame = b'disposable history entry'
            status, append = self.managed_api('POST', '/v2/managed/log', frame, 'application/octet-stream', kept_gen,
                                              {'x-ssync-request': secrets.token_hex(32), 'x-ssync-reservation': kept})
            assert status == 201 and append['created'] and append['entry']['target'] == target
            def check_history():
                assert self.managed_api('GET', f'/v2/managed/retained/{target}', raw=True) == (200, contents[kept])
                assert self.managed_api('GET', '/v2/managed/log/page/0') == (200, {
                    'head': 1, 'entries': [{**append['entry'], 'frame': frame.hex()}]})
            check_history()
            young, _, _ = staged(2048)  # active lease: production terms protect it
            total = len_a + len_b + len(never_content)
            allocated = {f'{aged_a}.stage': len_a, f'{aged_b}.stage': len_b, f'{young}.stage': 2048}
            before = self.managed_inventory(root)
            assert before['staging'] == allocated, before['staging']
            retained_digest = before['retained']
            assert len(retained_digest) == 1, retained_digest
            assert not any(name.startswith(never + '.') for name in before['staging'])
            # Preserve all producer decisions, backdating only the abort clocks.
            stop(managed_proc)
            released_cut = int(time.time()*1_000_000) - 15*24*60*60*1_000_000
            for rid in aborted:
                managed.backdate_abort(root/'reservations'/f'{rid}.rec', released_cut)
            managed_proc = start_managed()
            for rid, summary in aborted.items():
                assert self.managed_api('GET', f'/v2/managed/reservations/{rid}') == (200, summary)
            check_history()
            status, s = self.managed_api('GET', f'/v2/managed/reservations/{young}')
            assert status == 200 and s['lease']['state'] == 'active' and s['lease_term_s'] == 3600, (status, s)
            # ---- leg 1: preview -> cancel (no sweep request on the wire) ----
            wire_start = len(self.wire.managed)
            self.args.update(sweepEntries='3', sweepBytes=str(total))
            self.test('managedSweepPreviewThenCancelSendsNothing')
            requests = self.wire.managed_requests(wire_start)
            seals = [r for r in requests if r['path'] == '/v2/managed/sweeps']
            # The transport may replay a seal whose reply it lost on the loopback;
            # every attempt must be the same byte-exact seal and the server must
            # have answered each with the one manifest.
            assert seals and all(s['status'] == 200 and s['response'] == seals[0]['response']
                                 for s in seals), seals
            assert not [r for r in requests if r['path'].endswith('/reclaim')], \
                'cancel must not send a sweep request'
            assert not [r for r in requests if r['method'] == 'GET'], 'the flow GETs nothing'
            logs = next(OUT.glob(f'*-{"managedSweepPreviewThenCancelSendsNothing"}.txt')).read_text()
            manifest_id = re.search(r'sweepSealManifest=([0-9a-f]{64})', logs)[1]
            manifest_file = root/'sweeps'/f'{manifest_id}.manifest'
            assert manifest_file.is_file(), sorted(p.name for p in (root/'sweeps').iterdir())
            assert not list((root/'sweeps').glob('*.receipt')), 'a cancelled look must not execute'
            sealed = managed.read_manifest(manifest_file)
            assert [e['id'] for e in sealed['entry_list']] == sorted(aborted), sealed['entry_list']
            assert all(e['state'] == 'released' for e in sealed['entry_list'])
            assert {e['id']: int(e['generation']) for e in sealed['entry_list']} == {rid: s['generation'] for rid, s in aborted.items()}
            assert {e['id']: int(e['length']) for e in sealed['entry_list']} == {rid: len(contents[rid]) for rid in aborted}
            after_cancel = self.managed_inventory(root)
            assert after_cancel['staging'] == allocated and after_cancel['retained'] == retained_digest
            assert after_cancel['records'] == before['records']
            assert after_cancel['allocated_bytes'] == before['allocated_bytes']
            print(f'Sweep leg 1: seal {manifest_id[:16]} over 3 aged entries, one never staged; cancel sent nothing', flush=True)
            # ---- leg 2: reseal -> confirm with the reply withheld after
            # execution -> the journaled identity must survive the process ->
            # a fresh process replays it into the durable receipt ----
            self.args.update(sweepManifest=manifest_id[:16], sweepManifestId=manifest_id)
            self.wire.arm('/v2/managed/sweeps/', 0)
            self.test('managedSweepConfirmLostReplyKeepsIdentity')
            requests = self.wire.managed_requests(wire_start)
            seals = [r for r in requests if r['path'] == '/v2/managed/sweeps']
            reclaims = [r for r in requests if r['path'].endswith('/reclaim')]
            # The reseal replays the first seal byte for byte; the withheld
            # confirmation was retried by the transport itself and every
            # withheld attempt carried the one journaled request id.
            assert len(seals) >= 2 and all(s['status'] == 200 and s['response'] == seals[0]['response']
                                           for s in seals), seals
            assert reclaims and reclaims[0]['status'] == 201, reclaims
            assert all(r['status'] == 200 for r in reclaims[1:]), reclaims
            logs = next(OUT.glob('*-managedSweepConfirmLostReplyKeepsIdentity.txt')).read_text()
            journaled = re.search(r'sweepJournaled=([0-9a-f]{64})', logs)[1]
            # The transport replays the withheld attempt on its own; every
            # replayed byte carries the one journaled request id.
            assert {r['request'] for r in reclaims} == {journaled}, (reclaims, journaled)
            self.wire.disarm()
            receipt = managed.read_receipt(root/'sweeps'/f'{manifest_id}.receipt')
            assert receipt['manifest'] == manifest_id and receipt['request'] == journaled
            assert [e['id'] for e in receipt['entry_list']] == sorted(aborted)
            expected = [dict(id=rid, target=blake3.blake3(contents[rid]).hexdigest(),
                             length=len(contents[rid]), generation=aborted[rid]['generation']) for rid in sorted(aborted)]
            assert receipt['entry_list'] == [{k: str(v) for k, v in e.items()} for e in expected]
            self.args.update(sweepReceiptEntries=';'.join(':'.join(map(str, e.values())) for e in expected),
                             sweepReclaimedAt=receipt['reclaimed_unix_micros'])
            # The blocks were already physically gone while the phone still saw a
            # broken network; the durable reclaim is verified out-of-band before
            # the fresh-process retry is allowed to run.
            released = self.managed_inventory(root)
            assert released['staging'] == {f'{young}.stage': 2048}, released['staging']
            assert all(released['records'][r]['state'] == 'released' and
                       released['records'][r]['generation'] == g for r, g in ((aged_a, gen_a), (aged_b, gen_b)))
            assert released['allocated_bytes'] == {f'{young}.stage': before['allocated_bytes'][f'{young}.stage']}
            assert all(n > 0 for n in before['allocated_bytes'].values())
            assert released['records'][young]['state'] == 'staged'
            assert released['retained'] == retained_digest, 'the retained namespace must be untouched'
            print(f'Sweep leg 2: reclaim executed with the reply withheld; '
                  f'{len(reclaims)} withheld attempts, one request {journaled[:16]}', flush=True)
            stop(managed_proc)
            managed_proc = start_managed()
            check_history()
            self.test('managedSweepRetrySettlesReceipt')
            reclaims = [r for r in self.wire.managed_requests(wire_start) if r['path'].endswith('/reclaim')]
            assert len(reclaims) > sum(r['path'].endswith('/reclaim') for r in requests), reclaims
            assert all(r['status'] == 200 and r['request'] == journaled for r in reclaims[1:]), reclaims
            settled = self.managed_inventory(root)
            if settled != released:
                print('inventory drift after the settled retry:',
                      {k: (released.get(k), settled.get(k)) for k in set(released) | set(settled)
                       if released.get(k) != settled.get(k)}, flush=True)
            # The settled replay must change no allocation state; the server may
            # refresh its own look at the (now empty) eligible set, which lands
            # as an entryless manifest with no receipt beside it.
            for name in settled['sweeps']:
                if name in released['sweeps']: continue
                assert name.endswith('.manifest'), (name, released['sweeps'])
                refreshed = managed.read_manifest(root/'sweeps'/name)
                assert refreshed['entry_list'] == [], (name, refreshed)
                assert not (root/'sweeps'/(name.removesuffix('.manifest') + '.receipt')).exists(), name
            assert settled['staging'] == released['staging'] and settled['retained'] == released['retained']
            assert settled['allocated_bytes'] == released['allocated_bytes']
            assert settled['records'] == released['records'], 'the settled retry must change nothing'
            # Receipt identity on the wire: the same request replays byte-identically
            # (200, the recorded one); a different request id is a typed refusal.
            status, again = self.managed_api('POST', f'/v2/managed/sweeps/{manifest_id}/reclaim',
                                             json.dumps({'request_id': journaled}).encode())
            assert status == 200 and again['manifest'] == manifest_id and again['request'] == journaled
            assert again['entries'] == expected
            assert again['reclaimed_at'] == int(receipt['reclaimed_unix_micros'])
            status, conflict = self.managed_api('POST', f'/v2/managed/sweeps/{manifest_id}/reclaim',
                                                json.dumps({'request_id': 'f'*64}).encode())
            assert status == 409 and conflict['error']['code'] == 'sweep_conflict', (status, conflict)
            assert self.managed_inventory(root) == settled, 'replays must change nothing'
            print(f'Sweep leg 2: reclaimed {[r["status"] for r in reclaims]} once per request {journaled[:16]}; '
                  f'retained bytes still read', flush=True)
            # ---- leg 3: an unknown manifest is the typed absence ----
            wire_start3 = len(self.wire.managed)
            self.test('managedSweepUnknownManifestIsTypedAbsence')
            unknown = self.wire.managed_requests(wire_start3)
            assert len(unknown) == 1 and unknown[0]['path'].endswith('/reclaim') \
                and unknown[0]['status'] == 404, unknown
            assert unknown[0]['request'] != journaled and len(unknown[0]['request']) == 64
            assert self.managed_inventory(root) == settled, 'an unknown manifest reclaims nothing'
            (OUT/'managed-sweep.json').write_text(json.dumps({
                'abort_status': aborted, 'backdated_released_unix_micros': released_cut,
                'manifest': manifest_id, 'request': journaled,
                'staging_lengths_before': before['staging'], 'staging_lengths_after': released['staging'],
                'allocated_bytes_before': before['allocated_bytes'], 'allocated_bytes_after': released['allocated_bytes'],
                'committed_entry': append['entry'],
                'retained': retained_digest, 'records_before': before['records'],
                'records_after_reclaim': released['records'], 'receipt': receipt,
                'phone_managed_requests': self.wire.managed_requests(wire_start),
            }, indent=2))
            print('Sweep: allocated blocks released once, permanent blob still reads, receipt and retry hold', flush=True)
        finally:
            self.wire.disarm()
            self.wire.managed_upstream = None
            if managed_proc is not None: stop(managed_proc)  # the v1 server keeps serving the suite

    def test(self, name, *, interrupt=None, cut=None, committed=False, retain_cut=False, standalone=False):
        d = self.d; label = ('gate-' if standalone else str(len(self.results)+1).zfill(2)+'-')+name
        d.dismiss_platform_boot_dialog()
        log = OUT/(label+'.txt'); start = time.monotonic()
        cls = {'storageSecurityAndChangePasswordScreens': 'ParityUiTest',
               'queueSafBehindUtcWindow': 'SafQueueDeviceTest', 'startSafBeforeProcessKill': 'SafQueueDeviceTest',
               'utcPolicyEditsSurviveRecreation': 'SafQueueDeviceTest',
               'serverCooldownFencesProductionOwnerAndWakeReplacement': 'UploadAdmissionWorkerTest',
               'clearForgetReopenAndConcurrentWorkLeaveNoAdmissionFile': 'UploadAdmissionWorkerTest',
               'consecutiveUtcPolicyEditsPersist': 'ParityUiTest',
               'resumedSafHasExactBytesAndNoGrant': 'SafQueueDeviceTest', 'revokedSafGrantCanBeRelinked': 'SafQueueDeviceTest',
               'cancelStalledSafThenLock': 'SafQueueDeviceTest', 'forgetLockedSaf': 'SafQueueDeviceTest',
               'queueSafForTimedWake': 'SafQueueDeviceTest',
               'queueSafDuringNetworkTransition': 'SafQueueDeviceTest',
               'timedSafWakeDrainsWithoutActivity': 'TimedSafWakeDeviceTest',
               'workerSyncDespiteCacheFault': 'StartupRecoveryTest',
               'foregroundSyncDespiteCacheFault': 'StartupRecoveryTest',
               'retryConfirmedCleanup': 'StartupRecoveryTest',
               'wrongPasswordStillReachesWindowRecreatedDuringUnlock': 'RecreatedUnlockResultReviewTest',
               'stopAtCommittedPinDelta': 'KilledSyncContinuationReviewTest',
               'nextBackgroundSyncContinuesAlreadyCommittedPins': 'KilledSyncContinuationReviewTest',
               'independentFailuresBothReachTheReplacement': 'IndependentCommandResultsTest',
               'killConfirmedForgetBeforeReset': 'ConfirmedForgetReplayTest',
               'replayOnlyWhatWasConfirmed': 'ConfirmedForgetReplayTest',
               'stopAfterNativeForget': 'InterruptedForgetReviewTest',
               'configuringAfterInterruptedForgetDoesNotResurrectInbox': 'InterruptedForgetReviewTest',
               'unrelatedChangeDoesNotThrowAwayFullyBufferedVideo': 'UnrelatedSyncPlaybackReviewTest',
               'authenticatedReplacementChangesSequenceAndPlayback': 'PlaybackReplacementTest',
               'changedSyncReopensVersionAtPausedPosition': 'PlaybackReplacementTest',
               'leavingBrowserDuringSyncStillSchedulesChangedPins': 'PoppedSyncReviewTest',
               'approvedNoticeIsRemovedEvenIfTheLanguageChangesDuringReset': 'ForgetNoticeLocaleReviewTest',
               'visibleThumbnailFollowsReplacement': 'VisiblePreviewTest',
               'aForgottenOpenErrorIsNotRenderedOnFreshSetup': 'ForgottenWindowDeviceTest',
               'currentSchedulingFailureAfterForgetReachesCurrentControls': 'SchedulerInstallationReviewTest',
               'onlyTheLiveQueueCanPublishAfterRepeatedReplacement': 'SchedulerQueueTest',
               'aReadQueuedByAnOldWindowCannotClearTheNewPauseStatus': 'DelayedReadTest',
               'lateSuccessCannotRunPinsForTheNextInstallation': 'AcceptedPromotionTest',
               'latePromotionDenialCannotNotifyForAForgottenInstallation': 'ResetWorkerRaceReviewTest',
               'periodicSyncDownloadsNewPin': 'BackgroundPinTest',
               'lockFromRecreatedWindowIsNotIgnored': 'RecreatedLockReviewTest',
               'admittedConnectionEditCannotReconfigureTheForgottenVault': 'ForgottenConnectionReviewTest',
               'backgroundResume': 'BackgroundPinTest', 'retainedJpegOutputFitsTheAdmissionEstimate': 'HdrBudgetReviewTest',
               'queueStopAfterAcknowledgement': 'Phase3QueueDeviceTest',
               'queueResumeWithoutResending': 'Phase3QueueDeviceTest',
               'queueReportsUploadAdmissionRefusal': 'Phase3QueueDeviceTest',
               'queueRecoversAfterAdmissionBackoff': 'Phase3QueueDeviceTest',
               'playerStopsAfterGuardRetry': 'LibraryPolicyTest', 'schedulerInitializationHandler': 'LibraryPolicyTest',
               'mediaLoggingDisabled': 'LibraryPolicyTest',
               'maintenancePublishTrustAndGcConsent': 'MaintenanceDeviceTest',
               'maintenancePublishRefusedForNonPublisher': 'MaintenanceDeviceTest',
               'managedSweepPreviewThenCancelSendsNothing': 'ManagedSweepDeviceTest',
               'managedSweepConfirmLostReplyKeepsIdentity': 'ManagedSweepDeviceTest',
               'managedSweepRetrySettlesReceipt': 'ManagedSweepDeviceTest',
               'managedSweepUnknownManifestIsTypedAbsence': 'ManagedSweepDeviceTest'}.get(name, 'DeviceTest')
        cmd = [*d.adb, 'shell', 'am', 'instrument', '-w', '-r', '-e', 'class', PKG+'.'+cls+'#'+name]
        for key, val in self.args.items(): cmd += ['-e', key, shlex.quote(val)]
        cmd += [PKG+'.test/androidx.test.runner.AndroidJUnitRunner']
        saf_barrier = secrets.token_hex(16) if name == 'startSafBeforeProcessKill' else None
        if saf_barrier:
            cmd[-1:-1] = ['-e', 'safKillBarrier', saf_barrier]
        passed = False
        try:
            with log.open('w') as f, instrumentation(d, cmd, f) as p, contextlib.ExitStack() as restore:
                if name in ('periodicSyncDownloadsNewPin', 'timedSafWakeDrainsWithoutActivity'):
                    def installed():
                        if p.poll() is not None: raise RuntimeError(f'Periodic job missing; see {log}')
                        return 'periodicJob=' in log.read_text()
                    until('installed periodic sync job', 120, installed)
                    ns, job, due = re.search(r'periodicJob=([\w.]+):(\d+):(\d+)', log.read_text()).groups()
                    restore.enter_context(d.run_periodic_job(ns, job, int(due)))
                if name == 'firstRunAndSync':
                    def warning():
                        if p.poll() is not None: raise RuntimeError(f'First run ended before approval; see {log}')
                        return 'awaitingHttpApproval=' in log.read_text()
                    until('HTTP warning', 180, warning)
                    assert self.wire.auth_requests == 0, 'Authenticated before HTTP approval'
                    d.call('shell', 'run-as', PKG, 'touch', 'cache/test-http-approved')
                if name == 'authenticatedReplacementChangesSequenceAndPlayback':
                    until('paused original version', 90, lambda: 'replaceSameId=ready' in log.read_text() or p.poll() is not None)
                    assert p.poll() is None, 'Playback ended before replacement'
                    alternate = self.tmp/'alternate'; alternate.mkdir(); donor = alternate/'AlternateCedar.mkv'
                    media = (self.tmp/'src'/fixture.LABELED).read_bytes()
                    assert fixture.LABEL_MARKER.encode() in media
                    donor.write_bytes(media.replace(fixture.LABEL_MARKER.encode(), b'PrivateTrackLabelCedar730b'))
                    self.cli('import', alternate)
                    sp.run([REPLACEMENT, f'http://127.0.0.1:{self.port}', fixture.LABELED, donor.name],
                           env=dict(self.env, SSYNC_FIXTURE_TOKEN=self.new_token), check=True)
                    d.call('shell', 'run-as', PKG, 'touch', 'cache/replacement-ready')
                if name == 'unrelatedChangeDoesNotThrowAwayFullyBufferedVideo':
                    def buffered():
                        if p.poll() is not None: raise RuntimeError(f'Playback ended before import; see {log}')
                        return 'importUnrelatedFile=ready' in log.read_text()
                    until('buffered playback without disk cache', 150, buffered)
                    delta = self.tmp/'unrelated'; delta.mkdir(); (delta/'UnrelatedCity.txt').write_text(fixture.BODY)
                    self.cli('import', delta, '--no-thumbs')
                    d.call('shell', 'run-as', PKG, 'touch', 'cache/review-unrelated-import-complete')
                if name == 'queueSafDuringNetworkTransition':
                    def waiting_for_wifi():
                        if p.poll() is not None: raise RuntimeError(f'Test ended before network barrier; see {log}')
                        return 'waitingForWifi=' in log.read_text()
                    until('SAF queued and blocked on cellular', 150, waiting_for_wifi)
                    with self.wire.lock:
                        assert sum(self.wire.transfer_routes.values()) == self.network_block_before
                    d.call('shell', 'svc', 'wifi', 'enable')
                    d.call('shell', 'cmd', 'wifi', 'connect-network', 'AndroidWifi', 'open', check=False)
                if name == 'cancelStalledSafThenLock':
                    def awaiting_cancel():
                        if p.poll() is not None: raise RuntimeError(f'Test ended before cancellation barrier; see {log}')
                        return cut.blocked.is_set()
                    until('stalled upload before user cancellation', 150, awaiting_cancel)
                    d.call('shell', 'run-as', PKG, 'touch', 'cache/test-cancel-saf')
                elif cut or committed:
                    if saf_barrier:
                        def held_put():
                            if p.poll() is not None:
                                raise RuntimeError(f'Test ended before held SAF PUT; see {log}')
                            with self.wire.lock:
                                assert self.wire.cut is cut and not cut.closed.is_set()
                                if not cut.blocked.is_set():
                                    return False
                                assert cut.method == 'PUT' and cut.path == '/v1/blobs/'
                                assert len(cut.acked) == cut.ack_threshold == SAF_KILL_ACK_THRESHOLD
                                return True
                        until('four ACKs and held SAF PUT', 120, held_put)
                        # Do slow capture before requesting a fresh Running observation.
                        # A per-invocation marker cannot be satisfied by an earlier run.
                        d.snapshot(label)
                        assert held_put()
                        d.call('shell', 'run-as', PKG, 'touch', 'cache/test-saf-kill-' + saf_barrier)
                    def ready():
                        if p.poll() is not None: raise RuntimeError(f'Test ended before transfer barrier; see {log}')
                        status = log.read_text()
                        if saf_barrier and f'INSTRUMENTATION_STATUS: safKillBarrierReady={saf_barrier}\n' not in status:
                            return False
                        return (committed or cut.blocked.is_set()) and 'ownedPid=' in status and (name != 'pinWhileRunning' or 'pinJob=' in status)
                    until(name+' in flight', 120 if saf_barrier else 240, ready)
                    if saf_barrier:
                        assert held_put()
                        progress = re.findall(r'INSTRUMENTATION_STATUS: journaledBytes=(\d+)', log.read_text())
                        assert len(progress) == 1 and int(progress[0]) >= 16 * (1 << 20)
                    if name == 'pinWhileRunning': self.args['pinJob'] = re.search(r'pinJob=([a-f0-9-]{36})', log.read_text())[1]
                    pid = re.search(r'ownedPid=(\d+)', log.read_text())[1]
                    # Only the PID reported by the Instrumentation we launched, on our validated AVD.
                    assert d.call('shell', f'tr -d "\\000" </proc/{pid}/cmdline') == PKG
                    if cut and name != 'backgroundResume' and not saf_barrier: d.snapshot(label)
                    if saf_barrier:
                        assert held_put()
                        with self.wire.lock:
                            ack_201_paths = sum(bool(self.wire.upload_replies[path, 201]) for path in cut.acked)
                    if interrupt == 'force-stop': d.call('shell', 'am', 'force-stop', PKG)
                    else: d.call('shell', 'kill', '-9', pid)
                    if saf_barrier:
                        (OUT/'saf-kill-barrier.json').write_text(json.dumps(dict(
                            arm_ack_threshold=cut.ack_threshold, distinct_acks_at_held_put=SAF_KILL_ACK_THRESHOLD,
                            distinct_paths_with_201=ack_201_paths,
                            fresh_running_receipt=saf_barrier, journaled_bytes=int(progress[0]),
                            owned_pid=int(pid), kill_command_succeeded=True), indent=2) + '\n')
                    if cut and not retain_cut: self.wire.disarm()
                p.wait(timeout=max(0, 360 - (time.monotonic() - start)))
            output = log.read_text()
            passed = ('Process crashed' in output or 'INSTRUMENTATION_FAILED' in output) if (interrupt or committed) else (p.returncode == 0 and 'OK (1 test)' in output)
            if not passed: raise RuntimeError(f'Instrumentation failed; see {log}')
            if name in ('stopAfterNativeForget', 'killConfirmedForgetBeforeReset'):
                expected = re.search(r'expectedPlan=\[([^\]]*)\]', output)[1]
                approved = expected.split(',') if expected else []
                assert all(len(base64.b64decode(s, validate=True)) == 32 for s in approved)
                if name == 'killConfirmedForgetBeforeReset': assert approved
                d.scan(name, self.needles, self.raw_key, self.media, approved, native_reset=name == 'stopAfterNativeForget')
        finally:
            row = dict(test=label, passed=passed, uptime=text('uptime'), seconds=round(time.monotonic()-start, 2),
                       observations=dict(re.findall(r'INSTRUMENTATION_STATUS: (syncMs|frameMs|streamCacheBytes|pinnedBytes|cacheBytesBeforeClear|pinnedBytesBeforeClear|expectedPinnedContentBytes|journaledBytes|cancelMs|progressNotifications|queueAckBytes)=(\d+)', log.read_text())))
            if standalone:
                (OUT/(label+'.json')).write_text(json.dumps(row, indent=2))
            else:
                self.results.append(row)
                (OUT/'results.json').write_text(json.dumps(self.results, indent=2))
            print(row, flush=True)

    def header_hash(self):
        req = urllib.request.Request(f'http://127.0.0.1:{self.port}/v1/vault', headers={'Authorization': 'Bearer '+self.token})
        with urllib.request.urlopen(req, timeout=15) as r:
            return hashlib.sha256(r.read()).hexdigest()

    def phase3_uploads(self):
        d = self.d = Device(self.cleanup); d.install()
        self.test('firstRunAndSync')
        self.args['vaultRootMarker'] = fixture.PIN
        rng = random.Random(7301)
        sources = [('safLarge', 48 * (1 << 20) + 137), ('safRelink', 21_723),
                   ('safTimed', 38_879), ('safNetwork', 11_357), ('safCancel', 20 * (1 << 20) + 313)]
        for key, size in sources:
            name = 'Cedar-' + key + '-730a.bin'; path = self.tmp / name
            payload = rng.randbytes(size)
            path.write_bytes(payload)
            self.args.update({key: name, key+'Hash': hashlib.sha256(payload).hexdigest(), key+'Size': str(size)})
            self.media.append(payload[-256:-128])
            d.call('push', path, '/sdcard/Download/'+name)
            # Only these user-owned inputs are exempted from the shared-storage diff; keep the
            # original install baseline for all other paths and scan app-owned files for these too.
            remote = '/data/media/0/Download/'+name
            digest = d.call('shell', 'sha256sum', remote).split()[0]
            assert digest == self.args[key+'Hash']
            d.shared_before[remote] = digest
            with self.needles.open('a') as out: out.write(name+'\n')
        picked_sources = {self.args[key] for key, _ in sources}
        d.call('shell', 'svc', 'wifi', 'enable')
        d.call('shell', 'cmd', 'wifi', 'connect-network', 'AndroidWifi', 'open', check=False)
        logcat = d.stream_log('saf')
        try:
            self.test('utcPolicyEditsSurviveRecreation', standalone=True)
            self.test('queueSafBehindUtcWindow')
            self.test('serverCooldownFencesProductionOwnerAndWakeReplacement', standalone=True)
            assert not self.wire.upload_attempts, 'Upload reached wire outside the UTC window'
            self.audit_transfer_grants('queued', 1, self.args['safLarge'])
            cut = self.wire.arm('/v1/blobs/', SAF_KILL_ACK_THRESHOLD, method='PUT')
            self.test('startSafBeforeProcessKill', interrupt='kill -9', cut=cut, retain_cut=True)
            with self.wire.lock:
                acked = set(cut.acked)
                assert len(acked) == SAF_KILL_ACK_THRESHOLD
                attempts = {path: self.wire.upload_attempts[path] for path in acked}
            d.scan('saf-killed', self.needles, self.raw_key, self.media, picked_sources=picked_sources)
            self.audit_transfer_grants('killed', 1, self.args['safLarge'])
            self.wire.disarm()
            def published_by_cold_worker():
                with self.wire.lock:
                    return self.wire.transfer_routes['POST /v1/log', 201] > 0
            # No Activity start or app command between kill and publication.
            until('cold worker published upload', 420, published_by_cold_worker)
            with self.wire.lock:
                assert all(self.wire.upload_attempts[path] == count for path, count in attempts.items()), 'Journaled blobs were resent'
                evidence = dict(acknowledged_before_kill=len(acked), repeated_after_kill=0,
                                attempts=sum(self.wire.upload_attempts.values()),
                                replies=dict(Counter(status for _, status in self.wire.upload_replies.elements())),
                                refusals=dict(self.wire.upload_refusals),
                                reads=[(route, status, count) for (route, status), count in self.wire.transfer_routes.items()])
            (OUT/'saf-wire.json').write_text(json.dumps(evidence, indent=2))
            self.audit_transfer_grants('completed', 0)
            self.test('resumedSafHasExactBytesAndNoGrant')
            self.test('queueSafForTimedWake')
            self.test('timedSafWakeDrainsWithoutActivity')
            self.audit_transfer_grants('timed-wake', 0)
            d.call('shell', 'svc', 'wifi', 'disable')
            with self.wire.lock:
                self.network_block_before = sum(self.wire.transfer_routes.values())
            self.test('queueSafDuringNetworkTransition')
            self.audit_transfer_grants('network-wake', 0)
            self.test('revokedSafGrantCanBeRelinked')
            self.audit_transfer_grants('relinked', 0)
            cut = self.wire.arm('/v1/blobs/', 0, method='PUT')
            try: self.test('cancelStalledSafThenLock', cut=cut)
            finally: self.wire.disarm()
            d.scan('saf-locked', self.needles, self.raw_key, self.media, picked_sources=picked_sources)
            scan.require_locked_session(OUT/'snapshot-saf-locked')
            self.audit_transfer_grants('locked', 1, self.args['safCancel'])
            self.test('forgetLockedSaf')
            self.audit_transfer_grants('forgotten', 0)
            d.scan('saf-forgotten', self.needles, self.raw_key, self.media, native_reset=True, picked_sources=picked_sources)
            d.log_boundary(logcat, 'saf', 'end')
        finally:
            with self.wire.lock:
                observed = dict(put_attempts=sum(self.wire.upload_attempts.values()),
                                put_statuses=dict(Counter(status for _, status in self.wire.upload_replies.elements())),
                                put_refusals=dict(self.wire.upload_refusals),
                                routes=[(route, status, count) for (route, status), count in self.wire.transfer_routes.items()])
            (OUT/'saf-wire-observed.json').write_text(json.dumps(observed, indent=2))
            stop(logcat)
        logpath = OUT/'logcat-saf.txt'
        scan.check_raw_key(logpath, self.raw_key)
        for source in picked_sources:
            scan.check_patterns(logpath, [source.encode()], 'SAF filename')
        self.test('storageSecurityAndChangePasswordScreens')
        d.install()
        self.test('clearForgetReopenAndConcurrentWorkLeaveNoAdmissionFile', standalone=True)
        d.scan('admission-cleanup', self.needles, self.raw_key, self.media, native_reset=True, picked_sources=picked_sources)

    def audit_transfer_grants(self, label, count, source=None):
        def inspect():
            self.grant_source_name_visible = False
            data = self.d.call('shell', 'p=/data/system/urigrants.xml; if test ! -f "$p"; then echo absent; '
                               'elif test "$(head -c 3 "$p")" = ABX; then abx2xml "$p" -; else cat "$p"; fi', check=False)
            if not data.startswith('<'):
                return count == 0 and data == 'absent'
            grants = [node for node in ET.fromstring(data).iter() if node.get('targetPkg') == PKG]
            if len(grants) != count:
                return False
            for node in grants:
                uri = urllib.parse.unquote(node.attrib['uri'])
                assert uri.startswith('content://') and node.get('modeFlags') == '1'
                self.grant_source_name_visible |= source is not None and source in uri
            return True
        until('persisted SAF grant count: '+label, 35, inspect)
        report = OUT/'saf-grants.json'
        rows = json.loads(report.read_text()) if report.exists() else []
        rows.append(dict(phase=label, persisted_grants=count, picked_source_name_in_platform_uri=self.grant_source_name_visible))
        report.write_text(json.dumps(rows, indent=2))

    def exercise(self):
        self.d = d = Device(self.cleanup); d.install()
        identity = {key: d.call('shell', 'getprop', key) for key in
                    ('ro.build.fingerprint', 'ro.build.version.sdk', 'ro.product.cpu.abi')}
        identity.update(avd=d.call('emu', 'avd', 'name').splitlines()[0], serial=d.serial,
                        avdHome=os.environ.get('ANDROID_AVD_HOME'))
        (OUT/'device-identity.json').write_text(json.dumps(identity, indent=2) + '\n')
        parity_error = None
        try:
            self.test('storageSecurityAndChangePasswordScreens', standalone=True)
        except RuntimeError as error:
            parity_error = error
        phase3_error = None
        try:
            phase3.exercise(self, OUT, SCANNER)
        except (AssertionError, RuntimeError, OSError, sp.SubprocessError) as error:
            phase3_error = error
            print(f'Phase 3 native queue gate failed: {error}', flush=True)
        # The standalone probes and the regular device suite use fresh installations.
        d.install()
        logcat = d.stream_log('before-reboot')
        try:
            self.test('firstRunAndSync')
            (self.tmp/'delta').mkdir(); (self.tmp/'delta'/fixture.DELTA).write_text(fixture.BODY)
            self.cli('import', self.tmp/'delta')
            self.test('interruptSync', interrupt='kill -9', cut=self.wire.arm('/v1/log?', 0))
            d.scan('killed', self.needles, self.raw_key, self.media)
            self.test('browseAndSearch'); self.test('strictImageDecode'); self.test('imagesAndVideo')
            for phase in ('retainedJpegOutputFitsTheAdmissionEstimate', 'mediaLoggingDisabled', 'labeledPlayback',
                          'playerStopsAfterGuardRetry', 'schedulerInitializationHandler', 'noChangeSyncKeepsCurrentPlayback', 'changedSyncReopensVersionAtPausedPosition'):
                self.test(phase)
                if phase == 'labeledPlayback':
                    d.log_boundary(logcat, 'before-reboot', 'after-playback')
                    private_log = (OUT/'logcat-before-reboot.txt').read_bytes()
                    # Allow format diagnostics, never a private marker, even on a codec-tagged line.
                    assert all(s.lower().encode() not in private_log.lower() for s in fixture.MEDIA_MARKERS), 'Media text in app logcat'
            self.test('visibleThumbnailFollowsReplacement')
            start = self.wire.blobs.copy(); fetched = self.wire.blob_bytes
            for name, how in [('pinWhileRunning','force-stop'), ('backgroundResume','kill -9')]:
                self.test(name, interrupt=how, cut=self.wire.arm('/v1/blobs/', 4))
            self.test('backgroundResume'); self.test('resumePin'); delta = self.wire.blobs - start
            assert len(delta) > 20 and all(n == 1 for n in delta.values()), 'pin resume re-fetched complete blobs'
            assert not (delta.keys() & start.keys()), 'pin fetched a blob already cached during viewing'
            print(f'Pin served {len(delta)} distinct blobs, {self.wire.blob_bytes-fetched} bytes, zero repeats', flush=True)
            self.test('clearCache'); self.stop_server(); d.log_boundary(logcat, 'before-reboot', 'end')
            old_boot = d.call('shell', 'cat', '/proc/sys/kernel/random/boot_id')
            palette = d.palette()
            if not palette: raise RuntimeError('Missing fresh pre-reboot palette')
            d.call('reboot'); logcat.wait(timeout=90)
            def rebooted():
                boot = d.call('shell', 'cat', '/proc/sys/kernel/random/boot_id', check=False)
                return re.fullmatch('[0-9a-f-]{36}', boot) and boot != old_boot
            until('new kernel boot id', 600, rebooted); d.boot(palette)
            logcat = d.stream_log('after-reboot')
            with d.unavailable_work_db():
                self.test('schedulerInitializationFailure')
            self.test('offlineAfterReboot'); self.start_server()
            self.test('lockAcrossWindows'); self.test('offlineManyPins')
            self.test('explicitLock')
            d.call('shell', 'am', 'force-stop', PKG)
            d.scan('locked', self.needles, self.raw_key, self.media)
            scan.require_locked_session(OUT/'snapshot-locked')
            d.scan_system_records(self.needles)
            self.test('passwordRequiredAfterRestart')
            old_header = self.header_hash(); self.cli('passwd'); new_header = self.header_hash()
            self.env['SSYNC_PASSWORD'] = self.new  # later imports use the rotated host password
            assert old_header != new_header, 'passwd did not replace server header'
            self.args['headerSha'] = new_header
            self.test('syncNewHeaderAndLock')
            local_header = d.call('shell', 'sha256sum', '/data/data/'+PKG+'/files/vault/header').split()[0]
            (OUT/'header-check.json').write_text(json.dumps(dict(before=old_header, after=new_header, phone=local_header)))
            # A rotation regression must fail the suite, but must not prevent the independent final scan.
            rotation_error = None
            try:
                self.test('lockedAfterRestart')
            except RuntimeError as error:
                rotation_error = error
            if rotation_error is None:
                self.test('shareEndsAtLock')
                # No Lock on the final ticket. End both processes without clearing either's data.
                d.call('shell', 'am', 'force-stop', PKG+'.test'); d.call('shell', 'am', 'force-stop', PKG)
                self.test('shareAfterRestart')
                self.test('deniedPinPromotion')
                self.test('backgroundShareFailure')
                d.call('shell', 'am', 'force-stop', PKG)
                self.test('unreadShareFailureAfterRestart')
                # Import new files under the existing pin; remove exactly the blob of the first
                # newly imported file from this throwaway server. It now really returns 404.
                blobs = self.tmp/'server'/'blobs'
                before = set(blobs.rglob('*'))
                for filename in ('Cedar-missing-730a.txt', 'Cedar-present-730a.txt'):
                    folder = self.tmp/filename.replace('.txt',''); folder.mkdir()
                    # The phase-3 server packs <64 KiB objects. A single larger chunk exercises
                    # real loss of a loose blob without disabling packfiles for the fixture.
                    body = fixture.BODY.encode()
                    if 'missing' in filename:
                        body += random.Random(7302).randbytes(96 << 10)  # stays loose even with compression
                    (folder/filename).write_bytes(body)
                    self.cli('import', folder, '--to', '/'+fixture.PIN, '--no-thumbs')
                    if 'missing' in filename:
                        created = [p for p in set(blobs.rglob('*'))-before if p.is_file()]
                        assert len(created) == 1, f'expected one new loose blob above the pack threshold, found {created}'
                        size = created[0].stat().st_size
                        assert size > 64 * 1024, f'missing fixture unexpectedly packed ({size} bytes)'
                        # Removing a live, indexed blob is a server I/O fault (500),
                        # not a missing blob (404). Model loss while the server is down.
                        self.stop_server(); created[0].unlink(); self.start_server()
                        req = urllib.request.Request(f'http://127.0.0.1:{self.port}/v1/blobs/{created[0].name}',
                                                     headers={'Authorization': 'Bearer '+self.token})
                        try:
                            with urllib.request.urlopen(req, timeout=15): raise AssertionError('Missing fixture blob is present')
                        except urllib.error.HTTPError as e:
                            assert e.code == 404, f'Expected a missing blob, got HTTP {e.code}'
                        (OUT/'missing-pin-fixture.json').write_text(json.dumps({
                            'looseCiphertextBytes': size, 'statusAfterOfflineRemoval': 404,
                        }, indent=2) + '\n')
                self.test('missingPinDoesNotBlockOthers')
                # Create the marker before rotation, without launching the phone. The old token
                # cannot fetch it. Seeing it after editing the connection proves the new token works.
                marker = self.tmp/'token-marker'; marker.mkdir()
                (marker/'Cedar-token-730a.txt').write_text(fixture.BODY)
                self.cli('import', marker)
                self.stop_server(); (self.tmp/'token').write_text(self.new_token+'\n'); self.start_server()
                self.test('changeTokenKeepsPins')
                # The writer also needs the replacement bearer for this post-rotation import.
                import ssync_ffi
                state = str(self.tmp/'state'); writer = ssync_ffi.Vault.open(state, state)
                writer.unlock_with_password(self.new)
                writer.configure(self.writer_url, self.new_token, fixture.WRITER)
                writer.lock(); del writer
                periodic = self.tmp/'periodic'; periodic.mkdir()
                (periodic/'Cedar-periodic-730a.txt').write_text(fixture.BODY)
                self.cli('import', periodic, '--to', '/'+fixture.PIN, '--no-thumbs')
                self.test('periodicSyncDownloadsNewPin')
                delta = self.tmp/'popped-sync'; delta.mkdir()
                (delta/fixture.PIN_DELTA).write_text(fixture.BODY)
                self.cli('import', delta, '--to', '/'+fixture.PAGES)
                self.test('leavingBrowserDuringSyncStillSchedulesChangedPins')
            d.call('shell','am','force-stop', PKG); d.scan('final', self.needles, self.raw_key, self.media)
            if rotation_error is None:
                self.test('forgetClearsInstallationNotices')
                self.args.update(token=self.new_token, password=self.new)
                self.test('lateSuccessCannotRunPinsForTheNextInstallation')
                self.test('currentSchedulingFailureAfterForgetReachesCurrentControls')
                self.test('onlyTheLiveQueueCanPublishAfterRepeatedReplacement')
                self.test('lockFromRecreatedWindowIsNotIgnored')
                self.test('wrongPasswordStillReachesWindowRecreatedDuringUnlock')
                self.test('passwordRequiredAfterRestart')
                self.test('forgetDoesNotEraseANoticePublishedBetweenApprovalAndReset')
                # The confirmation was superseded, so the warning remains on a locked phone.
                self.test('passwordRequiredAfterRestart')
                self.test('aReadQueuedByAnOldWindowCannotClearTheNewPauseStatus')
                self.test('forgetConfirmationListsOutstandingDownloadNotice')
                # The notification check leaves the phone explicitly locked.
                self.test('passwordRequiredAfterRestart')
                self.test('latePromotionDenialCannotNotifyForAForgottenInstallation')
                self.test('aForgottenOpenErrorIsNotRenderedOnFreshSetup')
                self.test('lateSuccessCannotRunPinsForTheNextInstallation')  # leaves a configured, unlocked vault
                self.test('approvedNoticeIsRemovedEvenIfTheLanguageChangesDuringReset')
                self.test('lateSuccessCannotRunPinsForTheNextInstallation')
                for mode in ('Worker', 'Foreground'):
                    probe = self.tmp/mode; probe.mkdir(); (probe/(mode+'FaultProbe.txt')).write_text(fixture.BODY)
                    self.cli('import', probe)
                    self.test(mode.lower()+'SyncDespiteCacheFault')
                self.test('retryConfirmedCleanup')
                self.test('lateSuccessCannotRunPinsForTheNextInstallation')
                self.test('stopAfterNativeForget', committed=True)
                seed = self.tmp/'seed'/'ReviewPinHandoffFolder'; seed.mkdir(parents=True)
                (seed/'seed.txt').write_text(fixture.BODY); self.cli('import', seed.parent)
                self.test('configuringAfterInterruptedForgetDoesNotResurrectInbox')
                d.require_plan_removed()
                self.test('unrelatedChangeDoesNotThrowAwayFullyBufferedVideo')
                self.test('authenticatedReplacementChangesSequenceAndPlayback')
                child = self.tmp/'child'; child.mkdir(); (child/'ReviewPinHandoffChild.txt').write_text(fixture.BODY)
                self.cli('import', child, '--to', '/'+seed.name)
                self.test('stopAtCommittedPinDelta', committed=True)
                self.test('nextBackgroundSyncContinuesAlreadyCommittedPins')
                self.test('admittedConnectionEditCannotReconfigureTheForgottenVault')
                self.test('lateSuccessCannotRunPinsForTheNextInstallation')
                self.test('killConfirmedForgetBeforeReset', committed=True)
                self.test('replayOnlyWhatWasConfirmed')
                d.require_plan_removed()
                self.test('independentFailuresBothReachTheReplacement')
                self.maintenance()
                self.sweep()
            d.log_boundary(logcat, 'after-reboot', 'end')
        finally:
            stop(logcat)
        fingerprint = re.search(r'sessionFingerprint=([0-9a-f]{64})', (OUT/'01-firstRunAndSync.txt').read_text())[1]
        assert hashlib.sha256(self.raw_key).hexdigest() == fingerprint, 'Scan key is not phone key'
        for log in OUT.glob('logcat-*.txt'):
            scan.check_raw_key(log, self.raw_key)
            raw = log.read_bytes(); content = raw.lower()
            if any(n.encode().lower() in content for n in self.needles.read_text().splitlines()):
                raise RuntimeError(f'Secret in app logcat: {log.name}')
            candidates = [bytes.fromhex(v.decode()) for v in re.findall(rb'[0-9a-fA-F]{64}', raw)]
            candidates += [base64.urlsafe_b64decode(v+b'=') for v in re.findall(rb'(?<![A-Za-z0-9+/_-])[A-Za-z0-9+/_-]{43}(?!=?[A-Za-z0-9+/_-])', raw)]
            if any(hashlib.sha256(key).hexdigest() == fingerprint for key in candidates):
                raise RuntimeError(f'Session key in app logcat: {log.name}')
        print('App UID logcat: no fixture, credential or session-key matches', flush=True)
        if rotation_error: raise rotation_error
        if parity_error: raise parity_error
        if phase3_error: raise phase3_error
        assert local_header == new_header, 'phone did not refresh the server header'
        d.install()
        self.test('clearForgetReopenAndConcurrentWorkLeaveNoAdmissionFile', standalone=True)
        d.scan('admission-cleanup', self.needles, self.raw_key, self.media, native_reset=True)


if __name__ == '__main__':
    if not __debug__: raise SystemExit('Python assertions must be enabled')
    if not SCANNER.is_file(): raise SystemExit('w4-scan.py missing (set SSYNC_SCAN)')
    with tempfile.TemporaryDirectory(prefix='ssync-device-') as tmp, contextlib.ExitStack() as cleanup:
        run = Run(Path(tmp), cleanup); run.prepare()
        # Upload-only requires cold readiness; its process-death tests do not
        # exercise or qualify the kernel reboot gates in Run.exercise.
        if os.environ.get('SSYNC_DEVICE_UPLOADS_ONLY') == '1':
            run.phase3_uploads()
        else:
            run.exercise()
    (OUT/'controller-complete').touch()
