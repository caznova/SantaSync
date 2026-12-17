import argparse
import hashlib
import os
from pathlib import Path
import stat
import sys


BLOCK = 1024 * 1024


def patterns(needles, encoding):
    groups = {}
    for index, needle in enumerate(needles):
        value = needle.encode(encoding)
        if encoding == 'utf-8':
            value = value.lower()
        groups.setdefault(value[:6], []).append((index, value))
    return groups


def matches(data, groups):
    for prefix, entries in groups.items():
        if prefix in data:
            for index, value in entries:
                if value in data:
                    yield index


def scan(root, needle_file):
    with needle_file.open(encoding='utf-8') as f:
        needles = [line.rstrip('\n') for line in f if line.strip()]
    if not needles or not stat.S_ISDIR(root.lstat().st_mode):
        raise ValueError
    tables = {enc: patterns(needles, enc) for enc in ('utf-8', 'utf-16-le', 'utf-16-be')}
    overlap = max(len(value) for table in tables.values() for group in table.values() for _, value in group) - 1
    count = size = problems = 0

    def fail(error):
        raise error

    for directory, dirs, files, fd in os.fwalk(root, onerror=fail):
        dirs.sort()
        for name in dirs + sorted(files):
            rel = (Path(directory) / name).relative_to(root).as_posix()
            info = os.stat(name, dir_fd=fd, follow_symlinks=False)
            if not (stat.S_ISREG(info.st_mode) or stat.S_ISDIR(info.st_mode)):
                raise ValueError
            if not rel.isprintable():
                raise ValueError
            if next(matches(os.fsencode(rel).lower(), tables['utf-8']), None) is not None:
                print('PATH LEAK: sha256=' + hashlib.sha256(os.fsencode(rel)).hexdigest())
                problems += 1
                rel = '<redacted>'
            if stat.S_ISDIR(info.st_mode):
                continue
            hits = set()
            with os.fdopen(os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=fd), 'rb') as f:
                if not os.path.samestat(info, os.fstat(f.fileno())):
                    raise ValueError
                tail = b''
                total = 0
                while chunk := f.read(BLOCK):
                    if not total and chunk.startswith(b'SQLite format 3\x00'):
                        print(f'PLAINTEXT FILE: {rel} looks like: unencrypted SQLite database')
                        problems += 1
                    data = tail + chunk
                    for encoding, table in tables.items():
                        window = data.lower() if encoding == 'utf-8' else data
                        hits.update((idx, encoding) for idx in matches(window, table))
                    tail = data[-overlap:] if overlap else b''
                    total += len(chunk)
                if total != info.st_size or info.st_mtime_ns != os.fstat(f.fileno()).st_mtime_ns:
                    raise ValueError
            count += 1
            size += total
            for index, encoding in sorted(hits):
                print(f'CONTENT LEAK: {rel} contains needle #{index} ({encoding})')
            problems += len(hits)
    print(f'scanned {count} files, {size} bytes, {len(needles)} needles under {root}: {problems} problem(s)')
    return int(bool(problems))


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('root', type=Path)
    parser.add_argument('--needles-file', required=True, type=Path)
    args = parser.parse_args()
    try:
        sys.exit(scan(args.root, args.needles_file))
    except (OSError, ValueError):
        parser.exit(2, 'W4 scan incomplete: invalid or unreadable input\n')
