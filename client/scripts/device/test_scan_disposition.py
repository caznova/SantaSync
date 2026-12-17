import json
import sqlite3
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import scan


def _record(payload, kind=1):
    crc = scan._mask_crc32c(scan._crc32c(bytes([kind]) + payload))
    return crc.to_bytes(4, 'little') + len(payload).to_bytes(2, 'little') + bytes([kind]) + payload


def _write_batch(key, value=b'0::21::0::0::0::0::0::-1::null', *, count=1, tag=1):
    return (b'\x01' + b'\0' * 7 + count.to_bytes(4, 'little') + bytes([tag, len(key)]) + key
            + bytes([len(value)]) + value)


class ScanDispositionTest(unittest.TestCase):
    picked = 'Cedar-safLarge-730a.bin'
    log = 'shared/.transforms/recovery/leveldb-external_primary/000003.log'
    workdb = 'private/no_backup/androidx.work.workdb'

    def _run_scan(self, rel, findings=b'', rc=0, *, needles=None, file_bytes=b'dummy', stderr=b'',
                  footer_edit=lambda s: s, invalid_layout=False, media=()):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            snap = root / 'snapshot-saf-locked'
            target = snap / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(file_bytes)
            needle_path = root / 'needles.txt'
            needle_path.write_text(needles or 'canary-needle\n' + self.picked + '\n', encoding='utf-8')
            count = len(scan.read_needles(needle_path))
            report = root / 'scan-saf-locked.txt'

            def fake_run(cmd, capture_output):
                shard = Path(cmd[2])
                files = [p for p in shard.rglob('*') if p.is_file()]
                out_findings = findings if files else b''
                total = sum(p.stat().st_size for p in files)
                footer = (f'scanned {len(files)} files, {total} bytes, {count} needles '
                          f'under {shard}: {out_findings.count(bytes([10]))} problem(s)\n')
                if files:
                    footer = footer_edit(footer)
                return mock.Mock(returncode=rc if files else 0, stdout=out_findings + footer.encode(),
                                 stderr=stderr if files else b'')

            with mock.patch.object(scan.subprocess, 'run', side_effect=fake_run), \
                 mock.patch.object(scan, 'validate_layout', side_effect=AssertionError(rel) if invalid_layout else None):
                try:
                    scan.scan('scanner.py', snap, needle_path, report, b'\x01' * 32, media,
                              picked_sources={self.picked})
                    raised = False
                except RuntimeError:
                    raised = True
            disposition = json.loads((root / 'scan-saf-locked-disposition.json').read_text())
            raw = report.with_name(report.name + '.raw-private')
            self.assertEqual(raw.stat().st_mode & 0o777, 0o700)
            for stream in raw.iterdir():
                self.assertEqual(stream.stat().st_mode & 0o777, 0o600)
            return (raised, disposition, report.read_text() + json.dumps(disposition),
                    (raw/'0.stdout').read_bytes(), (raw/'0.stderr').read_bytes())

    def test_bundled_scanner(self):
        scanner = Path(__file__).with_name('w4-scan.py')
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / 'snapshot'
            root.mkdir()
            needles = root.parent / 'needles'
            needles.write_bytes(b'FirstMarker\r\n \r\nOtherMarker\n')

            def invoke(code):
                result = scan.subprocess.run([sys.executable, scanner, root, '--needles-file', needles],
                                             capture_output=True, text=True)
                self.assertEqual(result.returncode, code, result.stderr)
                self.assertNotIn('FirstMarker', result.stdout + result.stderr)
                if code != 1:
                    return result.stdout
                self.assertEqual(result.stderr, '')
                return result.stdout

            self.assertEqual(invoke(0), f'scanned 0 files, 0 bytes, 2 needles under {root}: 0 problem(s)\n')
            target = root / 'canary.bin'
            for enc in scan.ENCODINGS:
                marker = ('FIRSTMARKER' if enc == 'utf-8' else 'FirstMarker').encode(enc)
                data = b'x' * (1024 * 1024 - 3) + marker + b'!' + marker
                target.write_bytes(data)
                self.assertEqual(invoke(1), f'CONTENT LEAK: canary.bin contains needle #0 ({enc})\n'
                                 f'scanned 1 files, {len(data)} bytes, 2 needles under {root}: 1 problem(s)\n')
            target.rename(root / 'FirstMarker')
            self.assertIn('PATH LEAK:', invoke(1))
            (root / 'FirstMarker').unlink()
            target.symlink_to(needles)
            invoke(2)
            target.unlink()
            db = root / self.workdb
            db.parent.mkdir(parents=True)
            db.write_bytes(b'SQLite format 3\x00')
            self.assertIn(scan.WORK_DB, invoke(1))
            report = root.parent / 'scan.txt'
            scan.scan(scanner, root, needles, report, b'X' * 32, ())
            db.write_bytes(b'OtherMarker')
            with self.assertRaises(RuntimeError):
                scan.scan(scanner, root, needles, report.with_name('leak.txt'), b'X' * 32, ())

    def _finding(self, rel=None, index=1, encoding='utf-8'):
        return f'CONTENT LEAK: {rel or self.log} contains needle #{index} ({encoding})\n'.encode()

    def _key(self):
        return scan._PICKED_ROOT + self.picked.encode()

    def test_exact_download_key_is_attributable(self):
        raised, disp, _, _, _ = self._run_scan(self.log, self._finding(), 1,
                                                file_bytes=_record(_write_batch(self._key())))
        self.assertFalse(raised)
        self.assertEqual(disp['owner_disposition'], 'OWNER-ACCEPTED/NONBLOCKING')
        self.assertEqual(disp['adjudication'], 'CLEAR')
        self.assertEqual(disp['raw_w4_verdict'], 'NONZERO')

    def test_rejects_synthetic_field_or_marker_and_incomplete_or_malformed_batches(self):
        batch = _write_batch(self._key())
        corrupt = bytearray(_record(batch)); corrupt[0] ^= 1
        for data in (_record(b'\x00_data=' + self._key()), _record(batch, kind=3),
                     corrupt, _record(_write_batch(self._key(), count=2)),
                     _record(_write_batch(self._key(), tag=0)), _record(batch + b'\0'),
                     _record(_write_batch(self._key(), value=b'fake')), _record(batch) + b'x',
                     _record(_write_batch(self._key().replace(b'Download/', b'Download/../Download/')))):
            with self.subTest(data=data):
                raised, disp, _, _, _ = self._run_scan(self.log, self._finding(), 1, file_bytes=data)
                self.assertTrue(raised)
                self.assertEqual(disp['owner_disposition'], 'NONE')

    def test_all_physical_occurrences_must_be_exactly_in_the_selected_path_field(self):
        key = self._key()
        for other in (key.replace(b'Download/', b'Documents/'), key.lower(), key + b'.trailing',
                      key.replace(b'Download/', b'Download/subdir/')):
            second = bytearray(_write_batch(other)); second[0] = 2
            data = _record(_write_batch(key)) + _record(second)
            raised, disp, _, _, _ = self._run_scan(self.log, self._finding(), 1, file_bytes=data)
            self.assertTrue(raised)
            self.assertEqual(disp['owner_disposition'], 'NONE')
        # The match straddles the encoded key length and the untrusted key. A
        # logical-record search restricted to the key would not see it.
        batch = _write_batch(key)
        self.assertFalse(scan.is_attributable_mediaprovider_record(_record(batch), self.log,
                         (bytes([len(key)]) + key).decode(), 'utf-8'))

    def test_table_magic_and_other_recovery_namespaces_do_not_attribute(self):
        for rel in (self.log.removesuffix('.log') + '.ldb', self.log.replace('external_primary', 'ownership')):
            data = _record(_write_batch(self._key())) + bytes.fromhex('57fb808b247547db')
            raised, disp, _, _, _ = self._run_scan(rel, self._finding(rel), 1, file_bytes=data)
            self.assertTrue(raised)
            self.assertEqual(disp['owner_disposition'], 'NONE')

    def test_provider_sqlite_blob_and_sidecars_block_without_values(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'external.db'
            with sqlite3.connect(path) as db:
                db.execute('create table unrelated(bytes blob)')
                db.execute('insert into unrelated values (?)', (self.picked.encode(),))
            forms = [('utf-8', path)]
            for encoding, suffix in zip(scan.ENCODINGS, ('-wal', '-shm', '-journal')):
                sidecar = path.with_name(path.name + suffix)
                sidecar.write_bytes(self.picked.encode(encoding))
                forms.append((encoding, sidecar))
            for encoding, target in forms:
                self.assertEqual(scan.check_unattributed_needles(target, target.name, [self.picked]),
                                 [{'file_id': scan.file_id(target.name), 'needle_index': 0, 'encoding': encoding}])

    def test_provider_exact_unicode_and_ascii_byte_fold_in_all_encodings(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'external.db'
            needle = 'Caf\u00e9-needle'
            for enc in scan.ENCODINGS:
                path.write_bytes(needle.encode(enc))
                self.assertEqual(scan.check_unattributed_needles(path, path.name, [needle])[0]['encoding'], enc)
                path.write_bytes('CAF\u00e9-NEEDLE'.encode(enc))
                hits = scan.check_unattributed_needles(path, path.name, [needle])
                self.assertEqual([hit['encoding'] for hit in hits], [enc])
            path.write_bytes('CAF\u00c9-NEEDLE'.encode())
            self.assertFalse(scan.check_unattributed_needles(path, path.name, [needle]))

    def test_untrusted_encoding_path_and_stderr_are_private(self):
        secret = 'token-super-secret-01'
        for path, enc, stderr in ((secret, secret, b''), (secret, 'utf-8', b''),
                                  (self.log, 'utf-8', secret.encode() + b'\xff\r\n')):
            findings = self._finding(path, 0, enc)
            raised, disp, receipt, stdout, raw_err = self._run_scan(path, findings, 1, needles=secret + '\n',
                                                                    file_bytes=secret.encode(), stderr=stderr)
            self.assertTrue(raised)
            self.assertEqual(disp['raw_shard_exits'][0], 1)
            self.assertNotIn(secret, receipt)
            self.assertTrue(stdout.startswith(findings))
            self.assertEqual(raw_err, stderr)

    def test_shard_coverage_rejects_wrong_file_byte_needle_problem_count_or_root(self):
        for bad in (lambda s: s.replace('1 files', '0 files'), lambda s: s.replace('5 bytes', '0 bytes'),
                    lambda s: s.replace('2 needles', '0 needles'), lambda s: s.replace('0 problem', '1 problem'),
                    lambda s: s.replace('/0:', '/1:'), lambda s: s.rstrip('\n')):
            raised, disp, _, _, _ = self._run_scan(self.log, footer_edit=bad)
            self.assertTrue(raised)
            self.assertEqual(disp['raw_shard_exits'][0], 0)
            self.assertEqual(disp['blocking_findings'][0]['kind'], 'inconsistent_shard')
        self.assertFalse(self._run_scan(self.log, needles='a\r\n\r\n \nb\n')[0])

    def test_shard_exit_stderr_encoding_and_paths_fail_closed(self):
        record = _record(_write_batch(self._key()))
        for rc, findings, stderr in ((2, self._finding(), b''), (0, self._finding(), b''), (1, b'', b''),
                                     (0, b'', b'warning'), (1, b'\xff\n', b''),
                                     (1, self._finding(encoding='utf-16-le'), b''),
                                     (1, self._finding('shared/./' + self.log[7:]), b''),
                                     (1, self._finding(index=8), b''), (1, self._finding() * 2, b'')):
            raised, disp, _, _, _ = self._run_scan(self.log, findings, rc, file_bytes=record, stderr=stderr)
            self.assertTrue(raised)
            self.assertEqual(disp['adjudication'], 'BLOCKED')

    def test_mixed_finding_and_guard_failures_preserve_blockers(self):
        # A different needle can overlap the accepted filename but remains a blocker.
        needle = self.picked.split('-')[1]
        record = _record(_write_batch(self._key()))
        hits = self._finding() + self._finding(index=0)
        raised, disp, receipt, _, _ = self._run_scan(self.log, hits, 1, needles=needle + '\n' + self.picked + '\n',
                                                      file_bytes=record, media=(needle.encode(),), invalid_layout=True)
        self.assertTrue(raised)
        self.assertNotIn(self.picked, receipt)
        self.assertNotIn(needle, receipt)
        self.assertEqual(disp['owner_disposition'], 'OWNER-ACCEPTED/NONBLOCKING')
        self.assertEqual([x['kind'] for x in disp['blocking_findings']],
                         ['unattributed_finding', 'fixture_media', 'invalid_layout'])

    def test_workmanager_magic_policy_requires_magic_and_exact_path(self):
        finding = (scan.WORK_DB + '\n').encode()
        raised, disp, _, _, _ = self._run_scan(self.workdb, finding, 1, file_bytes=b'SQLite format 3\x00')
        self.assertFalse(raised)
        self.assertEqual(disp['workmanager_policy_hits'], 1)
        self.assertTrue(self._run_scan(self.workdb, finding, 1)[0])
        self.assertTrue(self._run_scan(self.workdb + '-wal', finding, 1, file_bytes=b'SQLite format 3\x00')[0])


if __name__ == '__main__':
    unittest.main()
