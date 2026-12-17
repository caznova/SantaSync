#!/usr/bin/env python3
"""Isolated build-app.sh regression test; never builds/signs/deploys a real app.

Pass real helpers built with --locked in separate target directories:
  cargo build --locked --manifest-path macos/Cargo.toml -p ssync-mac-daemon
  CARGO_TARGET_DIR=... cargo build --locked --manifest-path macos/Cargo.toml \
    -p ssync-mac-daemon --features dial-test-fixture
  python3 macos/scripts/test-package-safety.py --clean-helper PATH --fixture-helper PATH

Cargo metadata and strings are real (except the explicit scanner-failure case).
Swift, iconutil, plutil and codesign are isolated stubs, including full-bundle paths.
"""
import argparse
import os
from pathlib import Path
import shutil
import subprocess
import tempfile


def executable(path, text):
    path.write_text(text)
    path.chmod(0o755)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--clean-helper", type=Path, required=True)
    parser.add_argument("--fixture-helper", type=Path, required=True)
    args = parser.parse_args()
    repo = Path(__file__).resolve().parents[2]
    cargo = shutil.which("cargo") or str(Path.home() / ".cargo/bin/cargo")
    strings = shutil.which("strings")
    assert strings, "strings is required"
    helpers = [p.resolve() for p in (args.clean_helper, args.fixture_helper)]
    for helper, expected in zip(helpers, [False, True]):
        scan = subprocess.check_output([strings, str(helper)])
        assert (b"SSYNC_MAC_TEST_DIAL_DIR" in scan) == expected, helper

    with tempfile.TemporaryDirectory(prefix="ssync-package-safety-") as root:
        root = Path(root)
        sandbox = root / "repo"
        scripts = sandbox / "macos/scripts"
        scripts.mkdir(parents=True)
        shutil.copy2(repo / "macos/scripts/build-app.sh", scripts)
        shutil.copy2(repo / "Cargo.toml", sandbox)
        shutil.copy2(repo / "macos/Cargo.toml", sandbox / "macos")
        stubs = root / "bin"
        stubs.mkdir()
        # Delegate to real metadata with the actual workspace, preserving the
        # alternate CARGO_TARGET_DIR (including JSON escaping) under test.
        executable(stubs / "cargo", '''#!/usr/bin/env python3
import os, sys
args = sys.argv[1:]
assert args[0] == "metadata", args
args[args.index("--manifest-path") + 1] = os.environ["REAL_MANIFEST"]
os.execv(os.environ["REAL_CARGO"], [os.environ["REAL_CARGO"], *args])
''')
        executable(stubs / "swift", '''#!/usr/bin/env bash
set -eu
if [[ "$1" == build ]]; then
  echo swift >> "$STUB_TRACE"
  if [[ "$*" == *--show-bin-path* ]]; then echo "$FAKE_SWIFT_BIN"; fi
else
  [[ "${FAIL_ICON:-0}" == 0 ]] || exit 43
  mkdir -p "$2"
fi
''')
        executable(stubs / "iconutil", '#!/usr/bin/env bash\ntouch "${@: -1}"\n')
        for tool in ["plutil", "codesign"]:
            executable(stubs / tool, '#!/usr/bin/env bash\nexit 0\n')
        swift_bin = root / "swift-bin"
        swift_bin.mkdir()
        executable(swift_bin / "SsyncMacApp", '#!/bin/sh\nexit 0\n')
        local = sandbox / "macos/target/debug"
        local.mkdir(parents=True)
        cases = [
            ("fixture-alt", True, False, False, 1, "refusing to package"),
            ("clean-alt", False, False, False, 0, "==> Done:"),
            ('target"quoted\\path', False, False, False, 0, "==> Done:"),
            ("scanner-failure", False, True, False, 1, "could not inspect"),
            ("icon-failure", False, False, True, 43, "Generating AppIcon"),
        ]
        for name, fixture, fail_scan, fail_icon, code, message in cases:
            target = root / name
            (target / "debug").mkdir(parents=True)
            shutil.copy2(helpers[int(fixture)], target / "debug/ssync-mac-daemon")
            # Opposite local helper detects accidentally ignoring Cargo's target.
            shutil.copy2(helpers[int(not fixture)], local / "ssync-mac-daemon")
            tmp = root / ("tmp-" + name)
            tmp.mkdir()
            trace = root / "trace"
            trace.unlink(missing_ok=True)
            scanner = stubs / "strings"
            if fail_scan:
                executable(scanner, '#!/bin/sh\necho partial-output\nexit 2\n')
            else:
                scanner.unlink(missing_ok=True)
            env = dict(os.environ, PATH=str(stubs) + os.pathsep + os.environ["PATH"],
                       CARGO=str(stubs / "cargo"), CARGO_TARGET_DIR=str(target),
                       REAL_CARGO=cargo, REAL_MANIFEST=str(repo / "macos/Cargo.toml"),
                       TMPDIR=str(tmp), STUB_TRACE=str(trace), FAKE_SWIFT_BIN=str(swift_bin),
                       FAIL_ICON=str(int(fail_icon)))
            result = subprocess.run(["bash", str(scripts / "build-app.sh"), "--debug", "--skip-daemon"],
                                    env=env, text=True, capture_output=True, timeout=60)
            output = result.stdout + result.stderr
            assert result.returncode == code and message in output, (name, result.returncode, output)
            assert trace.exists() == (not fixture and not fail_scan), (name, output)
            assert not list(tmp.iterdir()), (name, "leaked temporary files", list(tmp.iterdir()))
            if code == 0:
                bundled = sandbox / "macos/build/SsyncMac.app/Contents/MacOS/ssync-mac-daemon"
                assert bundled.read_bytes() == helpers[0].read_bytes(), name
            print(f"PASS {name}: exit={code}, guard/bundle and temporary cleanup verified")
    print("PASS package safety (real clean/fixture helpers; no real Swift build/sign/deploy)")


if __name__ == "__main__":
    main()
