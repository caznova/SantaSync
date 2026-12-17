#!/usr/bin/env python3
"""Offline, read-only preflight for a native Linux S1/S2/S4/quota venue.

Writes nothing, opens no sockets, runs no server, creates no --work path and
never fills or limits a volume. It only reads /proc, /sys, /dev/disk/by-uuid and
the pinned inputs, then prints one JSON report. Exit 0: every check passed (the
venue may be used under the runbook; this is NOT a qualification result).
Exit 1: a check failed. Exit 2: usage or malformed manifest.

Manifest (JSON): source_sha, baseline_sha (40 lowercase hex), s1_min_ratio
(optional legacy field: finite positive number if present; its value is never a
qualification criterion), cargo_lock_sha256, binaries {name: sha256}.
Binaries are read from --bin-dir and Cargo.lock from --lock; both are hashed.
LAN is not checked and never required.
"""
import argparse
import hashlib
import json
import math
import os
import re
import sys

HEX40 = re.compile(r'^[0-9a-f]{40}$')
HEX64 = re.compile(r'^[0-9a-f]{64}$')
SUN_LEN_LIMIT = 80
NATIVE_FS = ('ext4', 'xfs')
QUOTA_OPTS = {'ext4': {'usrquota', 'grpquota', 'prjquota'},
              'xfs': {'uquota', 'pquota', 'usrquota', 'prjquota', 'gquota', 'grpquota'}}


class Usage(Exception):
    pass


def unescape(field):
    return re.sub(r'\\([0-7]{3})', lambda m: chr(int(m.group(1), 8)), field)


def parse_mountinfo(text):
    rows = []
    for line in text.splitlines():
        parts = line.split(' ')
        if '-' not in parts[6:]:
            continue
        dash = parts.index('-', 6)
        if len(parts) < dash + 4:
            continue
        rows.append({'majmin': parts[2], 'mountpoint': unescape(parts[4]),
                     'opts': set(parts[5].split(',')), 'fstype': parts[dash + 1],
                     'source': unescape(parts[dash + 2]),
                     'superopts': set(parts[dash + 3].split(','))})
    return rows


def find_mount(rows, path):
    best = None
    for r in rows:
        mp = r['mountpoint']
        if path == mp or path.startswith(mp.rstrip('/') + '/'):
            if best is None or len(mp) >= len(best['mountpoint']):
                best = r
    return best


def read(path):
    with open(path, 'r') as f:
        return f.read()


def sha256(path):
    h = hashlib.sha256()
    with open(path, 'rb') as f:
        for chunk in iter(lambda: f.read(1 << 20), b''):
            h.update(chunk)
    return h.hexdigest()


def block_device(sys_root, majmin):
    """Return (kernel name, whole-disk name, whole-disk sysfs dir)."""
    link = os.path.realpath(os.path.join(sys_root, 'dev/block', majmin))
    name = os.path.basename(link)
    disk_dir = link
    if os.path.exists(os.path.join(link, 'partition')):
        disk_dir = os.path.dirname(link)
    return name, os.path.basename(disk_dir), disk_dir


def load_manifest(path):
    try:
        m = json.loads(read(path))
    except (OSError, ValueError) as e:
        raise Usage('manifest unreadable: %s' % e)
    if not isinstance(m, dict):
        raise Usage('manifest must be an object')
    for k in ('source_sha', 'baseline_sha'):
        if not isinstance(m.get(k), str) or not HEX40.match(m[k]):
            raise Usage('%s must be 40 lowercase hex' % k)
    r = m.get('s1_min_ratio')
    if 's1_min_ratio' in m and (isinstance(r, bool) or not isinstance(r, (int, float))
                               or (isinstance(r, float) and not math.isfinite(r)) or r <= 0):
        raise Usage('s1_min_ratio must be a finite positive number')
    if not isinstance(m.get('cargo_lock_sha256'), str) or not HEX64.match(m['cargo_lock_sha256']):
        raise Usage('cargo_lock_sha256 must be 64 lowercase hex')
    b = m.get('binaries')
    if not isinstance(b, dict) or not b:
        raise Usage('binaries must be a non-empty object')
    for n, h in b.items():
        if not re.match(r'^[A-Za-z0-9._-]+$', n) or not isinstance(h, str) or not HEX64.match(h):
            raise Usage('binary %r needs a plain name and 64 lowercase hex' % n)
    return m


