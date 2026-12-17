"""Offline decision: the damaged suffix, not the prefix, determines evidence."""
import os
from pathlib import Path
import struct
import subprocess
import tempfile

from blake3 import blake3

BIN = os.environ.get('SSYNC_BIN', 'target/release/ssync-server')


def envelope(kind, body):
    key = body[:16] * 2
    tag = blake3(body[16:24] + bytes([kind]) + body, key=key).digest()
    return b'SSJ1' + struct.pack('>IB', len(body), kind) + bytes(len(body)//256) + body + tag


with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    (root / 'blobs').mkdir()
    (root / 'tmp').mkdir()
    new_id = bytes(range(16))
    header = envelope(0, new_id + b'\xffLEN\x00\x00\x1c\x00' + struct.pack('>I', 3))
    old_id = bytes(range(16, 32))
    body = old_id + struct.pack('>QQB', 900, 2, 0) + bytes(range(32, 48)) + b'photo index'
    record = envelope(1, body)
    # Foreign classic record displaced into a new journal. Only its outer
    # length was damaged; mark, locator, body and checksum are intact.
    suffix = record[:4] + bytes(4) + record[8:] + b'!'
    def verify(tail):
        (root / 'journal').write_bytes(header + tail)
        out = subprocess.run([BIN, 'verify', '--source-stopped', '--data-dir', tmp], capture_output=True, text=True)
        print(out.stdout.strip())
        assert (root / 'journal').read_bytes() == header + tail
        return out

    # The classic absolute offset does not locate this start and the outer
    # length cannot locate its tag. The contract excludes an exhaustive hunt.
    out = verify(suffix)
    assert out.returncode == 0 and 'note: journal tail at offset 69' in out.stdout
    # Displaced but with usable length: the classic checksum must be tried
    # even inside format 3, with no mark and another torn byte after it.
    out = verify(b'????' + record[4:] + b'!')
    assert out.returncode != 0 and 'valid frame after damage' in out.stdout
