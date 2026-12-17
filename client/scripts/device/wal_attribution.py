"""Fail-closed SQLite WAL physical field attribution for MediaProvider pulls.

Attributes byte occurrences of a picked SAF source filename inside a pulled
MediaProvider `external.db` / `external.db-wal` ONLY when every occurrence (exact or ASCII
case-folded across UTF-8, UTF-16-LE, and UTF-16-BE) is positively proven to be
an exact UTF-8 `_data` or `_display_name` value of a live committed row in
MediaProvider's `files` table or one of its indexes (including
`sqlite_autoindex_files_*`), backed by both:
  1. Complete WAL header/salt/checksum chain, committed frame survival,
     `db_size` truncation, and physical B-tree/cell/record byte accounting; and
  2. Read-only SQLite validation (`mode=ro&immutable=1`) of the reconstructed
     committed image (`PRAGMA integrity_check`, `PRAGMA encoding`,
     `sqlite_master`, `PRAGMA table_xinfo`, `PRAGMA index_list`,
     `PRAGMA index_xinfo`, and live row verification).

Superseded committed frames require matching, checksummed zero-backfill SHM.
Historical trailing frames additionally require a controller-retained same-run
prior generation, exact overlap and byte-identical replay to the current main.
Live and historical occurrences are never evaluated in each other's contexts.
Everything else fails closed.
"""

from __future__ import annotations

import os
from pathlib import Path
import re
import sqlite3
import stat
import struct
import tempfile

SQLITE_MAGIC = b'SQLite format 3\x00'
WAL_MAGIC_LE = 0x377F0682
WAL_MAGIC_BE = 0x377F0683
WAL_VERSION = 3007000
WAL_HDR = 32
FRAME_HDR = 24
ENCODINGS = ('utf-8', 'utf-16-le', 'utf-16-be')
FILENAME_COLUMNS = ('_data', '_display_name')
# Explicit hostile-input and reconstruction budgets.
MAX_MAIN_BYTES = 32 * 1024 * 1024
MAX_WAL_BYTES = 32 * 1024 * 1024
MAX_RECONSTRUCTED_BYTES = 32 * 1024 * 1024
MAX_DATABASE_PAGES = 8192
MAX_AGGREGATE_RECONSTRUCTION_BYTES = 128 * 1024 * 1024
MAX_COMMIT_STATES = 8
MAX_WAL_FRAMES = 8192
MAX_COMMIT_FRAMES = 1024
MAX_OCCURRENCES = 4096
MAX_CELL_PAYLOAD_BYTES_PROCESSED = 64 * 1024 * 1024
MAX_PAGE_PAYLOAD_MAP_BYTES = 256 * 1024
PICKED_ROOT = b'/storage/emulated/0/Download/'
MEDIASTORE_EXTERNAL_WAL = re.compile(
    r'^data/user(?:_de)?/0/com\.[A-Za-z0-9_.]*providers\.media[A-Za-z0-9_.]*/databases/external\.db-wal$'
)


class FailClosed(Exception):
    """Raised when attribution cannot be positively proven."""


def _varint(data: bytes, pos: int, end: int) -> tuple[int, int]:
    """Decode a SQLite 1..9-byte big-endian varint."""
    value = 0
    for i in range(9):
        if pos >= end:
            raise FailClosed('varint overrun')
        byte = data[pos]
        pos += 1
        if i == 8:
            return (value << 8) | byte, pos
        value = (value << 7) | (byte & 0x7F)
        if byte < 0x80:
            return value, pos
    raise FailClosed('varint overrun')


def _signed64(value: int) -> int:
    return value - (1 << 64) if value & (1 << 63) else value


def _wal_cksum(buf: bytes, s0: int, s1: int, word_order: str) -> tuple[int, int]:
    fmt = '>II' if word_order == '>' else '<II'
    for i in range(0, len(buf), 8):
        x, y = struct.unpack(fmt, buf[i:i + 8])
        s0 = (s0 + x + s1) & 0xFFFFFFFF
        s1 = (s1 + y + s0) & 0xFFFFFFFF
    return s0, s1


def _decode_record_int(st: int, raw: bytes) -> int:
    if st == 8:
        return 0
    if st == 9:
        return 1
    if 1 <= st <= 6:
        return int.from_bytes(raw, 'big', signed=True)
    raise FailClosed(f'non-integer serial type {st}')


def parse_wal(wal: bytes) -> dict:
    """Validate WAL header, salt, cumulative checksums, transactions, and frame survival."""
    if len(wal) > MAX_WAL_BYTES:
        raise FailClosed('wal exceeds size limit')
    if len(wal) < WAL_HDR:
        raise FailClosed('wal shorter than header')
    magic = struct.unpack('>I', wal[0:4])[0]
    if magic == WAL_MAGIC_LE:
        word_order = '<'
    elif magic == WAL_MAGIC_BE:
        word_order = '>'
    else:
        raise FailClosed(f'unsupported wal magic {magic:#x}')
    version = struct.unpack('>I', wal[4:8])[0]
    if version != WAL_VERSION:
        raise FailClosed(f'unsupported wal format version {version}')
    page_size = struct.unpack('>I', wal[8:12])[0]
    if page_size < 512 or page_size > 65536 or page_size & (page_size - 1):
        raise FailClosed(f'unsupported wal page size {page_size}')
    checkpoint_seq = struct.unpack('>I', wal[12:16])[0]
    salt = struct.unpack('>II', wal[16:24])
    stored_ck = struct.unpack('>II', wal[24:32])
    if _wal_cksum(wal[0:24], 0, 0, word_order) != stored_ck:
        raise FailClosed('wal header self-checksum mismatch')

    frame_size = FRAME_HDR + page_size
    n_full, rem = divmod(len(wal) - WAL_HDR, frame_size)
    if n_full > MAX_WAL_FRAMES:
        raise FailClosed('wal frame count exceeds limit')
    if rem != 0:
        raise FailClosed('wal has torn trailing bytes')
    frames = []
    first_invalid = None
    s0, s1 = stored_ck
    for i in range(n_full):
        off = WAL_HDR + i * frame_size
        page_no, db_size, fsalt1, fsalt2, fck1, fck2 = struct.unpack('>IIIIII', wal[off:off + FRAME_HDR])
        s0, s1 = _wal_cksum(wal[off:off + 8], s0, s1, word_order)
        s0, s1 = _wal_cksum(wal[off + FRAME_HDR:off + frame_size], s0, s1, word_order)
        if page_no > MAX_DATABASE_PAGES or page_no > MAX_RECONSTRUCTED_BYTES // page_size:
            raise FailClosed('wal page number exceeds reconstruction limit')
        if db_size > MAX_DATABASE_PAGES or db_size > MAX_RECONSTRUCTED_BYTES // page_size:
            raise FailClosed('wal commit size exceeds reconstruction limit')
        ok = (first_invalid is None and page_no >= 1
              and (fsalt1, fsalt2) == salt and (s0, s1) == (fck1, fck2))
        if not ok and first_invalid is None:
            first_invalid = i
        frames.append({
            'index': i,
            'offset': off,
            'page_no': page_no,
            'db_size': db_size,
            'valid': ok,
            'commit': ok and db_size != 0,
        })
    if first_invalid is None:
        first_invalid = n_full
    commits = [f['index'] for f in frames[:first_invalid] if f['commit']]
    if not commits:
        raise FailClosed('wal has no committed transaction')
    if len(commits) > MAX_COMMIT_FRAMES:
        raise FailClosed('wal commit count exceeds limit')
    last_commit = commits[-1]

    # Map each committed frame to its transaction commit frame and track which
    # frames survive to last_commit without overwrite or db_size truncation.
    tx_commit_for_frame: dict[int, int] = {}
    tx_surviving_frames: set[int] = set()
    surviving_page_frame: dict[int, int] = {}
    tx_start = 0
    for cidx in commits:
        db_size = frames[cidx]['db_size']
        if db_size < 1:
            raise FailClosed('invalid commit db_size')
        tx_page_frame: dict[int, int] = {}
        for idx in range(tx_start, cidx + 1):
            tx_commit_for_frame[idx] = cidx
            tx_page_frame[frames[idx]['page_no']] = idx
        # Only the last frame for a page in its own committed transaction
        # represents that transaction's physical page image. A frame overwritten
        # later in the same transaction cannot prove a committed value.
        tx_surviving_frames.update(tx_page_frame.values())
        surviving_page_frame.update(tx_page_frame)
        for pno in [p for p in surviving_page_frame if p > db_size]:
            del surviving_page_frame[pno]
        tx_start = cidx + 1

    return {
        'magic': magic,
        'word_order': word_order,
        'page_size': page_size,
        'checkpoint_seq': checkpoint_seq,
        'salt': salt,
        'frames': frames,
        'n_frames': n_full,
        'rem_bytes': rem,
        'first_invalid_frame': first_invalid,
        'commit_frames': commits,
        'last_commit_frame': last_commit,
        'tx_commit_for_frame': tx_commit_for_frame,
        'tx_surviving_frames': tx_surviving_frames,
        'surviving_page_frame': surviving_page_frame,
    }


