import tempfile
import unittest
from pathlib import Path
import scan


class RawKeyTest(unittest.TestCase):
    def test_encoded_private_file_match_between_blocks(self):
        import base64
        key = bytes(reversed(range(224, 256)))
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / 'opaque'
            for encoded in [key.hex().encode(), key.hex().upper().encode(),
                            base64.b64encode(key), base64.urlsafe_b64encode(key).rstrip(b'=')]:
                path.write_bytes(b'x' * (1024 * 1024 - 41) + encoded)
                with self.assertRaisesRegex(RuntimeError, 'session key'):
                    scan.check_raw_key(path, key)

    def test_preview_embedded_in_allowed_work_database(self):
        import sqlite3
        from run import SCANNER
        jpeg = Path('android/app/src/fake/resources/demo/garden.jpg').read_bytes()
        pattern = jpeg[len(jpeg)//2:][:128]
        with tempfile.TemporaryDirectory() as d:
            base = Path(d); snapshot = base/'snapshot'
            db = snapshot/'private/no_backup/androidx.work.workdb'
            db.parent.mkdir(parents=True)
            with sqlite3.connect(db) as conn:
                conn.execute('create table WorkProgress(progress blob)')
                conn.execute('insert into WorkProgress values (?)', (jpeg,))
            needles = base/'needles'; needles.write_text('UniquePrivateName\n')
            with self.assertRaisesRegex(RuntimeError, 'fixture media'):
                scan.scan(SCANNER, snapshot, needles, base/'report', bytes(range(32)), [pattern])

    def test_binary_match_between_blocks(self):
        key = bytes(range(32))
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / 'opaque'
            path.write_bytes(b'x' * (1024 * 1024 - 7) + key + b'y')
            with self.assertRaisesRegex(RuntimeError, 'session key'):
                scan.check_raw_key(path, key)
            path.write_bytes(key[::-1]); scan.check_raw_key(path, key)

    def test_export_store_layout_rejects_staged_payload(self):
        with tempfile.TemporaryDirectory() as d:
            snap = Path(d)
            store = snap / 'private/no_backup/export-staging'
            store.mkdir(parents=True)
            generation = store / 'generation'
            generation.write_bytes(bytes(32))
            record = store / ('a' * 32 + '.exp')
            record.write_bytes(bytes(28))
            scan.validate_layout(snap, [generation, record])
            staged = store / 'stage/job/payload.part'
            staged.parent.mkdir(parents=True)
            staged.write_bytes(b'plaintext')
            with self.assertRaisesRegex(RuntimeError, 'Unexpected file'):
                scan.validate_layout(snap, [staged])
            generation.write_bytes(bytes(31))
            with self.assertRaises(AssertionError):
                scan.validate_layout(snap, [generation])

    def test_validate_layout_settings_and_biometric_prefs(self):
        import base64
        with tempfile.TemporaryDirectory() as d:
            snap = Path(d)
            prefs = snap / 'private/shared_prefs'
            prefs.mkdir(parents=True)
            settings = prefs / 'settings.xml'
            bio = prefs / 'biometric_session.xml'
            ct = base64.b64encode(bytes(48)).decode('ascii')
            iv = base64.b64encode(bytes(12)).decode('ascii')

            settings.write_text(
                '<map>'
                '<long name="min_free" value="1073741824" />'
                '<boolean name="mobile" value="true" />'
                '<boolean name="paused_space" value="false" />'
                '<string name="browser_view_mode">grid</string>'
                '<string name="sort_key">TakenAt</string>'
                '<boolean name="sort_descending" value="true" />'
                '<boolean name="biometric_enabled" value="true" />'
                '<long name="auto_lock_seconds" value="300" />'
                '<long name="max_upload_bps" value="10485760" />'
                '<long name="max_download_bps" value="0" />'
                '</map>'
            )
            bio.write_text(f'<map><string name="ct">{ct}</string><string name="iv">{iv}</string></map>')
            scan.validate_layout(snap, [settings, bio])

            # PrefsSettings also stores browser_view_mode as int 0/1.
            settings.write_text('<map><int name="browser_view_mode" value="1" /></map>')
            scan.validate_layout(snap, [settings])

            # Empty biometric_session.xml after clear() is allowed.
            bio.write_text('<map />')
            scan.validate_layout(snap, [bio])

            # Reject arbitrary/invalid settings values and unknown keys.
            for bad_xml in [
                '<map><string name="browser_view_mode">secret</string></map>',
                '<map><int name="browser_view_mode" value="2" /></map>',
                '<map><string name="sort_key">Unknown</string></map>',
                '<map><long name="auto_lock_seconds" value="-1" /></map>',
                '<map><long name="max_upload_bps" value="-5" /></map>',
                '<map><string name="password">plaintext</string></map>',
            ]:
                settings.write_text(bad_xml)
                with self.assertRaises(AssertionError, msg=bad_xml):
                    scan.validate_layout(snap, [settings])

            # Reject malformed biometric_session.xml (wrong lengths, extra keys, half-written).
            raw32 = base64.b64encode(bytes(32)).decode('ascii')
            for bad_bio in [
                f'<map><string name="ct">{raw32}</string><string name="iv">{iv}</string></map>',
                f'<map><string name="ct">{ct}</string></map>',
                f'<map><string name="ct">{ct}</string><string name="iv">{iv}</string><string name="key">{raw32}</string></map>',
            ]:
                bio.write_text(bad_bio)
                with self.assertRaises(AssertionError, msg=bad_bio):
                    scan.validate_layout(snap, [bio])

            # Reject unexpected shared_prefs file.
            rogue = prefs / 'extra.xml'
            rogue.write_text('<map />')
            with self.assertRaisesRegex(RuntimeError, 'Unexpected file'):
                scan.validate_layout(snap, [rogue])

if __name__ == '__main__':
    unittest.main()
