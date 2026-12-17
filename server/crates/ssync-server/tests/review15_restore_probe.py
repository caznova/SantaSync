"""An empty tmp can still deny the startup unlink/rename capability."""
import os
from pathlib import Path
import shutil
import stat
import subprocess
import tempfile
import unittest

from http_fixture import BIN, TOKEN, cmd


@unittest.skipUnless(hasattr(os, 'chflags') and os.geteuid(), 'native Mac service user')
class Restore(unittest.TestCase):
    def test_append_only_empty_tmp(self):
        def startup(root):
            p = subprocess.Popen(cmd(root), env=dict(os.environ, SSYNC_TOKENS=TOKEN),
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            try:
                line = p.stdout.readline().strip()
            finally:
                p.terminate()
                _, err = p.communicate(timeout=15)
            return line, err.strip()

        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            source, dest, tools = (base / s for s in ('source', 'dest', 'tools'))
            tools.mkdir()
            deploy = Path(__file__).resolve().parents[3] / 'deploy'
            for name in ('restore.sh', 'offline-config.sh', 'sync-copy.py'):
                shutil.copy2(deploy / name, tools / name)
            (tools / '.env').write_text(f'SSYNC_RUN=native\nSSYNC_HOST_DATA_DIR={dest}\n'
                                        f'SSYNC_BIN={Path(BIN).resolve()}\n')
            self.assertTrue(startup(source)[0])
            os.chflags(source / 'tmp', stat.UF_APPEND)
            try:
                r = subprocess.run([tools / 'restore.sh', source, dest], capture_output=True, text=True)
                print('restore exit:', r.returncode, r.stdout.strip())
                if r.returncode:
                    self.assertFalse(dest.exists())
                else:
                    line, err = startup(dest)
                    self.assertTrue(line.startswith('listening on '), err)
            finally:
                for p in base.glob('*/tmp'):
                    os.chflags(p, 0)


if __name__ == '__main__':
    unittest.main()