def validate_main_database_image(image: bytes) -> None:
    """Prove the pulled main DB is itself a complete, intact SQLite image.

    The WAL verifier must not treat an arbitrary/replaced base file as trusted
    input merely because replaying selected frames happens to create a valid DB.
    This check is deliberately read-only and runs against these exact bytes.
    """
    if len(image) > MAX_MAIN_BYTES:
        raise FailClosed('main database exceeds size limit')
    hdr = parse_db_header(image)
    if (hdr['n_pages'] > MAX_DATABASE_PAGES or len(image) > MAX_RECONSTRUCTED_BYTES
            or 4 * len(image) > MAX_AGGREGATE_RECONSTRUCTION_BYTES):
        raise FailClosed('main database exceeds reconstruction limit')
    with tempfile.TemporaryDirectory(prefix='.wal-main-proof-') as tmpdir:
        db_path = Path(tmpdir) / 'main.db'
        fd = os.open(db_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, 'wb') as out:
            out.write(image)
        try:
            conn = sqlite3.connect(f'{db_path.as_uri()}?mode=ro&immutable=1', uri=True)
            try:
                if conn.execute('PRAGMA integrity_check').fetchall() != [('ok',)]:
                    raise FailClosed('main database integrity_check failed')
                if conn.execute('PRAGMA encoding').fetchall() != [('UTF-8',)]:
                    raise FailClosed('main database encoding is not UTF-8')
            finally:
                conn.close()
        except sqlite3.Error as exc:
            raise FailClosed(f'main database read-only inspection failed: {exc}') from exc

def parse_db_header(image: bytes) -> dict:
    if len(image) < 100 or image[:16] != SQLITE_MAGIC:
        raise FailClosed('not a SQLite 3 database image')
    page_size = struct.unpack('>H', image[16:18])[0]
    if page_size == 1:
        page_size = 65536
    if page_size < 512 or page_size > 65536 or page_size & (page_size - 1):
        raise FailClosed(f'unsupported db page size {page_size}')
    if len(image) % page_size != 0:
        raise FailClosed('database image size not a page-size multiple')
    reserved = image[20]
    if page_size - reserved < 480:
        raise FailClosed('unsupported reserved-bytes-per-page')
    text_encoding = struct.unpack('>I', image[56:60])[0]
    if text_encoding != 1:
        raise FailClosed(f'unsupported text encoding {text_encoding}')
    return {
        'page_size': page_size,
        'reserved': reserved,
        'usable': page_size - reserved,
        'n_pages': len(image) // page_size,
        'text_encoding': text_encoding,
    }


def reconstruct_at_commit(main: bytes, wal: bytes, wal_info: dict, commit_idx: int) -> bytes:
    """Reconstruct exact DB image at a committed WAL frame with db_size truncation."""
    page_size = wal_info['page_size']
    if len(main) > MAX_MAIN_BYTES:
        raise FailClosed('main database exceeds size limit')
    main_hdr = parse_db_header(main)
    if main_hdr['n_pages'] > MAX_DATABASE_PAGES:
        raise FailClosed('main database page count exceeds limit')
    if main_hdr['page_size'] != page_size:
        raise FailClosed('main db page size differs from wal page size')
    if commit_idx < 0 or commit_idx > wal_info['last_commit_frame']:
        raise FailClosed('commit index out of range')
    if not wal_info['frames'][commit_idx]['commit']:
        raise FailClosed('reconstruction target is not a commit frame')

    target_pages = wal_info['frames'][commit_idx]['db_size']
    if (target_pages < 1 or target_pages > MAX_DATABASE_PAGES
            or target_pages * page_size > MAX_RECONSTRUCTED_BYTES):
        raise FailClosed('reconstructed page count exceeds limit')
    if len(main) > MAX_RECONSTRUCTED_BYTES:
        raise FailClosed('main database exceeds reconstruction limit')
    image = bytearray(main)
    for f in wal_info['frames'][:commit_idx + 1]:
        if not f['valid'] or f['page_no'] < 1:
            raise FailClosed('invalid frame during reconstruction')
        need = f['page_no'] * page_size
        if need > MAX_RECONSTRUCTED_BYTES:
            raise FailClosed('frame expansion exceeds reconstruction limit')
        if len(image) < need:
            image.extend(b'\x00' * (need - len(image)))
        off = f['offset'] + FRAME_HDR
        page_off = (f['page_no'] - 1) * page_size
        image[page_off:page_off + page_size] = wal[off:off + page_size]
        if f['db_size']:
            target_len = f['db_size'] * page_size
            if target_len > MAX_RECONSTRUCTED_BYTES:
                raise FailClosed('commit expansion exceeds reconstruction limit')
            if len(image) < target_len:
                image.extend(b'\x00' * (target_len - len(image)))
            elif len(image) > target_len:
                del image[target_len:]
    return bytes(image)


