import json
import os
from pathlib import Path
import sqlite3
import struct
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import scan
import wal_attribution as wa


EXT_WAL_REL = 'data/user/0/com.android.providers.media.module/databases/external.db-wal'
EXT_DB_REL = 'data/user/0/com.android.providers.media.module/databases/external.db'
INT_WAL_REL = 'data/user/0/com.android.providers.media.module/databases/internal.db-wal'


def _make_wal_db(root: Path, schema_sql: str, init_ops=None, wal_ops=None, *, page_size: int = 4096,
                 encoding: str = 'UTF-8'):
    """Create a real SQLite DB in WAL mode; keep a clean main DB + active WAL without checkpointing."""
    db_path = root / 'external.db'
    conn = sqlite3.connect(db_path)
    conn.execute(f'PRAGMA encoding = "{encoding}"')
    conn.execute(f'PRAGMA page_size = {page_size}')
    conn.execute('PRAGMA journal_mode = WAL')
    conn.execute('PRAGMA wal_autocheckpoint = 0')
    conn.executescript(schema_sql)
    if init_ops:
        init_ops(conn)
    conn.commit()
    # Checkpoint initial schema/rows into main db so the WAL starts fresh on the next write.
    conn.execute('PRAGMA wal_checkpoint(TRUNCATE)')
    if wal_ops:
        wal_ops(conn)
        conn.commit()
    # Copy bytes while connection is still open so SQLite does NOT checkpoint on close().
    main_bytes = db_path.read_bytes()
    wal_path = root / 'external.db-wal'
    wal_bytes = wal_path.read_bytes() if wal_path.exists() else b''
    conn.close()
    # Restore uncheckpointed snapshot bytes to disk for file-based tests.
    db_path.write_bytes(main_bytes)
    wal_path.write_bytes(wal_bytes)
    shm_path = root / 'external.db-shm'
    if shm_path.exists():
        shm_path.unlink()
    return db_path, wal_path, main_bytes, wal_bytes


def _rechecksum_wal(wal_bytes: bytes, *, word_order: str | None = None) -> bytes:
    """Recompute WAL header and valid frame checksums (optionally converting LE<->BE magic)."""
    buf = bytearray(wal_bytes)
    if word_order is None:
        magic = struct.unpack('>I', buf[0:4])[0]
        word_order = '<' if magic == wa.WAL_MAGIC_LE else '>'
    else:
        magic = wa.WAL_MAGIC_BE if word_order == '>' else wa.WAL_MAGIC_LE
        buf[0:4] = struct.pack('>I', magic)
    page_size = struct.unpack('>I', buf[8:12])[0]
    s0, s1 = wa._wal_cksum(bytes(buf[0:24]), 0, 0, word_order)
    buf[24:32] = struct.pack('>II', s0, s1)
    frame_size = wa.FRAME_HDR + page_size
    n_frames = (len(buf) - wa.WAL_HDR) // frame_size
    for i in range(n_frames):
        off = wa.WAL_HDR + i * frame_size
        s0, s1 = wa._wal_cksum(bytes(buf[off:off + 8]), s0, s1, word_order)
        s0, s1 = wa._wal_cksum(bytes(buf[off + wa.FRAME_HDR:off + frame_size]), s0, s1, word_order)
        buf[off + 16:off + 24] = struct.pack('>II', s0, s1)
    return bytes(buf)


def _append_wal_frame(wal_bytes: bytes, page_no: int, db_size: int, page_data: bytes,
                      *, salt: tuple[int, int] | None = None, valid_cksum: bool = True) -> bytes:
    wi = wa.parse_wal(wal_bytes)
    page_size = wi['page_size']
    assert len(page_data) == page_size
    frame_size = wa.FRAME_HDR + page_size
    # Start checksum from last valid frame (or header if 0 frames).
    if wi['first_invalid_frame'] == 0:
        s0, s1 = struct.unpack('>II', wal_bytes[24:32])
    else:
        last_off = wa.WAL_HDR + (wi['first_invalid_frame'] - 1) * frame_size
        s0, s1 = struct.unpack('>II', wal_bytes[last_off + 16:last_off + 24])
    use_salt = salt if salt is not None else wi['salt']
    hdr8 = struct.pack('>II', page_no, db_size)
    s0, s1 = wa._wal_cksum(hdr8, s0, s1, wi['word_order'])
    s0, s1 = wa._wal_cksum(page_data, s0, s1, wi['word_order'])
    if not valid_cksum:
        s0 ^= 1
    frame = hdr8 + struct.pack('>IIII', use_salt[0], use_salt[1], s0, s1) + page_data
    return wal_bytes + frame


