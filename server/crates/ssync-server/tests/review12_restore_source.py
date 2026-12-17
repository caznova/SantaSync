"""The source of a restore must not be a vault locked by a running server."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

from http_fixture import BIN, TOKEN, cmd, request


class RestoreSource(unittest.TestCase):
    def test_restore_refuses_live_source(self):
        deploy = Path(__file__).resolve().parents[3] / 'deploy'
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            live, dest, tools = (base / p for p in ('live', 'restored', 'tools'))
            tools.mkdir()
            for name in ('restore.sh', 'offline-config.sh', 'sync-copy.py'):
                shutil.copy2(deploy / name, tools / name)
            (tools / '.env').write_text(f'SSYNC_RUN=native\nSSYNC_HOST_DATA_DIR={live}\n'
                                        f'SSYNC_BIN={Path(BIN).resolve()}\n')
            with subprocess.Popen(cmd(live), env={**os.environ, 'SSYNC_TOKENS': TOKEN},
                                  stdout=subprocess.PIPE, text=True) as server:
                try:
                    addr = server.stdout.readline().split()[-1]
                    self.assertEqual(request(addr, 'PUT', 'vault', b'v', **{'If-None-Match': '*'})[0], 201)
                    result = subprocess.run([tools / 'restore.sh', live, dest], capture_output=True, text=True)
                    self.assertNotEqual(result.returncode, 0, result.stdout)
                finally:
                    server.terminate()
                    server.wait(timeout=10)


if __name__ == '__main__':
    unittest.main()
