"""Checked files in the disposable managed sweep fixture."""
import os
from pathlib import Path

import blake3

RECORD_MAGIC = 'ssync-reservation 2'
MANIFEST_MAGIC = 'ssync-sweep-manifest 2'
RECEIPT_MAGIC = 'ssync-sweep-receipt 1'
RECORD_FIELDS = ('id', 'seq', 'target', 'length', 'generation', 'state',
                 'lease_term_micros', 'grace_term_micros',
                 'created_unix_micros', 'admitted_unix_micros', 'released_unix_micros')


def _digest_line(raw: bytes) -> tuple[list[str], bytes]:
    """Split a checked file the way the server does: trailing `digest <hex>`
    over every preceding byte, file ends on a line."""
    assert raw.endswith(b'\n'), 'checked file does not end on a line'
    body = raw[:-1].rsplit(b'\n', 1)
    assert len(body) == 2 and body[1].startswith(b'digest '), 'missing digest line'
    lines, digest_hex = body[0].decode().splitlines(), body[1][7:].decode()
    assert blake3.blake3(body[0] + b'\n').digest() == bytes.fromhex(digest_hex), \
        'checked-file digest mismatch'
    return lines, bytes.fromhex(digest_hex)


def _fields(lines: list[str], magic: str, keys: tuple[str, ...]) -> dict[str, str]:
    assert lines[0] == magic, f'unknown magic {lines[0]!r}'
    assert len(lines) == len(keys) + 1, f'wrong field count: {len(lines) - 1}'
    out = {}
    for line, key in zip(lines[1:], keys):
        name, value = line.split(' ', 1)
        assert name == key, f'expected {key}, found {name}'
        out[key] = value
    return out


def read_record(path: Path) -> dict[str, str]:
    lines, _ = _digest_line(path.read_bytes())
    return _fields(lines, RECORD_MAGIC, RECORD_FIELDS)


def read_manifest(path: Path) -> dict:
    lines, _ = _digest_line(path.read_bytes())
    header = _fields(lines[:4], MANIFEST_MAGIC, ('manifest', 'sealed_unix_micros', 'entries'))
    entries = []
    for line in lines[4:]:
        parts = line.split(' ')
        assert parts[0] == 'entry' and len(parts) == 5, f'bad manifest entry {line!r}'
        entries.append(dict(zip(('id', 'generation', 'state', 'length'), parts[1:])))
    assert int(header['entries']) == len(entries), 'manifest entry count mismatch'
    return {**header, 'entry_list': entries}


def read_receipt(path: Path) -> dict:
    lines, _ = _digest_line(path.read_bytes())
    header = _fields(lines[:5], RECEIPT_MAGIC,
                     ('manifest', 'request', 'reclaimed_unix_micros', 'entries'))
    entries = []
    for line in lines[5:]:
        parts = line.split(' ')
        assert parts[0] == 'entry' and len(parts) == 5, f'bad receipt entry {line!r}'
        entries.append(dict(zip(('id', 'target', 'length', 'generation'), parts[1:])))
    assert int(header['entries']) == len(entries), 'receipt entry count mismatch'
    return {**header, 'entry_list': entries}


def backdate_abort(path: Path, released_unix_micros: int):
    """Age only an actual producer abort while the disposable server is stopped."""
    rec = read_record(path)
    assert rec['state'] == 'released' and 0 < released_unix_micros < int(rec['released_unix_micros'])
    rec['released_unix_micros'] = str(released_unix_micros)
    body = RECORD_MAGIC + '\n' + ''.join(f'{k} {rec[k]}\n' for k in RECORD_FIELDS)
    tmp = path.with_name('.tmp.' + path.name)
    checked = (body.encode()
               + b'digest ' + blake3.blake3(body.encode()).hexdigest().encode() + b'\n')
    tmp.write_bytes(checked)
    os.replace(tmp, path)
    aged = read_record(path)  # re-read through the checked parser
    assert aged == rec, 'aged record did not re-parse'
    return aged
