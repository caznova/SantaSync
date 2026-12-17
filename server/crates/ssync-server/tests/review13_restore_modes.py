"""Restore should not report a usable destination if the service cannot open it."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

from http_fixture import BIN, TOKEN, cmd, request


class RestoreModes(unittest.TestCase):
    @unittest.skipIf(os.geteuid() == 0, 'requires the native service user')
    def test_protected_backup(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            backup, dest, tools = (base / s for s in ('backup', 'dest', 'tools'))
            tools.mkdir()
            deploy = Path(__file__).resolve().parents[3] / 'deploy'
            for script in ('restore.sh', 'offline-config.sh', 'sync-copy.py'):
                shutil.copy2(deploy / script, tools / script)
            (tools / '.env').write_text(f'SSYNC_RUN=native\nSSYNC_HOST_DATA_DIR={dest}\n'
                                        f'SSYNC_BIN={Path(BIN).resolve()}\n')
            env = {**os.environ, 'SSYNC_TOKENS': TOKEN}
            with subprocess.Popen(cmd(backup), env=env, stdout=subprocess.PIPE, text=True) as server:
                try:
                    addr = server.stdout.readline().split()[-1]
                    self.assertEqual(request(addr, 'PUT', 'vault', b'v', **{'If-None-Match': '*'})[0], 201)
                finally:
                    server.terminate()
                    server.wait(timeout=10)
            # A stopped, readable backup that the owner protected from writes.
            (backup / 'journal').chmod(0o400)
            result = subprocess.run([tools / 'restore.sh', backup, dest], capture_output=True, text=True)
            if result.returncode:
                self.assertFalse(dest.exists(), result.stderr)
                return
            with subprocess.Popen(cmd(dest), env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                  text=True) as server:
                try:
                    ready = server.stdout.readline()
                finally:
                    server.terminate()
                    _, err = server.communicate(timeout=10)
            self.assertTrue(ready.startswith('listening on '), (result.stdout, err))


if __name__ == '__main__':
    unittest.main()