def _shm_for(wal):
    info = wa.parse_wal(wal)
    order = '<'
    hdr = bytearray(48)
    struct.pack_into('<I', hdr, 0, 3007000)
    hdr[12] = 1
    hdr[13] = info['word_order'] == '>'
    struct.pack_into('<HII', hdr, 14, info['page_size'] if info['page_size'] != 65536 else 1,
                     info['last_commit_frame'] + 1, info['frames'][info['last_commit_frame']]['db_size'])
    off = info['frames'][info['last_commit_frame']]['offset']
    struct.pack_into('<II', hdr, 24, *struct.unpack_from('>II', wal, off + 16))
    hdr[32:40] = wal[16:24]
    struct.pack_into('<II', hdr, 40, *wa._wal_cksum(hdr[:40], 0, 0, order))
    return bytes(hdr + hdr + bytes(40))


MEDIA_SCHEMA = """
CREATE TABLE files (
    _id INTEGER PRIMARY KEY AUTOINCREMENT,
    _data TEXT UNIQUE COLLATE NOCASE,
    _display_name TEXT,
    title TEXT,
    extra BLOB
);
CREATE INDEX path_index ON files(_data);
CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT);
"""


class WalAttributionTest(unittest.TestCase):
    picked = 'Cedar-safLarge-730a.bin'
    picked_path = '/storage/emulated/0/Download/Cedar-safLarge-730a.bin'

    def test_positive_autoindex_and_explicit_index_all_4_occurrences(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            db_path, wal_path, main_b, wal_b = _make_wal_db(
                root, MEDIA_SCHEMA,
                wal_ops=lambda c: c.execute(
                    'INSERT INTO files(_data, _display_name, title) VALUES (?, ?, ?)',
                    (self.picked_path, self.picked, 'unrelated-title'),
                ),
            )
            ok, summary = wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)
            self.assertTrue(ok, summary)
            self.assertEqual(summary['occurrence_count'], 4)
            self.assertTrue(wa.is_attributable_mediaprovider_wal(
                wal_path, EXT_WAL_REL, self.picked, 'utf-8'))
            disp = scan.adjudicate_mediastore(
                'saf-killed',
                [(db_path, EXT_DB_REL), (wal_path, EXT_WAL_REL)],
                ['canary-needle', self.picked],
                b'\x02' * 32,
                (),
                picked_sources={self.picked},
            )
            self.assertEqual(disp['adjudication'], 'CLEAR')
            self.assertEqual(disp['owner_disposition'], 'OWNER-ACCEPTED/NONBLOCKING')
            self.assertEqual(disp['blocking_findings'], [])
            self.assertEqual(disp['owner_accepted_findings'], [{
                'file_id': scan.file_id(EXT_WAL_REL),
                'needle_index': 1,
                'encoding': 'utf-8',
            }])
            serialized = json.dumps(disp)
            self.assertNotIn(self.picked, serialized)
            self.assertNotIn('external.db-wal', serialized)
            self.assertNotIn('Download', serialized)

    def test_positive_multilevel_btree_interior_and_rightmost_child(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            def seed(c):
                for i in range(120):
                    p = f'/storage/emulated/0/Download/pad-{i:04d}-' + ('x' * 120)
                    c.execute('INSERT INTO files(_data, _display_name, title) VALUES (?, ?, ?)',
                              (p, f'pad-{i:04d}', 't'))

            # Insert at the very end (highest rowid & lexicographically high) so it lands in right-most child.
            high_name = 'zzz-Cedar-safLarge-730a.bin'
            high_path = '/storage/emulated/0/Download/' + high_name
            _, _, main_b, wal_b = _make_wal_db(
                root, MEDIA_SCHEMA, init_ops=seed,
                wal_ops=lambda c: c.execute(
                    'INSERT INTO files(_data, _display_name, title) VALUES (?, ?, ?)',
                    (high_path, high_name, 't'),
                ),
            )
            ok, summary = wa.verify_wal_filename_attribution(wal_b, main_b, high_name)
            self.assertTrue(ok, summary)
            self.assertGreaterEqual(summary['occurrence_count'], 4)

    def test_positive_big_endian_wal_and_stale_trailing_frames_without_needle(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _, _, main_b, wal_b = _make_wal_db(
                root, MEDIA_SCHEMA,
                wal_ops=lambda c: c.execute(
                    'INSERT INTO files(_data, _display_name, title) VALUES (?, ?, ?)',
                    (self.picked_path, self.picked, 't'),
                ),
            )
            be_wal = _rechecksum_wal(wal_b, word_order='>')
            ok, summary = wa.verify_wal_filename_attribution(be_wal, main_b, self.picked)
            self.assertTrue(ok, summary)
            # Stale trailing frame (different salt) with 0 needle bytes is ignored, matching real WALs.
            stale_wal = _append_wal_frame(wal_b, 2, 0, b'\x00' * 4096, salt=(999, 888), valid_cksum=False)
            ok2, summary2 = wa.verify_wal_filename_attribution(stale_wal, main_b, self.picked)
            self.assertTrue(ok2, summary2)

    def test_positive_surviving_earlier_tx_plus_unrelated_later_tx_and_null_display_name(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            def two_tx(c):
                c.execute('INSERT INTO files(_data, _display_name, title) VALUES (?, ?, ?)',
                          (self.picked_path, None, 't'))
                c.commit()
                c.execute('INSERT INTO notes(body) VALUES (?)', ('other-table-commit',))

            _, _, main_b, wal_b = _make_wal_db(root, MEDIA_SCHEMA, wal_ops=two_tx)
            ok, summary = wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)
            self.assertTrue(ok, summary)
            self.assertEqual(summary['occurrence_count'], 3)

    def test_negative_stale_frame_and_uncommitted_frame_and_torn_bytes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _, _, main_b, wal_b = _make_wal_db(
                root, MEDIA_SCHEMA,
                wal_ops=lambda c: c.execute(
                    'INSERT INTO files(_data, _display_name, title) VALUES (?, ?, ?)',
                    (self.picked_path, self.picked, 't'),
                ),
            )
            page_with_needle = self.picked.encode() + b'\x00' * (4096 - len(self.picked))
            # 1) Stale frame (wrong salt) carrying needle bytes.
            stale = _append_wal_frame(wal_b, 2, 0, page_with_needle, salt=(1, 2), valid_cksum=False)
            ok, s = wa.verify_wal_filename_attribution(stale, main_b, self.picked)
            self.assertFalse(ok)
            self.assertEqual(s['reason'], 'stale_or_invalid_frame')

            # 2) Valid checksummed uncommitted frame (db_size=0 after last_commit) carrying needle bytes.
            uncommitted = _append_wal_frame(wal_b, 2, 0, page_with_needle, valid_cksum=True)
            ok, s = wa.verify_wal_filename_attribution(uncommitted, main_b, self.picked)
            self.assertFalse(ok)
            self.assertEqual(s['reason'], 'uncommitted_frame')

            # 3) Torn trailing bytes (with or without needle).
            for tail in (b'\x00' * 17, self.picked.encode()):
                ok, s = wa.verify_wal_filename_attribution(wal_b + tail, main_b, self.picked)
                self.assertFalse(ok)
                self.assertIn('torn trailing bytes', s['reason'])

    def test_positive_superseded_committed_frame_is_bound_to_its_own_transaction(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            def write_then_supersede(c):
                c.execute('INSERT INTO files(_data, _display_name, title) VALUES (?, ?, ?)',
                          (self.picked_path, self.picked, 't'))
                c.commit()
                # Second transaction overwrites the same page(s) in WAL, making tx1 frames superseded.
                c.execute('UPDATE files SET title = ? WHERE _display_name = ?', ('u', self.picked))

            _, _, main_b, wal_b = _make_wal_db(root, MEDIA_SCHEMA, wal_ops=write_then_supersede)
            self.assertFalse(wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)[0])
            shm = _shm_for(wal_b)
            ok, summary = wa.verify_wal_filename_attribution(wal_b, main_b, self.picked, shm_bytes=shm)
            self.assertTrue(ok, summary)
            for offset in (0, 32, 48, 96, 128):
                bad = bytearray(shm)
                bad[offset] ^= 1
                self.assertFalse(wa.verify_wal_filename_attribution(
                    wal_b, main_b, self.picked, shm_bytes=bytes(bad))[0])

    def test_negative_superseded_frame_within_own_transaction(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            def insert_then_delete_without_commit(c):
                c.execute('INSERT INTO files(_data, _display_name, title) VALUES (?, ?, ?)',
                          (self.picked_path, self.picked, 't'))
                c.execute('DELETE FROM files WHERE _display_name = ?', (self.picked,))

            _, _, main_b, wal_b = _make_wal_db(root, MEDIA_SCHEMA, wal_ops=insert_then_delete_without_commit)
            ok, summary = wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)
            self.assertFalse(ok)
            self.assertFalse(summary['accepted'])

    def test_negative_db_size_truncation_rejected(self):
        # 1) Synthetic db_size truncation to 1 page truncates the reconstructed image.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _, _, main_b, wal_b = _make_wal_db(
                root, MEDIA_SCHEMA,
                wal_ops=lambda c: c.execute(
                    'INSERT INTO files(_data, _display_name, title) VALUES (?, ?, ?)',
                    (self.picked_path, self.picked, 't'),
                ),
            )
            wi = wa.parse_wal(wal_b)
            self.assertGreater(wi['frames'][wi['last_commit_frame']]['db_size'], 1)
            trunc_wal = _append_wal_frame(wal_b, 1, 1, main_b[:4096], valid_cksum=True)
            img = wa.reconstruct_at_commit(main_b, trunc_wal, wa.parse_wal(trunc_wal),
                                           wa.parse_wal(trunc_wal)['last_commit_frame'])
            self.assertEqual(len(img), 4096)
            ok, _ = wa.verify_wal_filename_attribution(trunc_wal, main_b, self.picked)
            self.assertFalse(ok)

        # 2) Real SQLite auto_vacuum=FULL truncation: final DB is valid (integrity_check ok),
        #    while the earlier committed page carrying the needle was truncated past db_size.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            db_path = root / 'external.db'
            conn = sqlite3.connect(db_path)
            conn.execute('PRAGMA page_size = 4096')
            conn.execute('PRAGMA auto_vacuum = FULL')
            conn.execute('PRAGMA journal_mode = WAL')
            conn.execute('PRAGMA wal_autocheckpoint = 0')
            conn.executescript(MEDIA_SCHEMA)
            conn.commit()
            conn.execute('PRAGMA wal_checkpoint(TRUNCATE)')
            # Grow DB with filler + picked row, then delete to shrink db_size.
            for i in range(60):
                conn.execute('INSERT INTO notes(body) VALUES (?)', ('z' * 800,))
            conn.execute('INSERT INTO files(_data, _display_name, title) VALUES (?, ?, ?)',
                         (self.picked_path, self.picked, 't'))
            conn.commit()
            conn.execute('DELETE FROM notes')
            conn.execute('DELETE FROM files')
            conn.commit()
            main_b = db_path.read_bytes()
            wal_b = (root / 'external.db-wal').read_bytes()
            conn.close()
            wi = wa.parse_wal(wal_b)
            commit_sizes = [wi['frames'][c]['db_size'] for c in wi['commit_frames']]
            self.assertGreater(max(commit_sizes), commit_sizes[-1])
            ok, s = wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)
            self.assertFalse(ok)
            self.assertFalse(s['accepted'])

    def test_negative_free_space_and_overlap_checks(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _, _, main_b, wal_b = _make_wal_db(
                root, MEDIA_SCHEMA,
                wal_ops=lambda c: c.execute(
                    'INSERT INTO files(_data, _display_name, title) VALUES (?, ?, ?)',
                    (self.picked_path, self.picked, 't'),
                ),
            )
            wi = wa.parse_wal(wal_b)
            # Find the committed WAL frame for files table leaf page and plant needle in unallocated space.
            buf = bytearray(wal_b)
            frame_size = wa.FRAME_HDR + wi['page_size']
            patched = False
            for f in wi['frames'][:wi['last_commit_frame'] + 1]:
                page_off = f['offset'] + wa.FRAME_HDR
                page = buf[page_off:page_off + wi['page_size']]
                if page[0] == 13 and self.picked.encode() in page:
                    cell_start = struct.unpack('>H', page[5:7])[0]
                    # Place needle bytes in unallocated gap between pointer array and cell_start.
                    gap_pos = cell_start - len(self.picked) - 8
                    self.assertGreater(gap_pos, 32)
                    buf[page_off + gap_pos:page_off + gap_pos + len(self.picked)] = self.picked.encode()
                    patched = True
                    break
            self.assertTrue(patched)
            planted = _rechecksum_wal(bytes(buf))
            ok, s = wa.verify_wal_filename_attribution(planted, main_b, self.picked)
            self.assertFalse(ok)
            self.assertEqual(s['reason'], 'not_uniquely_in_cell_payload')

        # Direct B-tree overlap check: overlapping cells fail closed.
        page = bytearray(4096)
        page[0] = 13  # table leaf
        struct.pack_into('>HHHH', page, 1, 0, 2, 4000, 0)
        struct.pack_into('>HH', page, 8, 4000, 4001)  # overlapping cell offsets
        # Minimal valid cell at 4000: payload_len=2, rowid=1, record hdr=2, st=0
        page[4000:4004] = bytes([2, 1, 2, 0])
        page[4001:4005] = bytes([2, 2, 2, 0])
        hdr = {'page_size': 4096, 'reserved': 0, 'usable': 4096, 'n_pages': 2, 'text_encoding': 1}
        with self.assertRaises(wa.FailClosed):
            wa.parse_btree_page(b'\x00' * 4096 + bytes(page), hdr, 2)

    def test_negative_corrupt_header_or_chain_or_magic(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _, _, main_b, wal_b = _make_wal_db(
                root, MEDIA_SCHEMA,
                wal_ops=lambda c: c.execute(
                    'INSERT INTO files(_data, _display_name, title) VALUES (?, ?, ?)',
                    (self.picked_path, self.picked, 't'),
                ),
            )
            bad_hdr = bytearray(wal_b); bad_hdr[24] ^= 1
            self.assertFalse(wa.verify_wal_filename_attribution(bytes(bad_hdr), main_b, self.picked)[0])
            bad_magic = bytearray(wal_b); bad_magic[0:4] = b'\x00\x00\x00\x00'
            self.assertFalse(wa.verify_wal_filename_attribution(bytes(bad_magic), main_b, self.picked)[0])
            bad_frame = bytearray(wal_b); bad_frame[wa.WAL_HDR + 20] ^= 1
            self.assertFalse(wa.verify_wal_filename_attribution(bytes(bad_frame), main_b, self.picked)[0])

    def test_negative_non_filename_wrong_path_sibling_folded_utf16_blob_and_ambiguous(self):
        cases = [
            ('non_filename_col', (self.picked_path, self.picked, self.picked, None)),
            ('wrong_path_prefix', ('/storage/emulated/0/Documents/' + self.picked, self.picked, 't', None)),
            ('wrong_subdir', ('/storage/emulated/0/Download/sub/' + self.picked, self.picked, 't', None)),
            ('sibling_mismatch', (self.picked_path, 'other-name.bin', 't', None)),
            ('folded_case', ('/storage/emulated/0/Download/' + self.picked.lower(), self.picked.lower(), 't', None)),
            ('utf16le_blob', (self.picked_path, self.picked, 't', self.picked.encode('utf-16-le'))),
            ('utf16be_blob', (self.picked_path, self.picked, 't', self.picked.encode('utf-16-be'))),
            ('utf8_blob', (self.picked_path, self.picked, 't', self.picked.encode('utf-8'))),
        ]
        for name, row in cases:
            with self.subTest(case=name), tempfile.TemporaryDirectory() as tmp:
                _, _, main_b, wal_b = _make_wal_db(
                    Path(tmp), MEDIA_SCHEMA,
                    wal_ops=lambda c, r=row: c.execute(
                        'INSERT INTO files(_data, _display_name, title, extra) VALUES (?, ?, ?, ?)', r
                    ),
                )
                ok, summary = wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)
                self.assertFalse(ok, f'{name} should have been rejected: {summary}')

        # Ambiguous substring: another row contains picked as a suffix of a different filename.
        with tempfile.TemporaryDirectory() as tmp:
            def two_rows(c):
                c.execute('INSERT INTO files(_data, _display_name, title) VALUES (?, ?, ?)',
                          (self.picked_path, self.picked, 't'))
                c.execute('INSERT INTO files(_data, _display_name, title) VALUES (?, ?, ?)',
                          ('/storage/emulated/0/Download/pre-' + self.picked, 'pre-' + self.picked, 't'))

            _, _, main_b, wal_b = _make_wal_db(Path(tmp), MEDIA_SCHEMA, wal_ops=two_rows)
            ok, _ = wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)
            self.assertFalse(ok)

    def test_negative_unsupported_schemas_and_encodings(self):
        # 1) WITHOUT ROWID
        without_rowid = """
        CREATE TABLE files (
            _id INTEGER PRIMARY KEY,
            _data TEXT UNIQUE,
            _display_name TEXT
        ) WITHOUT ROWID;
        """
        with tempfile.TemporaryDirectory() as tmp:
            _, _, main_b, wal_b = _make_wal_db(
                Path(tmp), without_rowid,
                wal_ops=lambda c: c.execute(
                    'INSERT INTO files(_id, _data, _display_name) VALUES (1, ?, ?)',
                    (self.picked_path, self.picked),
                ),
            )
            self.assertFalse(wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)[0])

        # 2) Partial index on files
        partial_schema = MEDIA_SCHEMA + "CREATE INDEX part_idx ON files(_data) WHERE _data IS NOT NULL;"
        with tempfile.TemporaryDirectory() as tmp:
            _, _, main_b, wal_b = _make_wal_db(
                Path(tmp), partial_schema,
                wal_ops=lambda c: c.execute(
                    'INSERT INTO files(_data, _display_name, title) VALUES (?, ?, ?)',
                    (self.picked_path, self.picked, 't'),
                ),
            )
            self.assertFalse(wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)[0])

        # 3) UTF-16le database encoding
        with tempfile.TemporaryDirectory() as tmp:
            _, _, main_b, wal_b = _make_wal_db(
                Path(tmp), MEDIA_SCHEMA, encoding='UTF-16le',
                wal_ops=lambda c: c.execute(
                    'INSERT INTO files(_data, _display_name, title) VALUES (?, ?, ?)',
                    (self.picked_path, self.picked, 't'),
                ),
            )
            self.assertFalse(wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)[0])

    def test_negative_path_companion_symlink_and_mixed_guards_secret_safe(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            secret_needle = 'Unpicked-Secret-9999.bin'
            raw_key = b'\xab' * 32
            db_path, wal_path, _, _ = _make_wal_db(
                root, MEDIA_SCHEMA,
                wal_ops=lambda c: (
                    c.execute('INSERT INTO files(_data, _display_name, title) VALUES (?, ?, ?)',
                              (self.picked_path, self.picked, 't')),
                    c.execute('INSERT INTO files(_data, _display_name, title) VALUES (?, ?, ?)',
                              ('/storage/emulated/0/Download/' + secret_needle, secret_needle, 't')),
                ),
            )
            # Wrong relative path (internal.db-wal or external.db) never attributes.
            self.assertFalse(wa.is_attributable_mediaprovider_wal(wal_path, INT_WAL_REL, self.picked, 'utf-8'))
            self.assertFalse(wa.is_attributable_mediaprovider_wal(db_path, EXT_DB_REL, self.picked, 'utf-8'))
            self.assertFalse(wa.is_attributable_mediaprovider_wal(wal_path, EXT_WAL_REL, self.picked, 'utf-16-le'))

            # Mixed: picked needle accepted, unpicked needle still blocks, receipt is secret-safe.
            disp = scan.adjudicate_mediastore(
                'saf-killed',
                [(db_path, EXT_DB_REL), (wal_path, EXT_WAL_REL)],
                [secret_needle, self.picked],
                raw_key,
                (b'fixture-media-bytes',),
                picked_sources={self.picked},
            )
            self.assertEqual(disp['adjudication'], 'BLOCKED')
            self.assertEqual(disp['owner_disposition'], 'OWNER-ACCEPTED/NONBLOCKING')
            self.assertEqual(len(disp['owner_accepted_findings']), 1)
            self.assertEqual(len(disp['blocking_findings']), 1)
            self.assertEqual(disp['blocking_findings'][0]['needle_index'], 0)
            serialized = json.dumps(disp)
            self.assertNotIn(secret_needle, serialized)
            self.assertNotIn(self.picked, serialized)

            # Raw key and fixture media guards remain blocking even when filename is owner-accepted.
            guard_db, guard_wal, _, _ = _make_wal_db(
                root / 'guard', MEDIA_SCHEMA,
                wal_ops=lambda c: (
                    c.execute('INSERT INTO files(_data, _display_name, title, extra) VALUES (?, ?, ?, ?)',
                              (self.picked_path, self.picked, 't', raw_key)),
                ),
            ) if (root / 'guard').mkdir() is None else (None, None, None, None)
            guard_disp = scan.adjudicate_mediastore(
                'saf-killed',
                [(guard_db, EXT_DB_REL), (guard_wal, EXT_WAL_REL)],
                [self.picked],
                raw_key,
                (raw_key[:16],),
                picked_sources={self.picked},
            )
            self.assertEqual(guard_disp['adjudication'], 'BLOCKED')
            self.assertEqual(sorted(b['kind'] for b in guard_disp['blocking_findings'] if 'kind' in b),
                             ['fixture_media', 'raw_key'])
            self.assertNotIn(raw_key.hex(), json.dumps(guard_disp))

            # Missing companion external.db fails closed.
            db_path.unlink()
            self.assertFalse(wa.is_attributable_mediaprovider_wal(wal_path, EXT_WAL_REL, self.picked, 'utf-8'))

            # Symlink external.db-wal fails closed.
            link = root / 'link.db-wal'
            os.symlink(wal_path, link)
            self.assertFalse(wa.is_attributable_mediaprovider_wal(link, EXT_WAL_REL, self.picked, 'utf-8'))


    def test_negative_resource_limits_and_positive_exact_boundaries(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            def two_tx(c):
                c.execute('INSERT INTO files(_data, _display_name, title) VALUES (?, ?, ?)',
                          (self.picked_path, self.picked, 't'))
                c.commit()
                c.execute('INSERT INTO notes(body) VALUES (?)', ('later transaction',))

            db_path, wal_path, main_b, wal_b = _make_wal_db(root, MEDIA_SCHEMA, wal_ops=two_tx)
            # Exact configured input limits remain accepted; one byte above fails closed.
            with mock.patch.object(wa, 'MAX_WAL_BYTES', len(wal_b)):
                ok, summary = wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)
                self.assertTrue(ok, summary)
            with mock.patch.object(wa, 'MAX_WAL_BYTES', len(wal_b) - 1):
                ok, summary = wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)
                self.assertFalse(ok)
                self.assertEqual(summary['reason'], 'wal exceeds size limit')
            with mock.patch.object(wa, 'MAX_MAIN_BYTES', len(main_b)):
                self.assertTrue(wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)[0])
            with mock.patch.object(wa, 'MAX_MAIN_BYTES', len(main_b) - 1):
                ok, summary = wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)
                self.assertFalse(ok)
                self.assertEqual(summary['reason'], 'main database exceeds size limit')

            # The same bounded read path rejects oversized files without loading them whole.
            with mock.patch.object(wa, 'MAX_WAL_BYTES', len(wal_b) - 1):
                self.assertFalse(wa.is_attributable_mediaprovider_wal(
                    wal_path, EXT_WAL_REL, self.picked, 'utf-8'))

            wi = wa.parse_wal(wal_b)
            with mock.patch.object(wa, 'MAX_COMMIT_FRAMES', len(wi['commit_frames'])):
                self.assertEqual(len(wa.parse_wal(wal_b)['commit_frames']), len(wi['commit_frames']))
            with mock.patch.object(wa, 'MAX_COMMIT_FRAMES', len(wi['commit_frames']) - 1):
                with self.assertRaisesRegex(wa.FailClosed, 'commit count exceeds limit'):
                    wa.parse_wal(wal_b)
            with mock.patch.object(wa, 'MAX_WAL_FRAMES', wi['n_frames']):
                self.assertEqual(wa.parse_wal(wal_b)['n_frames'], wi['n_frames'])
            with mock.patch.object(wa, 'MAX_WAL_FRAMES', wi['n_frames'] - 1):
                with self.assertRaisesRegex(wa.FailClosed, 'frame count exceeds limit'):
                    wa.parse_wal(wal_b)
            too_large_page = _append_wal_frame(
                wal_b, wa.MAX_RECONSTRUCTED_BYTES // wi['page_size'] + 1, 0,
                b'\x00' * wi['page_size'], valid_cksum=True)
            with self.assertRaisesRegex(wa.FailClosed, 'page number exceeds reconstruction limit'):
                wa.parse_wal(too_large_page)

            # Exact reconstruction-size, retained-state, and aggregate budgets accept;
            # one unit below each observed bound rejects.
            target_bytes = max(
                [len(main_b)] + [
                    max(f['page_no'] for f in wi['frames'][:cidx + 1]) * wi['page_size']
                    for cidx in wi['commit_frames']
                ] + [f['db_size'] * wi['page_size'] for f in wi['frames'] if f['commit']]
            )
            with mock.patch.object(wa, 'MAX_RECONSTRUCTED_BYTES', target_bytes):
                self.assertTrue(wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)[0])
            with mock.patch.object(wa, 'MAX_RECONSTRUCTED_BYTES', target_bytes - 1):
                self.assertFalse(wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)[0])

            # Retained reconstruction-count and aggregate-image budgets are enforced.
            relevant_states = {wi['last_commit_frame']}
            for occ in wa.enumerate_occurrences(wal_b, self.picked):
                fidx, _ = divmod(occ['offset'] - wa.WAL_HDR, wa.FRAME_HDR + wi['page_size'])
                if fidx in wi['tx_commit_for_frame']:
                    relevant_states.add(wi['tx_commit_for_frame'][fidx])
            with mock.patch.object(wa, 'MAX_COMMIT_STATES', len(relevant_states)):
                self.assertTrue(wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)[0])
            with mock.patch.object(wa, 'MAX_COMMIT_STATES', len(relevant_states) - 1):
                ok, summary = wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)
                self.assertFalse(ok)
                self.assertEqual(summary['reason'], 'fail_closed: commit reconstruction count exceeds limit')
            required_aggregate = sum(
                4 * len(wa.reconstruct_at_commit(main_b, wal_b, wi, cidx))
                for cidx in relevant_states
            )
            with mock.patch.object(wa, 'MAX_AGGREGATE_RECONSTRUCTION_BYTES', required_aggregate):
                self.assertTrue(wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)[0])
            with mock.patch.object(wa, 'MAX_AGGREGATE_RECONSTRUCTION_BYTES', required_aggregate - 1):
                ok, summary = wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)
                self.assertFalse(ok)
                self.assertEqual(summary['reason'], 'fail_closed: aggregate reconstruction budget exceeded')
            with mock.patch.object(wa, 'MAX_CELL_PAYLOAD_BYTES_PROCESSED', 0):
                ok, summary = wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)
                self.assertFalse(ok)
                self.assertEqual(summary['reason'], 'aggregate cell payload budget exceeded')
            with mock.patch.object(wa, 'MAX_PAGE_PAYLOAD_MAP_BYTES', 0):
                ok, summary = wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)
                self.assertFalse(ok)
                self.assertIn('page payload map budget exceeded', summary['reason'])
            with mock.patch.object(wa, 'MAX_RECONSTRUCTED_BYTES', 4096):
                ok, summary = wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)
                self.assertFalse(ok)
                self.assertIn('limit', summary['reason'])

    def test_negative_standalone_passive_checkpoint_backfill_ambiguity(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            db_path = root / 'external.db'
            conn = sqlite3.connect(db_path)
            conn.execute('PRAGMA page_size = 4096')
            conn.execute('PRAGMA journal_mode = WAL')
            conn.execute('PRAGMA wal_autocheckpoint = 0')
            conn.executescript(MEDIA_SCHEMA)
            conn.commit()
            conn.execute('PRAGMA wal_checkpoint(TRUNCATE)')
            conn.execute('INSERT INTO files(_data, _display_name, title) VALUES (?, ?, ?)',
                         (self.picked_path, self.picked, 't'))
            conn.commit()
            conn.execute('ALTER TABLE files RENAME COLUMN _data TO _renamed_data')
            conn.commit()
            checkpoint = conn.execute('PRAGMA wal_checkpoint(PASSIVE)').fetchone()
            self.assertGreater(checkpoint[2], 0)  # nBackfill is nonzero.
            main_b = db_path.read_bytes()
            wal_b = (root / 'external.db-wal').read_bytes()
            conn.close()
            ok, summary = wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)
            self.assertFalse(ok)
            self.assertEqual(summary['reason'], 'candidate present in main database')

    def test_positive_read_only_uri_with_reserved_tmp_path_characters(self):
        with tempfile.TemporaryDirectory() as tmp:
            parent = Path(tmp) / 'tmp #percent% question?'
            parent.mkdir()
            data_root = Path(tmp) / 'fixture'
            data_root.mkdir()
            _, _, main_b, wal_b = _make_wal_db(
                data_root, MEDIA_SCHEMA,
                wal_ops=lambda c: c.execute(
                    'INSERT INTO files(_data, _display_name, title) VALUES (?, ?, ?)',
                    (self.picked_path, self.picked, 't'),
                ),
            )
            old_tempdir = tempfile.tempdir
            try:
                tempfile.tempdir = str(parent)
                ok, summary = wa.verify_wal_filename_attribution(wal_b, main_b, self.picked)
                self.assertTrue(ok, summary)
                self.assertEqual(list(parent.iterdir()), [])
            finally:
                tempfile.tempdir = old_tempdir

    def test_btree_header_fragment_field_uses_one_byte(self):
        page = bytearray(4096)
        page[0] = 13
        struct.pack_into('>HHHB', page, 1, 0, 0, 4096, 7)
        hdr = {'page_size': 4096, 'reserved': 0, 'usable': 4096, 'n_pages': 2, 'text_encoding': 1}
        ptype, cells, child = wa.parse_btree_page(b'\x00' * 4096 + bytes(page), hdr, 2)
        self.assertEqual((ptype, cells, child), (13, [], None))

if __name__ == '__main__':
    unittest.main()