def run(args, euid=None, uname=None):
    m = load_manifest(args.manifest)
    checks = []

    def check(name, ok, detail=''):
        checks.append({'check': name, 'ok': bool(ok), 'detail': detail})

    check('pinned_source_sha', True, m['source_sha'])
    for n, want in sorted(m['binaries'].items()):
        p = os.path.join(args.bin_dir, n)
        try:
            have = sha256(p)
        except OSError as e:
            check('binary_sha256:' + n, False, str(e))
            continue
        check('binary_sha256:' + n, have == want, have)
    try:
        have = sha256(args.lock)
        check('cargo_lock_sha256', have == m['cargo_lock_sha256'], have)
    except OSError as e:
        check('cargo_lock_sha256', False, str(e))

    mount = os.path.realpath(args.mount)
    work = args.work
    check('work_absolute', os.path.isabs(work), work)
    check('work_short_for_control_sock', len(work.encode()) < SUN_LEN_LIMIT, '%d bytes' % len(work.encode()))
    check('work_absent', not os.path.lexists(work), work)
    parent = os.path.dirname(work.rstrip('/')) or '/'
    check('work_parent_in_mount', os.path.realpath(parent) == parent and
          (parent == mount or parent.startswith(mount.rstrip('/') + '/')), parent)
    check('mount_is_directory', os.path.isdir(mount), mount)

    euid = os.geteuid() if euid is None else euid
    check('non_root', euid != 0, 'euid %d' % euid)

    row = find_mount(parse_mountinfo(read(os.path.join(args.proc, 'self/mountinfo'))), mount)
    if row is None:
        check('mount_found', False, mount)
    else:
        check('mount_found', True, '%s %s' % (row['mountpoint'], row['source']))
        fs = row['fstype']
        check('native_fstype', fs in NATIVE_FS, fs)
        check('mount_read_write', 'ro' not in row['opts'] and 'ro' not in row['superopts'],
              ','.join(sorted(row['opts'] & {'ro'})) or 'rw')
        prow = find_mount(parse_mountinfo(read(os.path.join(args.proc, 'self/mountinfo'))), parent)
        check('work_parent_same_mount', prow is not None and prow['majmin'] == row['majmin'] and
              prow['mountpoint'] == row['mountpoint'], parent)
        allopts = row['opts'] | row['superopts']
        bad = sorted(o for o in allopts if o in ('nobarrier', 'barrier=0', 'data=writeback'))
        check('barriers_on', not bad, ','.join(bad) or 'none disabled')
        if fs == 'ext4':
            check('ext4_barrier_explicit_or_default', 'nobarrier' not in allopts and 'barrier=0' not in allopts)
        try:
            name, disk, ddir = block_device(args.sys, row['majmin'])
            check('block_device', True, '%s (disk %s)' % (name, disk))
            virt = re.match(r'^(dm-|md|loop|ram|zram|nbd|vd|sr)', disk)
            check('physical_nvme', bool(re.match(r'^nvme\d+n\d+$', disk)) and not virt, disk)
            try:
                rot = read(os.path.join(ddir, 'queue/rotational')).strip()
            except OSError as e:
                rot = 'unreadable: %s' % e
            check('non_rotational', rot == '0', rot)
            if args.venue_uuid is not None and not re.match(r'^[A-Za-z0-9._-]+$', args.venue_uuid):
                check('venue_uuid', False, 'not a plain uuid name')
            elif args.venue_uuid:
                by = os.path.join(args.dev_by_uuid, args.venue_uuid)
                tgt = os.path.basename(os.path.realpath(by)) if os.path.lexists(by) else None
                check('venue_uuid', tgt == name, '%s -> %s' % (args.venue_uuid, tgt))
        except OSError as e:
            check('block_device', False, str(e))
        if args.quota:
            q = allopts & QUOTA_OPTS.get(fs, set())
            check('quota_mount_option', bool(q), ','.join(sorted(q)) or 'none')

    try:
        load1 = float(read(os.path.join(args.proc, 'loadavg')).split()[0])
        check('quiet_load1', load1 <= args.max_load1, '%.2f <= %.2f' % (load1, args.max_load1))
    except (OSError, ValueError, IndexError) as e:
        check('quiet_load1', False, str(e))
    uname = uname or os.uname().sysname
    check('linux_host', uname == 'Linux', uname)
    return {'tool': 'native_venue_preflight', 'qualification_result': False,
            'manifest': m, 'mount': mount, 'work': work,
            'checks': checks, 'ok': all(c['ok'] for c in checks)}


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split('\n')[0])
    ap.add_argument('--manifest', required=True)
    ap.add_argument('--mount', required=True)
    ap.add_argument('--work', required=True)
    ap.add_argument('--bin-dir', required=True)
    ap.add_argument('--lock', required=True)
    ap.add_argument('--max-load1', type=float, required=True)
    ap.add_argument('--venue-uuid')
    ap.add_argument('--quota', action='store_true')
    ap.add_argument('--proc', default='/proc')
    ap.add_argument('--sys', default='/sys')
    ap.add_argument('--dev-by-uuid', default='/dev/disk/by-uuid')
    args = ap.parse_args(argv)
    try:
        report = run(args)
    except Usage as e:
        print('usage: %s' % e, file=sys.stderr)
        return 2
    json.dump(report, sys.stdout, indent=1, sort_keys=True)
    print()
    return 0 if report['ok'] else 1


if __name__ == '__main__':
    sys.exit(main())
