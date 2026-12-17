"""Run the supplied, unmodified w4 scanner with *all* needles against *all* bytes.

Checking 2,000 UTF-16 names with a scalar search on ~150 MiB is expensive. Partition by file,
not by needle, with hard links on the same volume. Each path and its parent names are preserved.
"""
import concurrent.futures
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import base64
import xml.etree.ElementTree as ET
import wal_attribution


WORK_DB = 'PLAINTEXT FILE: private/no_backup/androidx.work.workdb looks like: unencrypted SQLite database'
# Empty markers observed on the API 36 fixture's shared filesystem during cold boot.
MEDIA_EXCLUSIONS = {
    '.picker_transcoded/.nomedia', '.transforms/.nomedia', 'Android/data/.nomedia', 'Android/obb/.nomedia',
    'Movies/.thumbnails/.nomedia', 'Music/.thumbnails/.nomedia', 'Pictures/.thumbnails/.nomedia',
}


ENCODINGS = ('utf-8', 'utf-16-le', 'utf-16-be')
_LEVELDB_BLOCK_SIZE = 32768
_MEDIA_ROOT = b'/storage/emulated/0/'
_PICKED_ROOT = _MEDIA_ROOT + b'Download/'
_RECOVERY_LOG = re.compile(r'shared/\.transforms/recovery/leveldb-external_primary/[0-9]+\.log')
_SQLITE_MAGIC = b'SQLite format 3\x00'


def _crc32c(data: bytes) -> int:
    crc = 0xFFFFFFFF
    for byte in data:
        crc ^= byte
        for _ in range(8):
            crc = (crc >> 1) ^ 0x82F63B78 if (crc & 1) else (crc >> 1)
    return crc ^ 0xFFFFFFFF


def _mask_crc32c(crc: int) -> int:
    return (((crc >> 15) | (crc << 17)) + 0xA282EAD8) & 0xFFFFFFFF


def read_needles(path):
    # Match the pinned scanner's newline and blank-line handling exactly.
    with path.open(encoding='utf-8') as f:
        return [line.rstrip('\n') for line in f if line.strip()]


def file_id(rel):
    return hashlib.sha256(rel.encode('utf-8', errors='surrogateescape')).hexdigest()


def _needle_occurs(data, folded, needle, encoding, *, fold_utf16=False):
    exact = needle.encode(encoding)
    # W4 folds only UTF-8. Provider DB checks retain the additional fail-closed
    # ASCII byte-fold check in both UTF-16 encodings as well.
    return exact in data or ((encoding == 'utf-8' or fold_utf16) and exact.lower() in folded)


def _length_prefixed(data, pos, end):
    length = 0
    for shift in range(0, 32, 7):
        if pos >= end:
            break
        byte = data[pos]
        pos += 1
        length |= (byte & 0x7f) << shift
        if byte < 0x80:
            if (not shift or byte) and length < 2**32 and pos + length <= end:
                return pos, pos + length
            break
    raise ValueError('invalid WriteBatch slice')


def _valid_recovery_value(value):
    # API 36 BackupIdRow.serialize: dirty, id, favorite, pending, trashed,
    # media type, user ID, owner ID and optional expiration.
    fields = value.split(b'::')
    if len(fields) != 9 or any(fields[i] not in (b'0', b'1') for i in (0, 2, 3, 4)):
        return False
    for i, low, high in ((1, 1, 2**63-1), (5, 0, 2**31-1), (6, 0, 2**31-1),
                         (7, -1, 2**31-1), (8, 0, 2**63-1)):
        if i == 8 and fields[i] == b'null':
            continue
        if not re.fullmatch(rb'(?:0|-?[1-9][0-9]{0,18})', fields[i]) or not low <= int(fields[i]) <= high:
            return False
    return True


