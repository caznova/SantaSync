import ctypes
import errno
import os
from pathlib import Path
import re
import resource
import signal
import stat
import subprocess
import sys
import time

RSS_LIMIT = 512 << 20
WALL_LIMIT = 240
CPU_LIMIT = 240
FILE_LIMIT = 11 << 30
DISK_FLOOR = 40 << 30
FREE_MEMORY_FLOOR = 30


def limits():
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    resource.setrlimit(resource.RLIMIT_CPU, (CPU_LIMIT, CPU_LIMIT + 1))
    resource.setrlimit(resource.RLIMIT_FSIZE, (FILE_LIMIT, FILE_LIMIT))


def main():
    modes = {
        "writer-resume": ("import_10gib_interrupt_resume", "SSYNC_Q1_SCRATCH"),
        "core-delta": ("q1_delta_scale::core_10gib_contiguous_overwrite", "SSYNC_Q1_CORE_DELTA_SCRATCH"),
    }
    if sys.platform != "darwin" or len(sys.argv) not in (3, 4) or (len(sys.argv) == 4 and sys.argv[3] not in modes):
        raise SystemExit("usage (macOS): python3 run_q1_material.py SCRATCH TEST_BINARY [writer-resume|core-delta]")
    test, scratch_var = modes[sys.argv[3] if len(sys.argv) == 4 else "writer-resume"]
    scratch = Path(sys.argv[1]).resolve(strict=True)
    binary = Path(sys.argv[2]).resolve(strict=True)
    info = scratch.stat()
    if (scratch.parent != Path("/private/tmp") or not re.fullmatch(r"ssync-q1\.[A-Za-z0-9]+", scratch.name)
            or info.st_uid != os.getuid() or stat.S_IMODE(info.st_mode) != 0o700
            or not binary.is_relative_to(scratch) or not binary.is_file()):
        raise SystemExit("need own mode-0700 /private/tmp/ssync-q1.* scratch with test binary inside")
    if info.st_dev != Path("/System/Volumes/Data").stat().st_dev:
        raise SystemExit("scratch is not on the local Data volume")
    usage = os.statvfs(scratch)
    disk_free = usage.f_bavail * usage.f_frsize
    memory = subprocess.check_output(["/usr/bin/memory_pressure", "-Q"], text=True, timeout=5)
    free_percent = int(re.search(r"free percentage: (\d+)%", memory)[1])
    memory_bytes = int(subprocess.check_output(["/usr/sbin/sysctl", "-n", "hw.memsize"], timeout=5))
    if disk_free < DISK_FLOOR or free_percent < FREE_MEMORY_FLOOR or memory_bytes < 8 << 30:
        raise SystemExit("insufficient disk or memory headroom; test not run")
    print(f"preflight_disk_free_bytes={disk_free} host_memory_bytes={memory_bytes} "
          f"host_memory_free_percent={free_percent}", flush=True)
    print(f"rss_limit_bytes={RSS_LIMIT} rss_poll_ms=20 wall_limit_seconds={WALL_LIMIT} "
          f"cpu_soft_limit_seconds={CPU_LIMIT} max_file_bytes={FILE_LIMIT}", flush=True)

    sandbox = ["/usr/bin/sandbox-exec", "-p", f'''(version 1)
(allow default)
(deny network*)
(deny file-write*)
(allow file-write* (subpath "{scratch}") (literal "/dev/null"))''']
    env = {"PATH": "/usr/bin:/bin", "HOME": str(scratch), "TMPDIR": str(scratch),
           "RAYON_NUM_THREADS": "1"}
    check = ("import socket, sys; s = socket.socket(); s.settimeout(1); "
             "r = s.connect_ex(('127.0.0.1', 1)); sys.exit(0 if "
             f"r in ({errno.EPERM}, {errno.EACCES}) else 1)")
    subprocess.run(sandbox + [sys.executable, "-I", "-c", check], cwd=scratch, env=env,
                   check=True, timeout=5)
    print("sandbox_loopback_connect=denied sandbox_writes=scratch_only", flush=True)
    listing = subprocess.check_output(sandbox + [str(binary), "--list", "--ignored", "--exact", test],
                                      cwd=scratch, env=env, text=True, timeout=5)
    if f"{test}: test" not in listing.splitlines():
        raise SystemExit(f"binary does not contain the ignored test {test}")

    proc_info = ctypes.CDLL("/usr/lib/libproc.dylib", use_errno=True).proc_pid_rusage
    proc_info.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_void_p]
    proc_info.restype = ctypes.c_int
    class RusageV0(ctypes.Structure):
        _fields_ = [("uuid", ctypes.c_uint8 * 16)] + [
            (name, ctypes.c_uint64) for name in (
                "user_time", "system_time", "pkg_idle_wkups", "interrupt_wkups",
                "pageins", "wired_size", "resident_size", "phys_footprint",
                "proc_start_abstime", "proc_exit_abstime",
            )
        ]

    metrics = RusageV0()

    def rss(pid):
        if proc_info(pid, 0, ctypes.byref(metrics)) != 0:
            error = ctypes.get_errno()
            raise OSError(error, os.strerror(error))
        return metrics.resident_size

    rss(os.getpid())
    start = time.monotonic()
    child = subprocess.Popen(sandbox + [str(binary), "--ignored", "--exact", test, "--nocapture",
                                       "--test-threads=1"], cwd=scratch, env={**env, scratch_var: str(scratch)},
                             preexec_fn=limits)
    status = None
    failure = None
    try:
        while True:
            pid, status, final = os.wait4(child.pid, os.WNOHANG)
            if pid:
                break
            status = None
            if time.monotonic() - start >= WALL_LIMIT:
                failure = "wall time exceeded"
                break
            try:
                current = rss(child.pid)
            except OSError as e:
                if e.errno != errno.ESRCH:
                    raise
            else:
                if current >= RSS_LIMIT:
                    failure = "RSS watchdog tripped"
                    break
            time.sleep(0.020)
    finally:
        if status is None:
            try:
                os.kill(child.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            _, status, final = os.wait4(child.pid, 0)
        child.returncode = os.waitstatus_to_exitcode(status)
    print(f"test_wall_seconds={time.monotonic() - start:.3f} peak_rss_bytes={final.ru_maxrss} "
          f"test_exit={child.returncode}", flush=True)
    if failure or final.ru_maxrss >= RSS_LIMIT or child.returncode:
        raise SystemExit(failure or "test failed or measured peak RSS exceeded limit")


if __name__ == "__main__":
    main()
