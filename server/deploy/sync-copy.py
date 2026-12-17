#!/usr/bin/env python3
"""Fence a completed copy and publish it; never follow links into another tree."""
import fcntl
import subprocess
from pathlib import Path
import os
import stat
import sys


def flush(path, directory=False):
    flags = os.O_RDONLY | os.O_NOFOLLOW | (os.O_DIRECTORY if directory else os.O_NONBLOCK)
    fd = os.open(path, flags)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def failed(error):
    raise error


def take_lock(fd):
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        sys.exit('cannot acquire data directory LOCK; nothing copied')

def locked_copy(source, staging, operation, source_stopped):
    root = os.open(source, os.O_RDONLY | os.O_DIRECTORY)
    take_lock(root)
    locks = [root]
    mode = 'file'
    try:
        fd = os.open(os.path.join(source, 'LOCK'), os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except FileNotFoundError:
        if operation != 'restore' or not source_stopped:
            action = 'pass --source-stopped' if operation == 'restore' else 'create an empty LOCK'
            sys.exit(f'Missing source LOCK; ensure no server uses this directory, then {action}')
        mode = 'root'
    else:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            sys.exit('invalid data directory LOCK')
        take_lock(fd)
        locks.append(fd)

    def check_names():
        if not os.path.samestat(os.fstat(root), os.stat(source)):
            sys.exit('source directory changed; copy not published')
        path = os.path.join(source, 'LOCK')
        if mode == 'root' and os.path.lexists(path) or mode == 'file' and not os.path.samestat(os.fstat(fd), os.lstat(path)):
            sys.exit('source LOCK changed; copy not published')

    check_names()
    helper = None
    inherit = locks.copy()
    try:
        if os.environ['SSYNC_RUN'] == 'container':
            # stdin is a lifetime lease, inherited by cp along with the host lock.
            # Never create a missing mount source or a missing lock file.
            script = '''set -eu
    take() {
      if flock -xn "$1"; then echo locked; else
        echo "busy $(cat /proc/sys/kernel/random/boot_id) $(stat -Lc '%d %i' /proc/self/fd/"$1")"
      fi
    }
    exec 8</data
    take 8
    if [ "$1" = file ]; then exec 9</data/LOCK; take 9
    elif [ -e /data/LOCK ] || [ -L /data/LOCK ]; then exit 1; fi
    echo ready
    if read -r receipt; then echo "$receipt"; cat >/dev/null; fi'''
            helper = subprocess.Popen(['docker', 'run', '--rm', '-i', '--network', 'none',
                '--mount', f'type=bind,src={source},dst=/data,readonly', '--entrypoint', '/bin/sh',
                os.environ.get('SSYNC_IMAGE') or 'ssync-server:local', '-c', script, 'lock', mode],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
            for held in locks:
                ack = helper.stdout.readline().strip()
                if ack != 'locked':
                    # On native Linux the host already holds this exact lock.
                    boot = Path('/proc/sys/kernel/random/boot_id')
                    m = os.fstat(held)
                    if not boot.is_file() or ack != f'busy {boot.read_text().strip()} {m.st_dev} {m.st_ino}':
                        sys.exit('cannot acquire container LOCK; nothing copied')
            if helper.stdout.readline().strip() != 'ready':
                sys.exit('container LOCK check failed; nothing copied')
            inherit.append(helper.stdin.fileno())
        os.mkdir(staging)
        subprocess.run(['cp', '-pPR', source + '/.', staging + '/'], pass_fds=inherit, check=True)
        # Sync and compare under both source locks, before the restore tool
        # deliberately changes scratch, permissions or the staged marker.
        if helper is None:
            compare = [os.environ.get('SSYNC_BIN') or 'ssync-server', 'compare-copy', source, staging]
        else:
            compare = ['docker', 'run', '--rm', '--network', 'none',
                       '--mount', f'type=bind,src={source},dst=/source,readonly',
                       '--mount', f'type=bind,src={staging},dst=/stage,readonly',
                       os.environ.get('SSYNC_IMAGE') or 'ssync-server:local',
                       'compare-copy', '/source', '/stage']
        sync_tree(staging)
        subprocess.run(compare, check=True, pass_fds=inherit)
        check_names()
        if helper is not None:
            helper.stdin.write('copy-finished\n'); helper.stdin.flush()
            if helper.stdout.readline() != 'copy-finished\n':
                sys.exit('lost container LOCK during copy')
    finally:
        if helper is not None:
            helper.stdin.close()
            if helper.wait() != 0:
                sys.exit('container LOCK helper failed; copy not published')
    for held in locks:
        os.close(held)

def sync_tree(path):
    for parent, _, files in os.walk(path, topdown=False, onerror=failed):
        for name in files:
            file = os.path.join(parent, name)
            if stat.S_ISREG(os.lstat(file).st_mode):
                flush(file)
        flush(parent, directory=True)

if __name__ == '__main__':
    op, path = sys.argv[1:3]
    if op in ('backup', 'restore'):
        locked_copy(path, sys.argv[3], op, sys.argv[4:] == ['--source-stopped'])
    elif op == 'tree':
        sync_tree(path)
    elif op == 'publish':
        dest = sys.argv[3]
        # rename cannot replace a nonempty directory. Both names are siblings.
        os.rename(path, dest)
        flush(os.path.dirname(dest), directory=True)
    else:
        sys.exit('expected tree or publish')
