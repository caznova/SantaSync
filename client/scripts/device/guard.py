"""Preflight and deadline for a direct child; does not manage its descendants or ADB.

Run: python3 scripts/device/guard.py --timeout SECONDS -- COMMAND [ARG ...]
The command must manage its own emulator, ADB server and other descendants. A
stopped child does not establish that those resources have been cleaned up.
"""
import argparse
import math
import os
import shutil
import subprocess
import sys


class PreflightError(RuntimeError):
    pass


def run(argv, timeout, *, path=None, which=shutil.which, spawn=subprocess.Popen, grace=5):
    if not argv or not (math.isfinite(timeout) and timeout > 0 and math.isfinite(grace) and grace > 0):
        raise ValueError('command, finite positive timeout and finite positive grace are required')
    path = os.environ.get('PATH', '') if path is None else path
    missing = [name for name in ('adb', 'emulator', 'lsof') if not which(name, path=path)]
    if missing:
        raise PreflightError('Missing PATH dependencies; nothing was launched: ' + ', '.join(missing))
    child = spawn(argv)
    try:
        return child.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        if child.poll() is None:
            child.terminate()
        try:
            child.wait(timeout=grace)
        except subprocess.TimeoutExpired:
            if child.poll() is None:
                child.kill()
            try:
                child.wait(timeout=grace)
            except subprocess.TimeoutExpired as error:
                raise RuntimeError('Direct child exit not confirmed; descendants and ADB ownership unknown') from error
        return 124


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--timeout', type=float, required=True)
    parser.add_argument('command', nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = args.command
    if command and command[0] == '--':
        command = command[1:]
    try:
        result = run(command, args.timeout)
        if result == 124:
            print('Deadline expired; direct child exited, descendant and ADB cleanup not verified', file=sys.stderr)
        return result
    except (PreflightError, ValueError, OSError, RuntimeError) as error:
        parser.exit(1, f'{error}\n')


if __name__ == '__main__':
    raise SystemExit(main())
