"""Offline checks must exclude a live process even if its LOCK name is lost."""
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory

from http_fixture import BIN, TOKEN, cmd, request

with TemporaryDirectory() as tmp:
    root = Path(tmp)
    p = subprocess.Popen(cmd(root), stdout=subprocess.PIPE, text=True,
                         env={**os.environ, 'SSYNC_TOKENS': TOKEN})
    try:
        line = p.stdout.readline().strip()
        assert line.startswith('listening on '), line
        addr = line.split()[-1]
        # Simulate a lost directory entry, not journal damage. The owner can
        # still select this directory in the documented offline tools.
        (root / 'LOCK').rename(root / 'lost-lock')
        check = subprocess.run([BIN, 'verify', '--data-dir', tmp], text=True,
                               capture_output=True, timeout=15)
        print(check.stdout.strip())
        assert request(addr, 'GET', 'health')[0] == 200
        assert check.returncode != 0, 'verified a live directory with a missing LOCK'
    finally:
        p.terminate()
        p.wait(timeout=40)
