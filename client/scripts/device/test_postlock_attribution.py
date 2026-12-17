"""Physical proof regressions, using real SQLite reset/checkpoint generations."""
from pathlib import Path
import sqlite3
import struct
import tempfile
import unittest
from unittest import mock

import test_wal_attribution as fixtures
import wal_attribution as w


class PostlockAttributionTests(unittest.TestCase):
    name = 'Cedar-safLarge-730a.bin'

    def snapshots(self, root, *, bad_title=False):
        path = root / 'external.db'
        c = sqlite3.connect(path)
        c.execute('PRAGMA journal_mode=WAL')
        c.execute('PRAGMA wal_autocheckpoint=0')
        c.executescript(fixtures.MEDIA_SCHEMA)
        c.execute('PRAGMA wal_checkpoint(TRUNCATE)')
        def snapshot():
            return tuple(Path(str(path) + suffix).read_bytes() for suffix in ('', '-wal', '-shm'))
        c.execute('INSERT INTO files(_data,_display_name,title) VALUES (?,?,?)',
                  ((w.PICKED_ROOT + self.name.encode()).decode(), self.name,
                   self.name if bad_title else 'a'))
        c.commit()
        for title in ('b', self.name if bad_title else 'c', 'd'):
            c.execute('UPDATE files SET title=?', (title,))
            c.commit()
        prior = snapshot()
        c.execute('UPDATE files SET title=?', ('e',))
        c.commit()
        c.execute('PRAGMA wal_checkpoint(RESTART)')
        c.execute('UPDATE files SET title=?', ('f',))
        c.commit()
        current = snapshot()
        c.close()
        return prior, current

    def verify(self, prior, current):
        pm, pw, ps = prior
        m, wal, shm = current
        return w.verify_wal_filename_attribution(
            wal, m, self.name, shm_bytes=shm,
            prior_main_bytes=pm, prior_wal_bytes=pw, prior_shm_bytes=ps)

    def test_exact_history_and_main_with_negative_controls(self):
        with tempfile.TemporaryDirectory() as tmp:
            prior, current = self.snapshots(Path(tmp))
            ok, summary = self.verify(prior, current)
            self.assertTrue(ok, summary)
            self.assertEqual(summary['occurrence_count'], len(w.enumerate_occurrences(current[1], self.name)))
            self.assertTrue(w.verify_main_filename_attribution(current[0], self.name)[0])
            # Missing prior, wrong prior generation, mixed live/prior SHM all block.
            self.assertFalse(w.verify_wal_filename_attribution(
                current[1], current[0], self.name, shm_bytes=current[2])[0])
            self.assertFalse(self.verify(current, current)[0])
            self.assertFalse(self.verify(prior, (current[0], current[1], prior[2]))[0])
            for side, index, offset in [('prior', 1, 32 + 24), ('current', 0, 100),
                                        ('current', 1, 32 + 24), ('prior', 2, 96),
                                        ('current', 2, 96), ('current', 2, 48)]:
                with self.subTest(side=side, index=index, offset=offset):
                    values = list(prior if side == 'prior' else current)
                    bad = bytearray(values[index]); bad[offset] ^= 1
                    values[index] = bytes(bad)
                    self.assertFalse(self.verify(tuple(values) if side == 'prior' else prior,
                                                 tuple(values) if side == 'current' else current)[0])
            # Mutate the overlap even if its frame does not contain a needle.
            info = w.parse_wal(current[1])
            offset = w.WAL_HDR + info['first_invalid_frame'] * (w.FRAME_HDR + info['page_size']) + 24
            bad = bytearray(current[1]); bad[offset] ^= 1
            self.assertFalse(self.verify(prior, (current[0], bytes(bad), current[2]))[0])
            # File entry points never follow replaced/symlinked DBs or sidecars.
            main_path = Path(tmp) / 'copy.db'
            main_path.write_bytes(current[0])
            self.assertTrue(w.is_attributable_mediaprovider_main(
                main_path, fixtures.EXT_DB_REL, self.name, 'utf-8'))
            self.assertFalse(w.is_attributable_mediaprovider_main(
                main_path, fixtures.EXT_DB_REL.replace('external.db', 'internal.db'), self.name, 'utf-8'))
            link = Path(tmp) / 'link.db'
            link.symlink_to(main_path)
            self.assertFalse(w.is_attributable_mediaprovider_main(
                link, fixtures.EXT_DB_REL, self.name, 'utf-8'))
            with mock.patch.object(w, 'MAX_OCCURRENCES', 1):
                self.assertFalse(w.verify_main_filename_attribution(current[0], self.name)[0])
            with mock.patch.object(w, 'MAX_COMMIT_STATES', 0):
                self.assertFalse(w.verify_main_filename_attribution(current[0], self.name)[0])
            with mock.patch.object(w, 'MAX_COMMIT_STATES', 1):
                self.assertFalse(self.verify(prior, current)[0])
            with mock.patch.object(w, 'MAX_AGGREGATE_RECONSTRUCTION_BYTES', 1):
                self.assertFalse(self.verify(prior, current)[0])

    def test_non_filename_historical_transaction_blocks(self):
        with tempfile.TemporaryDirectory() as tmp:
            prior, current = self.snapshots(Path(tmp), bad_title=True)
            self.assertFalse(self.verify(prior, current)[0])

    def test_main_physical_not_filename_search(self):
        for column, value in [('title', self.name), ('extra', self.name.encode()),
                              ('title', self.name.upper()), ('title', self.name.encode('utf-16le'))]:
            with self.subTest(column=column, value_type=type(value).__name__), tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp) / 'external.db'
                c = sqlite3.connect(path)
                c.executescript(fixtures.MEDIA_SCHEMA)
                c.execute('INSERT INTO files(_data,_display_name) VALUES (?,?)',
                          ((w.PICKED_ROOT + self.name.encode()).decode(), self.name))
                c.execute(f'UPDATE files SET {column}=?', (value,))
                c.commit(); c.close()
                self.assertFalse(w.verify_main_filename_attribution(path.read_bytes(), self.name)[0])

    def test_deleted_row_remnants_still_block(self):
        with tempfile.TemporaryDirectory() as tmp:
            def writes(c):
                c.execute('INSERT INTO files(_data,_display_name) VALUES (?,?)',
                          ((w.PICKED_ROOT + self.name.encode()).decode(), self.name))
                c.commit()
                c.execute('DELETE FROM files')
            _, _, main, wal = fixtures._make_wal_db(Path(tmp), fixtures.MEDIA_SCHEMA, wal_ops=writes)
            # Committed historical fields do not exempt remnants in later free space.
            self.assertFalse(w.verify_wal_filename_attribution(wal, main, self.name)[0])
            self.assertFalse(w.verify_wal_filename_attribution(
                wal, main, self.name, shm_bytes=fixtures._shm_for(wal))[0])

    def test_same_transaction_overwrite_is_not_committed_proof(self):
        with tempfile.TemporaryDirectory() as tmp:
            _, _, main, wal = fixtures._make_wal_db(
                Path(tmp), fixtures.MEDIA_SCHEMA,
                wal_ops=lambda c: c.execute('INSERT INTO files(_data,_display_name) VALUES (?,?)',
                    ((w.PICKED_ROOT + self.name.encode()).decode(), self.name)))
            info = w.parse_wal(wal)
            frame = next(f for f in info['frames'] if self.name.encode() in
                         wal[f['offset'] + 24:f['offset'] + 24 + info['page_size']])
            page = wal[frame['offset'] + 24:frame['offset'] + 24 + info['page_size']]
            size = info['frames'][info['last_commit_frame']]['db_size']
            extended = bytearray(fixtures._append_wal_frame(wal, frame['page_no'], size, page))
            struct.pack_into('>I', extended, info['frames'][info['last_commit_frame']]['offset'] + 4, 0)
            extended = fixtures._rechecksum_wal(bytes(extended))
            ok, summary = w.verify_wal_filename_attribution(
                extended, main, self.name, shm_bytes=fixtures._shm_for(extended))
            self.assertFalse(ok)
            self.assertEqual(summary['reason'], 'superseded_within_own_transaction')

    def test_superseded_non_filename_transaction_blocks_with_valid_shm(self):
        with tempfile.TemporaryDirectory() as tmp:
            def writes(c):
                c.execute('INSERT INTO files(_data,_display_name,title) VALUES (?,?,?)',
                          ((w.PICKED_ROOT + self.name.encode()).decode(), self.name, self.name))
                c.commit()
                c.execute('UPDATE files SET title=?', ('x' * len(self.name),))
            _, _, main, wal = fixtures._make_wal_db(Path(tmp), fixtures.MEDIA_SCHEMA, wal_ops=writes)
            self.assertFalse(w.verify_wal_filename_attribution(
                wal, main, self.name, shm_bytes=fixtures._shm_for(wal))[0])


if __name__ == '__main__':
    unittest.main()