def _recovery_path_spans(data):
    # DatabaseBackupAndRecovery stores FileRow.getPath() as the external_primary
    # WriteBatch key and restores it to Files.FileColumns.DATA. Only the observed
    # CRC-checked FULL/PUT format is supported; never infer fields in fragments,
    # tables, tombstones or other unparsed bytes.
    spans = []
    last_sequence = 0
    for block in range(0, len(data), _LEVELDB_BLOCK_SIZE):
        end = min(block + _LEVELDB_BLOCK_SIZE, len(data))
        pos = block
        while end - pos >= 7:
            crc = int.from_bytes(data[pos:pos+4], 'little')
            length = int.from_bytes(data[pos+4:pos+6], 'little')
            start, stop = pos + 7, pos + 7 + length
            if data[pos+6] != 1 or length < 12 or stop > end:
                raise ValueError('unsupported recovery record')
            if _mask_crc32c(_crc32c(data[pos+6:stop])) != crc:
                raise ValueError('invalid recovery checksum')
            sequence = int.from_bytes(data[start:start+8], 'little')
            count = int.from_bytes(data[start+8:start+12], 'little')
            if not count or not last_sequence < sequence <= sequence + count - 1 < 2**56:
                raise ValueError('invalid WriteBatch sequence')
            last_sequence = sequence + count - 1
            cursor = start + 12
            for _ in range(count):
                if cursor >= stop or data[cursor] != 1:
                    raise ValueError('unsupported WriteBatch operation')
                left, right = _length_prefixed(data, cursor + 1, stop)
                value_start, cursor = _length_prefixed(data, right, stop)
                key = data[left:right]
                if (not key.startswith(_MEDIA_ROOT) or any(c < 32 or c == 127 for c in key)
                        or any(part in (b'', b'.', b'..') for part in key[len(_MEDIA_ROOT):].split(b'/'))
                        or not _valid_recovery_value(data[value_start:cursor])):
                    raise ValueError('invalid recovery row')
                key.decode('utf-8')
                if key.startswith(_PICKED_ROOT):
                    spans.append((left + len(_PICKED_ROOT), right))
            if cursor != stop:
                raise ValueError('trailing WriteBatch bytes')
            pos = stop
        if pos != end and (end != block + _LEVELDB_BLOCK_SIZE or any(data[pos:end])):
            raise ValueError('invalid recovery block padding')
    return spans


def is_attributable_mediaprovider_record(data, rel, needle, encoding):
    if encoding != 'utf-8' or not _RECOVERY_LOG.fullmatch(rel):
        return False
    expected = needle.encode(encoding)
    if not expected or b'/' in expected:
        return False
    try:
        spans = _recovery_path_spans(data)
    except ValueError:
        return False
    # Account for all matching physical offsets, including headers and padding.
    attributed = {left for left, right in spans if data[left:right] == expected}
    unverified = data.lower()
    folded = expected.lower()
    pos = unverified.find(folded)
    if pos < 0:
        return False
    while pos >= 0:
        if pos not in attributed:
            return False
        pos = unverified.find(folded, pos + 1)
    return True


def check_unattributed_needles(path, rel, needles):
    # Raw needle detection across UTF-8, UTF-16-LE, and UTF-16-BE (exact and ASCII-folded).
    data = path.read_bytes()
    folded = data.lower()
    identity = file_id(rel)
    return [{'file_id': identity, 'needle_index': index, 'encoding': enc}
            for index, needle in enumerate(needles) for enc in ENCODINGS
            if _needle_occurs(data, folded, needle, enc, fold_utf16=True)]


def adjudicate_mediastore(label, pulled, all_needles, raw_key, media, picked_sources=(), prior_wal_paths=None):
    """Fail-closed disposition for pulled MediaProvider database and sidecar files."""
    picked_set = set(picked_sources)
    prior_wal_paths = prior_wal_paths or {}
    owner_accepted = []
    blocking = []
    for target, rel in pulled:
        if target.is_symlink():
            blocking.append({'kind': 'invalid_layout', 'file_id': file_id(rel)})
            continue
        for finding in check_unattributed_needles(target, rel, all_needles):
            needle = all_needles[finding['needle_index']]
            prior_wal = prior_wal_paths.get(rel)
            attributable = False
            if needle in picked_set and finding['encoding'] == 'utf-8':
                if rel.endswith('/external.db'):
                    attributable = wal_attribution.is_attributable_mediaprovider_main(
                        target, rel, needle, finding['encoding'])
                else:
                    attributable = wal_attribution.is_attributable_mediaprovider_wal(
                        target, rel, needle, finding['encoding'], prior_wal)
            if attributable:
                owner_accepted.append(finding)
            else:
                blocking.append(finding)
        for kind, check in (('fixture_media', lambda: check_patterns(target, media, 'fixture media')),
                            ('raw_key', lambda: check_raw_key(target, raw_key))):
            try:
                check()
            except (RuntimeError, ValueError, OSError):
                blocking.append({'kind': kind, 'file_id': file_id(rel)})
    return {
        'label': label,
        'adjudication': 'BLOCKED' if blocking else 'CLEAR',
        'owner_disposition': 'OWNER-ACCEPTED/NONBLOCKING' if owner_accepted else 'NONE',
        'owner_accepted_findings': owner_accepted,
        'blocking_findings': blocking,
    }


