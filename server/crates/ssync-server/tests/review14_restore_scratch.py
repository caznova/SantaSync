"""The staged restore must be usable with leftover upload files, not just readable."""
import os
from pathlib import Path
import shutil
import stat
import subprocess
import tempfile
import unittest

from http_fixture import BIN, TOKEN, cmd


@unittest.skipUnless(hasattr(os, 'chflags') and os.geteuid(), 'native Mac service account')
class Restore(unittest.TestCase):
    def test_finder_locked_scratch(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            backup, dest, tools = [base / s for s in ('backup', 'dest', 'tools')]
            tools.mkdir()
            deploy = Path(__file__).resolve().parents[3] / 'deploy'
            for s in ('restore.sh', 'offline-config.sh', 'sync-copy.py'):
                shutil.copy2(deploy / s, tools / s)
            (tools / '.env').write_text(f'SSYNC_RUN=native\nSSYNC_HOST_DATA_DIR={dest}\n'
                                        f'SSYNC_BIN={Path(BIN).resolve()}\n')
            env = dict(os.environ, SSYNC_TOKENS=TOKEN)
            def startup(root):
                p = subprocess.Popen(cmd(root), env=env, stdout=subprocess.PIPE,
                                     stderr=subprocess.PIPE, text=True)
                try:
                    line = p.stdout.readline().strip()
                finally:
                    p.terminate()
                    _, err = p.communicate(timeout=40)
                return line, err
            self.assertTrue(startup(backup)[0].startswith('listening on '))
            scratch = backup / 'tmp/.ssync-leftover'
            scratch.touch()
            os.chflags(scratch, stat.UF_IMMUTABLE)
            try:
                restore = subprocess.run([tools / 'restore.sh', backup, dest], capture_output=True, text=True)
                self.assertTrue(scratch.stat().st_flags & stat.UF_IMMUTABLE)
                if restore.returncode:
                    self.assertFalse(dest.exists())
                    return
                line, err = startup(dest)
                self.assertTrue(line.startswith('listening on '), (restore.stdout.strip(), err.strip()))
            finally:
                for p in base.glob('*/tmp/.ssync-leftover'):
                    os.chflags(p, 0)


if __name__ == '__main__':
    unittest.main()