def parse_record(payload: bytes) -> list[tuple[int, int, int]]:
    """Parse one SQLite record; returns [(serial_type, start, end)]."""
    end = len(payload)
    hdr_size, pos = _varint(payload, 0, end)
    if hdr_size < 1 or hdr_size > end:
        raise FailClosed('bad record header size')
    serials = []
    while pos < hdr_size:
        st, pos = _varint(payload, pos, hdr_size)
        if st in (10, 11):
            raise FailClosed('reserved serial type')
        serials.append(st)
    if pos != hdr_size:
        raise FailClosed('record header misaligned')
    spans = []
    body = hdr_size
    for st in serials:
        if st in (0, 8, 9):
            size = 0
        elif 1 <= st <= 6:
            size = (1, 2, 3, 4, 6, 8)[st - 1]
        elif st == 7:
            size = 8
        elif st >= 12:
            size = (st - 12) // 2 if st % 2 == 0 else (st - 13) // 2
        else:
            raise FailClosed(f'unsupported serial type {st}')
        if body + size > end:
            raise FailClosed('record body overruns payload')
        spans.append((st, body, body + size))
        body += size
    if body != end:
        raise FailClosed('record body length mismatch')
    return spans


def parse_btree_page(image: bytes, hdr: dict, page_no: int) -> tuple[int, list[dict], int | None]:
    """Parse one B-tree page with full overlap checks on cells and freeblocks.

    Returns `(page_type, cells, right_child)`.
    """
    page_size = hdr['page_size']
    usable = hdr['usable']
    if not (1 <= page_no <= hdr['n_pages']):
        raise FailClosed('page number out of bounds')
    base = (page_no - 1) * page_size
    page = image[base:base + page_size]
    if len(page) != page_size:
        raise FailClosed('page past end of image')
    hstart = 100 if page_no == 1 else 0
    ptype = page[hstart]
    if ptype not in (2, 5, 10, 13):
        raise FailClosed(f'not a b-tree page (type {ptype})')
    first_freeblock, n_cells, cell_start, _frag = struct.unpack('>HHHB', page[hstart + 1:hstart + 8])
    if cell_start == 0:
        cell_start = 65536
    hdr_end = hstart + (12 if ptype in (2, 5) else 8)
    right_child = struct.unpack('>I', page[hstart + 8:hstart + 12])[0] if ptype in (2, 5) else None
    ptr_end = hdr_end + 2 * n_cells
    if ptr_end > usable or cell_start < ptr_end or cell_start > usable:
        raise FailClosed('invalid cell content or pointer region')

    local_max = usable - 35 if ptype in (5, 13) else ((usable - 12) * 64 // 255) - 23
    cells = []
    occupied: list[tuple[int, int]] = []
    payload_map_bytes = 0
    for c in range(n_cells):
        (cell_off,) = struct.unpack('>H', page[hdr_end + 2 * c:hdr_end + 2 * c + 2])
        if cell_off < cell_start or cell_off >= usable:
            raise FailClosed('cell offset out of range')
        pos = cell_off
        if ptype == 5:
            if pos + 4 > usable:
                raise FailClosed('table interior cell overruns usable area')
            (child,) = struct.unpack('>I', page[pos:pos + 4])
            _key, pos = _varint(page, pos + 4, usable)
            cells.append({
                'cell_index': c, 'cell_off': cell_off, 'rowid': None, 'type': ptype,
                'child': child, 'payload_len': 0, 'local_len': 0, 'payload_map': {},
            })
            end_of_cell = pos
        else:
            child = None
            if ptype == 2:
                if pos + 4 > usable:
                    raise FailClosed('index interior cell overruns usable area')
                (child,) = struct.unpack('>I', page[pos:pos + 4])
                pos += 4
            payload_len, pos = _varint(page, pos, usable)
            rowid = None
            if ptype == 13:
                rowid, pos = _varint(page, pos, usable)
                rowid = _signed64(rowid)
            local = payload_len
            if payload_len > local_max:
                m = ((usable - 12) * 32 // 255) - 23
                k = m + ((payload_len - m) % (usable - 4))
                local = k if k <= local_max else m
            if pos + local > usable:
                raise FailClosed('cell payload overruns usable area')
            payload_map_bytes += payload_len
            if payload_map_bytes > MAX_PAGE_PAYLOAD_MAP_BYTES:
                raise FailClosed('page payload map budget exceeded')
            payload_map = {j: base + pos + j for j in range(local)}
            if local < payload_len:
                if pos + local + 4 > usable:
                    raise FailClosed('overflow pointer overruns usable area')
                (next_page,) = struct.unpack('>I', page[pos + local:pos + local + 4])
                got = 0
                guard = set()
                while next_page and got < payload_len - local:
                    if next_page in guard or not (1 <= next_page <= hdr['n_pages']):
                        raise FailClosed('bad overflow chain')
                    guard.add(next_page)
                    obase = (next_page - 1) * page_size
                    opage = image[obase:obase + page_size]
                    if len(opage) != page_size:
                        raise FailClosed('overflow page past end of image')
                    (nxt,) = struct.unpack('>I', opage[0:4])
                    take = min(usable - 4, payload_len - local - got)
                    for j in range(take):
                        payload_map[local + got + j] = obase + 4 + j
                    got += take
                    next_page = nxt
                    if next_page and got >= payload_len - local:
                        raise FailClosed('overflow chain longer than payload')
                if got != payload_len - local:
                    raise FailClosed('overflow chain shorter than payload')
            cells.append({
                'cell_index': c, 'cell_off': cell_off, 'rowid': rowid, 'type': ptype,
                'child': child, 'payload_len': payload_len, 'local_len': local,
                'payload_map': payload_map,
            })
            end_of_cell = pos + local + (4 if local < payload_len else 0)
        if end_of_cell > usable:
            raise FailClosed('cell extends past usable area')
        occupied.append((cell_off, end_of_cell))

    # Validate freeblock chain and include freeblocks in overlap checks.
    fb = first_freeblock
    prev_fb = 0
    while fb != 0:
        if fb < cell_start or fb + 4 > usable or fb <= prev_fb:
            raise FailClosed('invalid freeblock offset')
        next_fb, fb_size = struct.unpack('>HH', page[fb:fb + 4])
        if fb_size < 4 or fb + fb_size > usable:
            raise FailClosed('invalid freeblock size')
        occupied.append((fb, fb + fb_size))
        prev_fb = fb
        fb = next_fb

    prev = cell_start
    for lo, hi in sorted(occupied):
        if lo < prev:
            raise FailClosed('overlapping cells or freeblocks')
        prev = hi

    return ptype, cells, right_child


def reachable_pages(image: bytes, hdr: dict, rootpage: int, expected_types: tuple[int, ...]) -> set[int]:
    """Walk one B-tree (including right-most child pointers); fail closed on anomalies."""
    if not (1 <= rootpage <= hdr['n_pages']):
        raise FailClosed('root page outside image')
    pages = set()
    stack = [rootpage]
    while stack:
        page_no = stack.pop()
        if page_no in pages:
            raise FailClosed('b-tree cycle detected')
        ptype, cells, right_child = parse_btree_page(image, hdr, page_no)
        if ptype not in expected_types:
            raise FailClosed(f'unexpected b-tree page type {ptype}')
        pages.add(page_no)
        if ptype in (2, 5):
            if right_child is None or not (1 <= right_child <= hdr['n_pages']):
                raise FailClosed('invalid interior right-child pointer')
            stack.append(right_child)
            for cell in cells:
                child = cell['child']
                if child is None or not (1 <= child <= hdr['n_pages']):
                    raise FailClosed('invalid interior child pointer')
                stack.append(child)
    return pages


def _quote_ident(name: str) -> str:
    return '"' + name.replace('"', '""') + '"'


class _ValidatedCommitState:
    """Read-only SQLite-validated schema and B-tree ownership for one committed image."""

    def __init__(self, image: bytes):
        self.image = image
        self.hdr = parse_db_header(image)
        self._tmpdir = tempfile.TemporaryDirectory(prefix='.wal-attr-')
        db_path = Path(self._tmpdir.name) / 'commit.db'
        fd = os.open(db_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, 'wb') as out:
            out.write(image)
        try:
            self.conn = sqlite3.connect(f'{db_path.as_uri()}?mode=ro&immutable=1', uri=True)
            self._validate_and_load()
        except Exception:
            self.close()
            raise

    def close(self) -> None:
        conn = getattr(self, 'conn', None)
        if conn is not None:
            try:
                conn.close()
            except sqlite3.Error:
                pass
            self.conn = None
        tmpdir = getattr(self, '_tmpdir', None)
        if tmpdir is not None:
            tmpdir.cleanup()
            self._tmpdir = None

    def _validate_and_load(self) -> None:
        try:
            if self.conn.execute('PRAGMA integrity_check').fetchall() != [('ok',)]:
                raise FailClosed('sqlite integrity_check failed')
            if self.conn.execute('PRAGMA encoding').fetchall() != [('UTF-8',)]:
                raise FailClosed('sqlite encoding is not UTF-8')
            tbl_rows = self.conn.execute(
                "SELECT rootpage, sql FROM sqlite_master WHERE type='table' AND name='files'"
            ).fetchall()
            if len(tbl_rows) != 1:
                raise FailClosed('files table missing or ambiguous')
            files_root, files_sql = tbl_rows[0]
            if not isinstance(files_root, int) or files_root < 1 or not isinstance(files_sql, str):
                raise FailClosed('invalid files table metadata')
            if files_sql.lstrip().upper().startswith('CREATE VIRTUAL TABLE'):
                raise FailClosed('virtual files table unsupported')
            # Confirm rowid table (not WITHOUT ROWID).
            self.conn.execute('SELECT _rowid_ FROM "files" LIMIT 0').fetchall()

            xinfo = self.conn.execute('PRAGMA table_xinfo("files")').fetchall()
            if not xinfo:
                raise FailClosed('empty files table_xinfo')
            files_cols: dict[int, str] = {}
            for expected_cid, row in enumerate(xinfo):
                cid, name, _ctype, _notnull, _dflt, _pk, hidden = row
                if cid != expected_cid or hidden != 0 or not isinstance(name, str):
                    raise FailClosed('unsupported hidden/generated or non-contiguous column in files')
                files_cols[cid] = name
            if '_data' not in files_cols.values() or '_display_name' not in files_cols.values():
                raise FailClosed('files table missing _data or _display_name')

            master_indexes: dict[str, int] = {}
            for idx_name, rootpage in self.conn.execute(
                "SELECT name, rootpage FROM sqlite_master WHERE type='index' AND tbl_name='files'"
            ).fetchall():
                if not isinstance(idx_name, str) or not isinstance(rootpage, int) or rootpage < 1:
                    raise FailClosed('invalid index entry in sqlite_master')
                master_indexes[idx_name] = rootpage

            idx_list = self.conn.execute('PRAGMA index_list("files")').fetchall()
            indexes: dict[str, dict] = {}
            for row in idx_list:
                idx_name = row[1]
                partial = row[4]
                if partial != 0:
                    raise FailClosed(f'partial index {idx_name!r} unsupported')
                if idx_name not in master_indexes:
                    raise FailClosed('index_list/sqlite_master mismatch')
                idx_xinfo = self.conn.execute(f'PRAGMA index_xinfo({_quote_ident(idx_name)})').fetchall()
                cols = []
                rowid_positions = []
                for expected_seq, ix in enumerate(idx_xinfo):
                    seqno, cid, col_name, _desc, _coll, key = ix
                    if seqno != expected_seq:
                        raise FailClosed('non-contiguous index_xinfo')
                    cols.append((cid, col_name, key))
                    if cid == -1 and key == 0:
                        rowid_positions.append(seqno)
                if len(rowid_positions) != 1:
                    raise FailClosed(f'index {idx_name!r} lacks unique trailing rowid')
                indexes[idx_name] = {
                    'rootpage': master_indexes[idx_name],
                    'cols': cols,
                    'rowid_seqno': rowid_positions[0],
                }
            if set(indexes) != set(master_indexes):
                raise FailClosed('index_list missing sqlite_master index')
        except sqlite3.Error as exc:
            raise FailClosed(f'sqlite read-only inspection failed: {exc}') from exc

        self.files_root = files_root
        self.files_cols = files_cols
        self.data_col_idx = next(i for i, n in files_cols.items() if n == '_data')
        self.disp_col_idx = next(i for i, n in files_cols.items() if n == '_display_name')
        self.indexes = indexes

        # Build authoritative page -> owner map across files + all files indexes.
        page_owner: dict[int, str] = {}
        for pno in reachable_pages(self.image, self.hdr, files_root, (5, 13)):
            page_owner[pno] = 'files'
        for idx_name, info in indexes.items():
            for pno in reachable_pages(self.image, self.hdr, info['rootpage'], (2, 10)):
                if pno in page_owner:
                    raise FailClosed('ambiguous page reachable from multiple objects')
                page_owner[pno] = idx_name
        self.page_owner = page_owner

    def fetch_files_row(self, rowid: int) -> tuple[str | None, str | None] | None:
        try:
            rows = self.conn.execute(
                'SELECT "_data", "_display_name" FROM "files" WHERE _rowid_ = ?', (rowid,)
            ).fetchall()
        except sqlite3.Error as exc:
            raise FailClosed(f'sqlite row lookup failed: {exc}') from exc
        if len(rows) != 1:
            return None
        return rows[0]


def enumerate_occurrences(data: bytes, needle: str, limit: int = MAX_OCCURRENCES) -> list[dict]:
    """Enumerate all exact and ASCII-byte-folded occurrences across all 3 encodings."""
    out = []
    folded = data.lower()
    for enc in ENCODINGS:
        exact = needle.encode(enc)
        if not exact:
            continue
        seen = set()
        for pat, is_exact in ((exact, True), (exact.lower(), False)):
            hay = data if is_exact else folded
            start = 0
            while True:
                pos = hay.find(pat, start)
                if pos < 0:
                    break
                if pos not in seen:
                    seen.add(pos)
                    if len(out) >= limit:
                        raise FailClosed('occurrence count exceeds limit')
                    out.append({
                        'offset': pos,
                        'encoding': enc,
                        'exact': is_exact,
                        'length': len(pat),
                    })
                start = pos + 1
    out.sort(key=lambda o: (o['offset'], o['encoding']))
    return out


def validate_zero_backfill_shm(shm: bytes, wal: bytes, info: dict) -> None:
    """Bind both native-endian wal-index headers to this exact committed WAL."""
    if len(shm) < 136 or len(shm) > MAX_MAIN_BYTES or shm[:48] != shm[48:96]:
        raise FailClosed('missing or disagreeing SHM headers')
    orders = [order for order in ('<', '>') if struct.unpack_from(order + 'I', shm)[0] == 3007000]
    if len(orders) != 1:
        raise FailClosed('unsupported SHM version')
    order = orders[0]
    if _wal_cksum(shm[:40], 0, 0, order) != struct.unpack_from(order + 'II', shm, 40):
        raise FailClosed('SHM checksum mismatch')
    page_size = struct.unpack_from(order + 'H', shm, 14)[0]
    page_size = 65536 if page_size == 1 else page_size
    mx, pages = struct.unpack_from(order + 'II', shm, 16)
    if (shm[12] != 1 or shm[13] != (info['word_order'] == '>')
            or page_size != info['page_size'] or shm[32:40] != wal[16:24]
            or mx != info['last_commit_frame'] + 1 or mx != info['first_invalid_frame']
            or pages != info['frames'][mx - 1]['db_size']
            or struct.unpack_from(order + 'I', shm, 96)[0] != 0
            or struct.unpack_from(order + 'I', shm, 128)[0] != 0):
        raise FailClosed('SHM WAL identity or zero-backfill mismatch')
    off = info['frames'][mx - 1]['offset']
    if struct.unpack_from(order + 'II', shm, 24) != struct.unpack_from('>II', wal, off + 16):
        raise FailClosed('SHM final frame checksum mismatch')


def prove_prior_continuity(main, wal, info, shm, prior_main, prior_wal, prior_shm):
    """Prove only the trailing generation; never substitute it for live bytes."""
    if any(value is None for value in (shm, prior_main, prior_wal, prior_shm)):
        raise FailClosed('missing same-run prior snapshot')
    if len(prior_main) > MAX_MAIN_BYTES or len(prior_wal) > MAX_WAL_BYTES:
        raise FailClosed('prior snapshot exceeds limits')
    validate_main_database_image(prior_main)
    prior = parse_wal(prior_wal)
    validate_zero_backfill_shm(prior_shm, prior_wal, prior)
    if prior['page_size'] != info['page_size']:
        raise FailClosed('prior page size mismatch')
    stride = FRAME_HDR + info['page_size']
    boundary, end = info['first_invalid_frame'], prior['first_invalid_frame']
    if not 0 < boundary < end <= info['n_frames']:
        raise FailClosed('missing complete prior overlap')
    start_byte, end_byte = WAL_HDR + boundary * stride, WAL_HDR + end * stride
    if prior_wal[start_byte:end_byte] != wal[start_byte:end_byte]:
        raise FailClosed('prior overlap mismatch')
    historical_wal = prior_wal[:start_byte] + wal[start_byte:]
    historical_info = parse_wal(historical_wal)
    # Reserve the same 4x reconstruction budget used by the transaction cache.
    size = max(len(prior_main), max(f['page_no'] for f in historical_info['frames']
                                   if f['valid']) * info['page_size'],
               historical_info['frames'][historical_info['last_commit_frame']]['db_size'] * info['page_size'])
    if 4 * size > MAX_AGGREGATE_RECONSTRUCTION_BYTES:
        raise FailClosed('continuity reconstruction budget exceeded')
    if reconstruct_at_commit(prior_main, historical_wal, historical_info,
                             historical_info['last_commit_frame']) != main:
        raise FailClosed('prior replay does not reproduce exact current main')
    return prior_main, historical_wal, historical_info


def verify_wal_filename_attribution(
    wal_bytes: bytes,
    main_bytes: bytes,
    needle: str,
    picked_root: bytes = PICKED_ROOT,
    prior_wal_bytes: bytes | None = None,
    prior_main_bytes: bytes | None = None,
    shm_bytes: bytes | None = None,
    prior_shm_bytes: bytes | None = None,
) -> tuple[bool, dict]:
    """Verify every occurrence of `needle` in `wal_bytes` is a verified filename field.

    Returns `(accepted, secret_safe_summary)`. Never puts raw needle strings,
    paths, or field values into `secret_safe_summary`.
    """
    summary: dict = {'accepted': False, 'occurrence_count': 0, 'reason': None}

    def reject(reason: str) -> tuple[bool, dict]:
        summary['reason'] = reason
        return False, summary

    try:
        needle_b = needle.encode('utf-8')
    except UnicodeEncodeError:
        return reject('invalid_needle')
    if (not needle_b or b'/' in needle_b or needle_b in (b'.', b'..')
            or any(c < 32 or c == 127 for c in needle_b)):
        return reject('invalid_needle')

    if len(wal_bytes) > MAX_WAL_BYTES:
        return reject('wal exceeds size limit')
    if len(main_bytes) > MAX_MAIN_BYTES:
        return reject('main database exceeds size limit')
    # Standalone calls retain the candidate-in-main rejection. Extensions need
    # checksummed SHM bound to this WAL, with neither completed nor attempted backfill.
    try:
        validate_main_database_image(main_bytes)
    except FailClosed as exc:
        return reject(f'main database physical proof: {exc}')
    try:
        main_occs = enumerate_occurrences(main_bytes, needle)
    except FailClosed:
        return reject('main occurrence count exceeds limit')
    if main_occs:
        if shm_bytes is None:
            return reject('candidate present in main database')
        main_ok, _ = verify_main_filename_attribution(main_bytes, needle)
        if not main_ok:
            return reject('candidate present in main database without physical filename proof')

    try:
        wal_info = parse_wal(wal_bytes)
    except FailClosed as exc:
        return reject(f'wal: {exc}')

    try:
        if shm_bytes is not None:
            validate_zero_backfill_shm(shm_bytes, wal_bytes, wal_info)
    except FailClosed as exc:
        return reject(f'live SHM: {exc}')
    live_info = wal_info
    historical = None

    try:
        occs = enumerate_occurrences(wal_bytes, needle)
    except FailClosed:
        return reject('occurrence count exceeds limit')
    summary['occurrence_count'] = len(occs)
    if not occs:
        return reject('no_occurrences')

    frame_size = FRAME_HDR + wal_info['page_size']
    if any(o['offset'] >= WAL_HDR + live_info['first_invalid_frame'] * frame_size for o in occs):
        if shm_bytes is None:
            return reject('stale_or_invalid_frame')
        try:
            historical = prove_prior_continuity(
                main_bytes, wal_bytes, live_info, shm_bytes,
                prior_main_bytes, prior_wal_bytes, prior_shm_bytes)
        except FailClosed as exc:
            return reject(f'prior continuity: {exc}')
    last_commit = wal_info['last_commit_frame']
    surviving = wal_info['surviving_page_frame']
    tx_commit_map = wal_info['tx_commit_for_frame']
    expect_data = picked_root + needle_b
    expect_data_str = expect_data.decode('utf-8')

    commit_states: dict[tuple[bool, int], _ValidatedCommitState] = {}
    retained_image_bytes = 0
    cell_payload_bytes_processed = 0
    try:
        attribution_main, attribution_wal = main_bytes, wal_bytes
        is_historical = False

        def get_state(cidx: int) -> _ValidatedCommitState:
            nonlocal retained_image_bytes
            key = (is_historical, cidx)
            if key not in commit_states:
                if len(commit_states) >= MAX_COMMIT_STATES:
                    raise FailClosed('commit reconstruction count exceeds limit')
                page_size = wal_info['page_size']
                planned_size = max(
                    len(attribution_main),
                    wal_info['frames'][cidx]['db_size'] * page_size,
                    max(f['page_no'] for f in wal_info['frames'][:cidx + 1]) * page_size,
                )
                # Reserve 4x for reconstruction temporaries, the retained image,
                # and private SQLite backing/caches before any image expansion.
                if retained_image_bytes + 4 * planned_size > MAX_AGGREGATE_RECONSTRUCTION_BYTES:
                    raise FailClosed('aggregate reconstruction budget exceeded')
                img = reconstruct_at_commit(attribution_main, attribution_wal, wal_info, cidx)
                if retained_image_bytes + 4 * len(img) > MAX_AGGREGATE_RECONSTRUCTION_BYTES:
                    raise FailClosed('aggregate reconstruction budget exceeded')
                commit_states[key] = _ValidatedCommitState(img)
                retained_image_bytes += 4 * len(img)
            return commit_states[key]

        # Always validate final committed state at last_commit.
        get_state(last_commit)

        for occ in occs:
            if occ['encoding'] != 'utf-8':
                return reject(f"non_utf8:{occ['encoding']}")
            if not occ['exact']:
                return reject('folded_non_exact')
            off = occ['offset']
            length = occ['length']
            if off < WAL_HDR:
                return reject('inside_wal_header')
            fidx, within = divmod(off - WAL_HDR, frame_size)
            if fidx >= wal_info['n_frames'] or off + length > WAL_HDR + wal_info['n_frames'] * frame_size:
                return reject('torn_trailing_bytes')
            is_historical = fidx >= live_info['first_invalid_frame']
            if is_historical:
                attribution_main, attribution_wal, wal_info = historical
            else:
                attribution_main, attribution_wal, wal_info = main_bytes, wal_bytes, live_info
            last_commit = wal_info['last_commit_frame']
            surviving = wal_info['surviving_page_frame']
            tx_commit_map = wal_info['tx_commit_for_frame']
            frame = wal_info['frames'][fidx]
            if not frame['valid']:
                return reject('stale_or_invalid_frame')
            if fidx > last_commit:
                return reject('uncommitted_frame')
            page_no = frame['page_no']
            if shm_bytes is None and surviving.get(page_no) != fidx:
                return reject('superseded frame without zero-backfill proof')
            if fidx not in wal_info['tx_surviving_frames']:
                return reject('superseded_within_own_transaction')
            if page_no > wal_info['frames'][tx_commit_map[fidx]]['db_size']:
                return reject('truncated_within_own_transaction')
            page_off = within - FRAME_HDR
            if page_off < 0 or page_off + length > wal_info['page_size']:
                return reject('crosses_frame_boundary')

            tx_cidx = tx_commit_map[fidx]
            state = get_state(tx_cidx)
            last_state = get_state(last_commit)
            if page_off + length > state.hdr['usable']:
                return reject('inside_reserved_bytes')
            if page_no == 1 and page_off < 100:
                return reject('inside_db_header')

            owner = state.page_owner.get(page_no)
            if owner is None:
                return reject('page_not_owned_by_files_or_index_in_own_transaction')
            # If a later commit superseded this physical page, it is still
            # attributable only to the exact SQLite-validated transaction that
            # wrote it. The current commit remains integrity-checked above; it
            # need not retain a row which a later transaction legitimately deleted.
            if surviving.get(page_no) == fidx and last_state.page_owner.get(page_no) != owner:
                return reject('page_owner_changed_in_final_commit')

            ptype, cells, _ = parse_btree_page(state.image, state.hdr, page_no)
            base = (page_no - 1) * state.hdr['page_size']
            img_start = base + page_off

            hits = []
            for cell in cells:
                # Only attribute bytes physically stored in this page's local payload.
                local_rev = {cell['payload_map'][j]: j for j in range(cell['local_len'])}
                if all((img_start + k) in local_rev for k in range(length)):
                    ps = [local_rev[img_start + k] for k in range(length)]
                    if ps != list(range(ps[0], ps[0] + length)):
                        return reject('non_contiguous_in_cell')
                    hits.append((cell, ps[0]))
            if len(hits) != 1:
                return reject('not_uniquely_in_cell_payload')
            cell, p_off = hits[0]
            cell_payload_bytes_processed += cell['payload_len']
            if cell_payload_bytes_processed > MAX_CELL_PAYLOAD_BYTES_PROCESSED:
                return reject('aggregate cell payload budget exceeded')

            payload = bytes(state.image[cell['payload_map'][j]] for j in range(cell['payload_len']))
            spans = parse_record(payload)
            matched_fields = [
                (i, st, s, e) for i, (st, s, e) in enumerate(spans)
                if s <= p_off and p_off + length <= e
            ]
            if len(matched_fields) != 1:
                return reject('spans_record_or_header_boundary')
            col_idx, st, s, e = matched_fields[0]
            if st < 13 or st % 2 == 0:
                return reject('non_text_serial_type')
            value = payload[s:e]
            occ_rel = p_off - s

            if owner == 'files':
                if ptype != 13 or cell['rowid'] is None:
                    return reject('unexpected_files_page_type')
                col_name = state.files_cols.get(col_idx)
                if col_name not in FILENAME_COLUMNS or last_state.files_cols.get(col_idx) != col_name:
                    return reject('non_filename_column')
                if col_name == '_data':
                    if value != expect_data or occ_rel != len(picked_root) or occ_rel + length != len(value):
                        return reject('data_value_mismatch')
                else:
                    if value != needle_b or occ_rel != 0 or occ_rel + length != len(value):
                        return reject('display_name_value_mismatch')

                # Physical sibling coherence in the same record.
                if state.data_col_idx >= len(spans) or state.disp_col_idx >= len(spans):
                    return reject('truncated_files_record')
                dst, ds, de = spans[state.data_col_idx]
                if dst < 13 or dst % 2 == 0 or payload[ds:de] != expect_data:
                    return reject('sibling_data_inconsistent')
                nst, ns, ne = spans[state.disp_col_idx]
                if nst == 0:
                    if col_name != '_data':
                        return reject('sibling_display_name_null')
                elif nst < 13 or nst % 2 == 0 or payload[ns:ne] != needle_b:
                    return reject('sibling_display_name_inconsistent')

                # Authoritative SQLite read-only row cross-check at tx_commit and last_commit.
                row_states = (state, last_state) if surviving.get(page_no) == fidx else (state,)
                for check_state in row_states:
                    row = check_state.fetch_files_row(cell['rowid'])
                    if row is None:
                        return reject('row_missing_in_sqlite')
                    db_data, db_disp = row
                    if db_data != expect_data_str:
                        return reject('sqlite_data_mismatch')
                    if col_name == '_display_name':
                        if db_disp != needle:
                            return reject('sqlite_display_name_mismatch')
                    elif db_disp is not None and db_disp != needle:
                        return reject('sqlite_display_name_mismatch')
            else:
                if ptype not in (2, 10):
                    return reject('unexpected_index_page_type')
                idx_info = state.indexes.get(owner)
                last_idx_info = last_state.indexes.get(owner)
                if (idx_info is None or last_idx_info is None
                        or col_idx >= len(idx_info['cols'])
                        or col_idx >= len(last_idx_info['cols'])
                        or idx_info['cols'][col_idx] != last_idx_info['cols'][col_idx]):
                    return reject('index_column_out_of_range')
                cid, col_name, key = idx_info['cols'][col_idx]
                if key != 1 or cid < 0 or col_name not in FILENAME_COLUMNS:
                    return reject('non_filename_index_column')
                if col_name == '_data':
                    if value != expect_data or occ_rel != len(picked_root) or occ_rel + length != len(value):
                        return reject('index_data_value_mismatch')
                else:
                    if value != needle_b or occ_rel != 0 or occ_rel + length != len(value):
                        return reject('index_display_name_value_mismatch')

                rowid_seq = idx_info['rowid_seqno']
                if rowid_seq >= len(spans):
                    return reject('index_record_missing_rowid')
                rst, rs, re_ = spans[rowid_seq]
                rowid = _decode_record_int(rst, payload[rs:re_])

                row_states = (state, last_state) if surviving.get(page_no) == fidx else (state,)
                for check_state in row_states:
                    row = check_state.fetch_files_row(rowid)
                    if row is None:
                        return reject('index_target_row_missing')
                    db_data, db_disp = row
                    if db_data != expect_data_str:
                        return reject('index_target_data_mismatch')
                    if col_name == '_display_name':
                        if db_disp != needle:
                            return reject('index_target_display_name_mismatch')
                    elif db_disp is not None and db_disp != needle:
                        return reject('index_target_display_name_mismatch')

        summary['accepted'] = True
        return True, summary
    except FailClosed as exc:
        return reject(f'fail_closed: {exc}')
    finally:
        for st_obj in commit_states.values():
            st_obj.close()


def _read_bounded_regular(path: Path, limit: int) -> bytes:
    """Read one regular file without following a last-component symlink or overreading."""
    flags = os.O_RDONLY | getattr(os, 'O_NOFOLLOW', 0)
    fd = os.open(path, flags)
    try:
        before = os.fstat(fd)
        if not stat.S_ISREG(before.st_mode) or before.st_size > limit:
            raise OSError('not a bounded regular file')
        chunks = []
        total = 0
        while total <= limit:
            chunk = os.read(fd, min(1024 * 1024, limit + 1 - total))
            if not chunk:
                break
            chunks.append(chunk)
            total += len(chunk)
        after = os.fstat(fd)
        current = path.lstat()
        identity = lambda s: (s.st_dev, s.st_ino, s.st_size, s.st_mtime_ns, s.st_ctime_ns)
        if identity(before) != identity(after) or identity(after) != identity(current):
            raise OSError('snapshot changed during read')
        return b''.join(chunks)
    finally:
        os.close(fd)

def verify_main_filename_attribution(main_bytes: bytes, needle: str) -> tuple[bool, dict]:
    """Prove every candidate occurrence in a main DB is a filename column value."""
    summary = {'accepted': False, 'occurrence_count': 0, 'reason': None}

    def reject(reason: str) -> tuple[bool, dict]:
        summary['reason'] = reason
        return False, summary

    try:
        needle_b = needle.encode('utf-8')
    except UnicodeEncodeError:
        return reject('invalid_needle')
    if not needle_b or b'/' in needle_b or needle_b in (b'.', b'..') or any(c < 32 or c == 127 for c in needle_b):
        return reject('invalid_needle')
    try:
        validate_main_database_image(main_bytes)
        occurrences = enumerate_occurrences(main_bytes, needle, limit=MAX_OCCURRENCES)
    except FailClosed as exc:
        return reject(f'main database physical proof: {exc}')
    summary['occurrence_count'] = len(occurrences)
    if not occurrences:
        return reject('no_occurrences')

    state = None
    payload_bytes = 0
    try:
        if MAX_COMMIT_STATES < 1:
            raise FailClosed('commit reconstruction count exceeds limit')
        state = _ValidatedCommitState(main_bytes)
        expect_data = PICKED_ROOT + needle_b
        expect_data_str = expect_data.decode('utf-8')
        for occ in occurrences:
            if occ['encoding'] != 'utf-8' or not occ['exact']:
                return reject('main occurrence is non-UTF8 or folded')
            off, length = occ['offset'], occ['length']
            page_no, page_off = divmod(off, state.hdr['page_size'])
            page_no += 1
            if page_no == 1 and page_off < 100:
                return reject('main occurrence inside database header')
            if page_off + length > state.hdr['usable']:
                return reject('main occurrence inside reserved bytes or across page')
            owner = state.page_owner.get(page_no)
            if owner is None:
                return reject('main occurrence page not owned by files or index')
            ptype, cells, _ = parse_btree_page(state.image, state.hdr, page_no)
            image_off = (page_no - 1) * state.hdr['page_size'] + page_off
            hits = []
            for cell in cells:
                reverse = {cell['payload_map'][j]: j for j in range(cell['local_len'])}
                positions = [reverse.get(image_off + k) for k in range(length)]
                if None not in positions and positions == list(range(positions[0], positions[0] + length)):
                    hits.append((cell, positions[0]))
            if len(hits) != 1:
                return reject('main occurrence not uniquely in cell payload')
            cell, logical_off = hits[0]
            payload_bytes += cell['payload_len']
            if payload_bytes > MAX_CELL_PAYLOAD_BYTES_PROCESSED:
                return reject('main cell payload budget exceeded')
            payload = bytes(state.image[cell['payload_map'][j]] for j in range(cell['payload_len']))
            spans = parse_record(payload)
            fields = [(i, st, start, end) for i, (st, start, end) in enumerate(spans)
                      if start <= logical_off and logical_off + length <= end]
            if len(fields) != 1:
                return reject('main occurrence crosses record field boundary')
            col_idx, serial, start, end = fields[0]
            if serial < 13 or serial % 2 == 0:
                return reject('main occurrence is not exact text')
            value = payload[start:end]
            value_offset = logical_off - start
            if owner == 'files':
                if ptype != 13 or cell['rowid'] is None:
                    return reject('main files cell has unexpected type')
                col_name = state.files_cols.get(col_idx)
                if col_name not in FILENAME_COLUMNS:
                    return reject('main occurrence is not a filename column')
                if col_name == '_data':
                    if value != expect_data or value_offset != len(PICKED_ROOT) or value_offset + length != len(value):
                        return reject('main data value mismatch')
                elif value != needle_b or value_offset != 0 or value_offset + length != len(value):
                    return reject('main display name value mismatch')
                if state.data_col_idx >= len(spans) or state.disp_col_idx >= len(spans):
                    return reject('main files record lacks filename siblings')
                dst, ds, de = spans[state.data_col_idx]
                nst, ns, ne = spans[state.disp_col_idx]
                if dst < 13 or dst % 2 == 0 or payload[ds:de] != expect_data:
                    return reject('main sibling data mismatch')
                if nst == 0:
                    if col_name != '_data':
                        return reject('main sibling display name is null')
                elif nst < 13 or nst % 2 == 0 or payload[ns:ne] != needle_b:
                    return reject('main sibling display name mismatch')
                row = state.fetch_files_row(cell['rowid'])
            else:
                info = state.indexes.get(owner)
                if ptype not in (2, 10) or info is None or col_idx >= len(info['cols']):
                    return reject('main index metadata mismatch')
                cid, col_name, key = info['cols'][col_idx]
                if key != 1 or cid < 0 or col_name not in FILENAME_COLUMNS:
                    return reject('main index field is not a filename column')
                if col_name == '_data':
                    if value != expect_data or value_offset != len(PICKED_ROOT) or value_offset + length != len(value):
                        return reject('main index data value mismatch')
                elif value != needle_b or value_offset != 0 or value_offset + length != len(value):
                    return reject('main index display name mismatch')
                if info['rowid_seqno'] >= len(spans):
                    return reject('main index record lacks rowid')
                rst, rs, re_ = spans[info['rowid_seqno']]
                rowid = _decode_record_int(rst, payload[rs:re_])
                row = state.fetch_files_row(rowid)
            if row is None:
                return reject('main physical cell has no live SQLite row')
            db_data, db_disp = row
            if db_data != expect_data_str or (db_disp is not None and db_disp != needle):
                return reject('main SQLite row filename mismatch')
        summary['accepted'] = True
        return True, summary
    except FailClosed as exc:
        return reject(f'main physical field proof: {exc}')
    finally:
        if state is not None:
            state.close()

def is_attributable_mediaprovider_main(main_path: Path, rel: str, needle: str, encoding: str) -> bool:
    """Fail-closed filename-field proof for pulled MediaProvider external.db."""
    if encoding != 'utf-8' or not MEDIASTORE_EXTERNAL_WAL.fullmatch(rel + '-wal'):
        return False
    if main_path.is_symlink() or not main_path.is_file():
        return False
    try:
        main_bytes = _read_bounded_regular(main_path, MAX_MAIN_BYTES)
        if len(main_bytes) > MAX_MAIN_BYTES:
            return False
    except OSError:
        return False
    accepted, _ = verify_main_filename_attribution(main_bytes, needle)
    return accepted

def is_attributable_mediaprovider_wal(
    wal_path: Path, rel: str, needle: str, encoding: str,
    prior_wal_path: Path | None = None,
) -> bool:
    """Controller entry point: fail-closed check for pulled MediaProvider external.db-wal."""
    if encoding != 'utf-8' or not MEDIASTORE_EXTERNAL_WAL.fullmatch(rel):
        return False
    if wal_path.is_symlink() or not wal_path.is_file():
        return False
    main_path = wal_path.with_name('external.db')
    if main_path.is_symlink() or not main_path.is_file():
        return False
    try:
        # Bounded no-follow reads close both symlink-swap and allocation races.
        wal_bytes = _read_bounded_regular(wal_path, MAX_WAL_BYTES)
        main_bytes = _read_bounded_regular(main_path, MAX_MAIN_BYTES)
        shm_path = wal_path.with_name('external.db-shm')
        shm_bytes = _read_bounded_regular(shm_path, MAX_MAIN_BYTES) if shm_path.exists() or shm_path.is_symlink() else None
        prior_wal_bytes = prior_main_bytes = prior_shm_bytes = None
        if prior_wal_path is not None:
            prior_wal_bytes = _read_bounded_regular(prior_wal_path, MAX_WAL_BYTES)
            prior_main_bytes = _read_bounded_regular(prior_wal_path.with_name('external.db'), MAX_MAIN_BYTES)
            prior_shm_bytes = _read_bounded_regular(prior_wal_path.with_name('external.db-shm'), MAX_MAIN_BYTES)
        if len(wal_bytes) > MAX_WAL_BYTES or len(main_bytes) > MAX_MAIN_BYTES:
            return False
    except OSError:
        return False
    accepted, _ = verify_wal_filename_attribution(
        wal_bytes, main_bytes, needle, shm_bytes=shm_bytes,
        prior_wal_bytes=prior_wal_bytes, prior_main_bytes=prior_main_bytes,
        prior_shm_bytes=prior_shm_bytes,
    )
    return accepted