def media_provider_file(rel):
    return rel == '.transforms/.nomedia' or re.fullmatch(
        r'\.transforms/recovery/leveldb-(?:ownership|external_primary|internal)/'
        r'(?:\d+\.(?:log|ldb)|MANIFEST-\d+|CURRENT|LOG(?:\.old)?)', rel) is not None

def validate_layout(snapshot, files, approved=None):
    plan = snapshot/'private/no_backup/forget-pending'
    assert not (plan.parent/'forget-staging').exists()
    if approved is None:
        assert not plan.exists()
    else:
        lines = plan.read_bytes().splitlines(keepends=True)
        assert sorted(lines) == sorted(digest.encode('ascii') + b'\n' for digest in approved)
    for path in files:
        rel = path.relative_to(snapshot).as_posix()
        if path == plan and approved is not None:
            continue
        if rel in ('private/shared_prefs/session.xml',
                   'private/shared_prefs/biometric_session.xml',
                   'private/shared_prefs/settings.xml'):
            root = ET.parse(path).getroot()
            assert root.tag == 'map' and not root.attrib, rel
            seen = set()
            for entry in root:
                key = entry.get('name')
                assert key not in seen and len(entry) == 0, rel
                seen.add(key)
                if rel.endswith('/session.xml') or rel.endswith('/biometric_session.xml'):
                    assert key in ('ct', 'iv') and entry.tag == 'string' and set(entry.attrib) == {'name'}, rel
                    assert isinstance(entry.text, str), rel
                    assert len(base64.b64decode(entry.text, validate=True)) == (48 if key == 'ct' else 12), rel
                elif key == 'unread_share':
                    codes = (entry.text or '').split(',')
                    allowed = {'NotConfigured', 'Locked', 'WrongPassword', 'Network', 'Unauthorized', 'Protocol',
                               'NotFound', 'Invalid', 'Corrupt', 'NoSpace', 'Io', 'Cancelled', 'Erase'}
                    assert entry.tag == 'string' and set(entry.attrib) == {'name'}, rel
                    assert set(codes) <= allowed and len(set(codes)) == len(codes), rel
                elif key == 'browser_view_mode':
                    if entry.tag == 'string':
                        assert set(entry.attrib) == {'name'} and entry.text in ('list', 'grid'), rel
                    else:
                        assert entry.tag == 'int' and set(entry.attrib) == {'name', 'value'} and entry.get('value') in ('0', '1'), rel
                elif key == 'sort_key':
                    assert entry.tag == 'string' and set(entry.attrib) == {'name'} and entry.text in ('Name', 'Mtime', 'Size', 'TakenAt'), rel
                elif key == 'transfer_schedule_windows':
                    assert entry.tag == 'string' and set(entry.attrib) == {'name'}, rel
                    for window in (entry.text or '').split(',') if entry.text else ():
                        assert re.fullmatch(r'\d{1,4}-\d{1,4}', window), rel
                        start, end = map(int, window.split('-'))
                        assert 0 <= start < 1440 and 0 < end <= 1440 and start != end, rel
                else:
                    assert set(entry.attrib) == {'name', 'value'}, rel
                    if key in ('min_free', 'auto_lock_seconds', 'max_upload_bps', 'max_download_bps'):
                        assert entry.tag == 'long' and re.fullmatch(r'\d+', entry.get('value') or '') and int(entry.get('value')) >= 0, rel
                    else:
                        assert (key in ('mobile', 'paused_space', 'sort_descending', 'biometric_enabled', 'transfer_paused', 'transfer_wifi_lan_only')
                                and entry.tag == 'boolean' and entry.get('value') in ('true', 'false')), rel
            if rel.endswith('/session.xml') or rel.endswith('/biometric_session.xml'):
                assert not seen or seen == {'ct', 'iv'}, rel
        elif rel.startswith('shared/') and rel.removeprefix('shared/') in MEDIA_EXCLUSIONS:
            assert path.stat().st_size == 0, rel
        elif rel.startswith('shared/') and media_provider_file(rel.removeprefix('shared/')):
            pass  # MediaProvider metadata is checked non-writable by the app UID before pull
        elif rel in ('private/no_backup/transfer-sources/generation',
                     'private/no_backup/export-staging/generation'):
            assert path.stat().st_size == 32, rel
        elif re.fullmatch(r'private/no_backup/export-staging/[0-9a-f]{32}\.exp', rel):
            assert path.stat().st_size >= 28, rel
        elif re.fullmatch(r'private/no_backup/transfer-sources/(?:[0-9a-f]{64}\.sealed|pending)', rel):
            data = path.read_bytes()
            assert (data.startswith(b'SSTR2') and len(data) >= 33) or (path.name == 'pending' and len(data) <= 32), rel
        elif re.fullmatch(r'private/no_backup/androidx\.work\.workdb(?:-wal|-shm|-journal)?', rel):
            pass
        elif re.fullmatch(r'private/files/vault/(?:header|store\.db(?:-wal|-shm|-journal)?)', rel):
            pass
        elif re.fullmatch(r'private/files/vault/managed/pending\.db(?:-wal|-shm|-journal)?', rel):
            # The §11 sealed-sweep journal: an encrypted store beside the vault
            # holding journaled reclaim identities, keyed to the session key.
            pass
        elif rel in ('private/no_backup/session-locked', 'private/no_backup/vault-cache/.ssync-vault.lock', 'private/files/vault/.ssync-vault.lock',
                     'private/cache/data/user/0/io.acaz.ssync/no_backup/androidx.work.workdb.lck'):
            # Room's process lock for the scheduler database carries no payload.
            assert path.stat().st_size == 0, rel
        elif re.fullmatch(r'private/no_backup/vault-cache/blobs/[0-9a-f]{2}/[0-9a-f]{64}', rel):
            pass
        else:
            raise RuntimeError(f'Unexpected file in app storage: {rel}')


