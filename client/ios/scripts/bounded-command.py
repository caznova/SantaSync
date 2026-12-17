#!/usr/bin/env python3
"""Run a gate command with a wall-clock bound; timeout is always failure.

The child owns a fresh session/process group. Only that owned group is signalled,
never processes discovered by name (or simulator services shared with other jobs).
"""
import os
import signal
import subprocess
import sys
import time


def run(seconds, command):
    child = subprocess.Popen(command, start_new_session=True, close_fds=False)

    def stop():
        # The unreaped group leader pins its PID until wait(), avoiding PID reuse.
        try:
            os.killpg(child.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        time.sleep(5)
        # A descendant can outlive a leader that handled TERM. Retire the entire
        # private group before returning, including on the fast leader-exit path.
        try:
            os.killpg(child.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        except PermissionError:
            # Darwin may report EPERM for a group containing only zombies.
            # A still-running leader must never be treated as cleaned up.
            if child.poll() is None:
                raise
        child.wait()

    def interrupted(signum, _frame):
        raise InterruptedError(signum)

    for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(sig, interrupted)
    try:
        deadline = time.monotonic() + seconds
        # Explicit monotonic polling also works on Python/macOS combinations
        # whose subprocess.wait(timeout=...) fails to wake at its deadline.
        while child.poll() is None:
            if time.monotonic() >= deadline:
                raise subprocess.TimeoutExpired(command, seconds)
            time.sleep(min(.1, max(0, deadline - time.monotonic())))
        code = child.returncode
        return code if code >= 0 else 128 - code
    except subprocess.TimeoutExpired:
        for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
            signal.signal(sig, signal.SIG_IGN)
        print(f"Gate command exceeded {seconds:g}s: {command[0]}", file=sys.stderr)
        stop()
        return 124
    except InterruptedError as error:
        for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
            signal.signal(sig, signal.SIG_IGN)
        stop()
        return 128 + error.args[0]


if __name__ == '__main__':
    seconds = float(sys.argv[1])
    if not 0 < seconds < float('inf') or len(sys.argv) < 3:
        sys.exit('usage: bounded-command.py POSITIVE_SECONDS COMMAND [ARG ...]')
    sys.exit(run(seconds, sys.argv[2:]))
