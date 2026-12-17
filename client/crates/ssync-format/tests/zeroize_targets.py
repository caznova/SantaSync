"""A target-specific feature edge must not satisfy the audit on other targets."""
from pathlib import Path
import shutil
import subprocess
from tempfile import TemporaryDirectory
import unittest


class TargetAudit(unittest.TestCase):
    def test_host_only_feature_does_not_cover_android(self):
        with TemporaryDirectory() as temp:
            root = Path(temp)
            for folder in (root, root / 'primitive'):
                (folder / 'src').mkdir(parents=True)
                (folder / 'src/lib.rs').touch()
            (root / 'primitive/Cargo.toml').write_text('''[package]
name = "primitive"
version = "0.1.0"
edition = "2024"
[features]
zeroize = []
''')
            (root / 'Cargo.toml').write_text('''[package]
name = "ssync-format"
version = "0.1.0"
edition = "2024"
[dependencies]
primitive = { path = "primitive" }
[target.'cfg(target_os = "macos")'.dependencies]
primitive = { path = "primitive", features = ["zeroize"] }
''')
            script = 'check-zeroize.py'
            shutil.copyfile(Path(__file__).resolve().parents[1] / script, root / script)
            subprocess.run(['cargo', 'generate-lockfile', '--offline'], cwd=root, check=True)
            tree = subprocess.check_output([
                'cargo', 'tree', '--target', 'aarch64-linux-android', '--locked',
                '-e', 'normal', '--prefix', 'none', '-f', '{p}|{f}',
            ], cwd=root, text=True)
            android = next(line for line in tree.splitlines() if line.startswith('primitive '))
            self.assertNotIn('zeroize', android.partition('|')[2])
            audit = subprocess.run(['python3', script], cwd=root, capture_output=True, text=True)
            self.assertNotEqual(audit.returncode, 0, f'Android: {android}\naudit: {audit.stdout}')
            for target in ('aarch64-linux-android', 'x86_64-linux-android'):
                self.assertIn(f'{target}: primitive v0.1.0', audit.stderr)


if __name__ == '__main__':
    unittest.main()