def require_locked_session(snapshot):
    # A force-stop alone is not a Lock. Check the bytes actually pulled, before any restart.
    assert (snapshot/'private/no_backup/session-locked').is_file(), 'Pull has no explicit Lock mark'
    prefs = snapshot/'private/shared_prefs/session.xml'
    assert not prefs.exists() or not list(ET.parse(prefs).getroot()), 'Wrapped session still present'

def check_raw_key(path, key):
    if len(key) != 32: raise ValueError('Invalid scan key')
    patterns = (key, key.hex().encode(), key.hex().upper().encode(),
                base64.b64encode(key).rstrip(b'='), base64.urlsafe_b64encode(key).rstrip(b'='))
    check_patterns(path, patterns, 'session key')

def check_patterns(path, patterns, label):
    if not patterns:
        return
    overlap = max(map(len, patterns)) - 1
    with path.open('rb') as f:
        tail = b''
        while block := f.read(1024 * 1024):
            window = tail + block
            if any(pattern in window for pattern in patterns): raise RuntimeError(f'Found {label} in scan')
            tail = window[-overlap:] if overlap else b''


def archive_scanner(report, checks):
    raw = report.with_name(report.name + '.raw-private')
    raw.mkdir(mode=0o700)
    shards = []
    for i, c in enumerate(checks):
        for stream in ('stdout', 'stderr'):
            path = raw / f'{i}.{stream}'
            fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            with os.fdopen(fd, 'wb') as out:
                out.write(getattr(c, stream))
        shards.append({'index': i, 'exit': c.returncode, 'stderr_present': bool(c.stderr)})
    report.write_text(json.dumps({'raw_private_artifact': raw.name, 'shards': shards}, indent=2) + '\n')


def scan(scanner, snapshot, needles, report, raw_key, media, approved=None, picked_sources=()):
    workers = min(8, os.cpu_count() or 1)
    files = sorted((p for p in snapshot.rglob('*') if p.is_file()), key=lambda p: (-p.stat().st_size, p))
    if any(p.is_symlink() for p in snapshot.rglob('*')):
        raise RuntimeError('Unexpected symlink in pulled data')
    needle_list = read_needles(needles)
    sizes = [0]*workers
    shard_files = [{} for _ in range(workers)]
    with tempfile.TemporaryDirectory(dir=snapshot.parent, prefix='.scan-') as tmp:
        shards = [Path(tmp)/str(i) for i in range(workers)]
        for shard in shards: shard.mkdir()
        for p in files:
            i = min(range(workers), key=sizes.__getitem__)
            rel = p.relative_to(snapshot)
            dest = shards[i]/rel; dest.parent.mkdir(parents=True, exist_ok=True)
            os.link(p, dest); sizes[i] += p.stat().st_size; shard_files[i][rel.as_posix()] = p
        for d in snapshot.rglob('*'):
            if d.is_dir() and not any(d.iterdir()): (shards[0]/d.relative_to(snapshot)).mkdir(parents=True, exist_ok=True)
        def one(shard):
            return subprocess.run([sys.executable, scanner, shard, '--needles-file', needles], capture_output=True)
        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
            checks = list(pool.map(one, shards))
    archive_scanner(report, checks)
    picked_set = set(picked_sources)
    work_db_hits = 0
    owner_accepted = []
    blocking = []
    for shard_index, c in enumerate(checks):
        expected = shard_files[shard_index]
        try:
            *findings, footer, tail = c.stdout.decode('utf-8').split('\n')
        except ValueError:
            findings, footer, tail = [], '', 'invalid'
        expected_footer = (f'scanned {len(expected)} files, {sizes[shard_index]} bytes, {len(needle_list)} needles '
                           f'under {shards[shard_index]}: {len(findings)} problem(s)')
        if (c.stderr or tail or footer != expected_footer or c.returncode != int(bool(findings))):
            blocking.append({'kind': 'inconsistent_shard', 'shard': shard_index,
                             'expected_files': len(expected), 'expected_bytes': sizes[shard_index],
                             'expected_needles': len(needle_list)})
            continue
        seen = set()
        for line in findings:
            finding = {'shard': shard_index}
            if line in seen:
                blocking.append(dict(finding, kind='duplicate_finding'))
                continue
            seen.add(line)
            # The independent WorkManager policy covers only real SQLite magic on
            # that exact file in this shard; any other needle finding still blocks.
            if line == WORK_DB:
                db = expected.get('private/no_backup/androidx.work.workdb')
                if db is not None and db.read_bytes().startswith(_SQLITE_MAGIC):
                    work_db_hits += 1
                    continue
            match = re.fullmatch(r'CONTENT LEAK: (.+) contains needle #([0-9]{1,12}) \(([^)]+)\)', line)
            if match:
                rel, index, enc = match.groups()
                idx = int(index)
                source = expected.get(rel)
                if source is not None:
                    finding['file_id'] = file_id(rel)
                if idx < len(needle_list) and index == str(idx):
                    finding['needle_index'] = idx
                if enc not in ENCODINGS:
                    blocking.append(dict(finding, kind='invalid_encoding'))
                    continue
                finding['encoding'] = enc
                if source is None or 'needle_index' not in finding:
                    blocking.append(dict(finding, kind='unverified_finding'))
                    continue
                data = source.read_bytes()
                needle = needle_list[idx]
                if not _needle_occurs(data, data.lower(), needle, enc):
                    blocking.append(dict(finding, kind='unverified_finding'))
                    continue
                if needle in picked_set and is_attributable_mediaprovider_record(data, rel, needle, enc):
                    owner_accepted.append(finding)
                    continue
            blocking.append(dict(finding, kind='unattributed_finding'))
    for p in files:
        for kind, check in (('raw_key', lambda: check_raw_key(p, raw_key)),
                            ('fixture_media', lambda: check_patterns(p, media, 'fixture media'))):
            try:
                check()
            except (RuntimeError, ValueError, OSError):
                blocking.append({'kind': kind, 'file_id': file_id(p.relative_to(snapshot).as_posix())})
    try:
        validate_layout(snapshot, files, approved)
    except (AssertionError, ValueError, RuntimeError, OSError, ET.ParseError):
        blocking.append({'kind': 'invalid_layout'})
    disposition = {
        'label': snapshot.name,
        'raw_shard_exits': [c.returncode for c in checks],
        'raw_shard_stderr_present': [bool(c.stderr) for c in checks],
        'raw_w4_verdict': 'PASS' if all(c.returncode == 0 and not c.stderr for c in checks) else 'NONZERO',
        'adjudication': 'BLOCKED' if blocking else 'CLEAR',
        'owner_disposition': 'OWNER-ACCEPTED/NONBLOCKING' if owner_accepted else 'NONE',
        'workmanager_policy_hits': work_db_hits,
        'owner_accepted_findings': owner_accepted,
        'blocking_findings': blocking,
    }
    report.with_name(f'{report.stem}-disposition.json').write_text(json.dumps(disposition, indent=2) + '\n')
    if blocking:
        kinds = ', '.join(sorted({finding['kind'].replace('_', ' ') for finding in blocking}))
        raise RuntimeError(f'At-rest scan failed ({kinds}): {report}')
    print(f'{snapshot.name}: w4 scanned {len(files)} files, {sum(sizes)} bytes, {len(needle_list)} needles', flush=True)
