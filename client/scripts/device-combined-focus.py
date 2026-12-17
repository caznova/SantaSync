#!/usr/bin/env python3
"""Scoped API36 instrumentation harness for MixedLoadDeviceTest.

Runs the named mixed UI/worker test on an owned API 36 emulator with a fresh
ssync-server peer. Archives exact commit SHA, APK hashes, server hash, one
named result and trace. Cleans only owned resources.
"""
import contextlib
import hashlib
import json
import os
import re
import secrets
import shutil
import socket
import subprocess as sp
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

PKG = "io.acaz.ssync"
TEST_CLASS = "io.acaz.ssync.MixedLoadDeviceTest"
TESTS = [("mixed-load", "mixedLoadRetainsPerLaneProgressAcrossBrowserFocusSwitch")]
AVD_NAME = "ssync-combined-api36"
SYSTEM_IMAGE = "system-images;android-36;default;arm64-v8a"
SYSIMG_DIR = "system-images/android-36/default/arm64-v8a"


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def free_emulator_port() -> int:
    for port in range(5554, 5680, 2):
        with socket.socket() as s:
            try:
                s.bind(("127.0.0.1", port))
                return port
            except OSError:
                continue
    raise RuntimeError("No free emulator port")


def until(label: str, timeout_s: float, pred, interval: float = 0.5):
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        if pred():
            return
        time.sleep(interval)
    raise RuntimeError(f"Timeout waiting for {label}")


def stop_proc(proc: sp.Popen | None, timeout_s: float = 20.0):
    if proc is None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=timeout_s)
    except sp.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5)


def build_env() -> dict[str, str]:
    env = dict(os.environ)
    env["JAVA_HOME"] = "/Users/acaz/.local/opt/ssync-android/jdk/Contents/Home"
    env["ANDROID_HOME"] = "/Users/acaz/Library/Android/sdk"
    env["ANDROID_SDK_ROOT"] = "/Users/acaz/Library/Android/sdk"
    env["ANDROID_NDK_HOME"] = "/Users/acaz/Library/Android/sdk/ndk/28.2.13676358"
    env["PATH"] = (
        str(Path.home() / ".cargo/bin")
        + ":" + env["JAVA_HOME"] + "/bin"
        + ":/Users/acaz/.local/opt/ssync-android/gradle-9.6.0/bin"
        + ":/Users/acaz/Library/Android/sdk/platform-tools"
        + ":/Users/acaz/Library/Android/sdk/cmdline-tools/latest/bin"
        + ":" + env.get("PATH", "")
    )
    return env


def run_checked(cmd: list[str], env: dict[str, str], cwd: Path | None = None,
                stdin_data: str | None = None, timeout: int = 120) -> str:
    res = sp.run(cmd, env=env, cwd=cwd, input=stdin_data,
                 text=True, capture_output=True, timeout=timeout)
    if res.returncode != 0:
        raise RuntimeError(f"Command failed ({res.returncode}): {' '.join(cmd)}\n{res.stdout}\n{res.stderr}")
    return res.stdout


def main() -> int:
    import argparse
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--server-bin", required=True, type=Path)
    ap.add_argument("--out", required=True, type=Path)
    ap.add_argument("--skip-build", action="store_true")
    args = ap.parse_args()

    repo = Path(__file__).resolve().parent.parent
    server_bin = args.server_bin.resolve()
    if not (server_bin.is_file() and os.access(server_bin, os.X_OK)):
        raise SystemExit(f"Executable ssync-server not found at {server_bin}")

    out_dir = args.out.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    env = build_env()

    sdk = Path(env["ANDROID_SDK_ROOT"])
    sysimg_dir = sdk / SYSIMG_DIR
    if not sysimg_dir.is_dir():
        raise SystemExit(f"Missing API36 arm64-v8a system image at {sysimg_dir}")

    app_apk_src = repo / "android/app/build/outputs/apk/debug/app-debug.apk"
    test_apk_src = repo / "android/app/build/outputs/apk/androidTest/debug/app-debug-androidTest.apk"

    if not args.skip_build or not (app_apk_src.is_file() and test_apk_src.is_file()):
        print("Building APKs...", flush=True)
        with (out_dir / "apk-build.log").open("w") as f:
            sp.run(["./gradlew", "--no-daemon", "assembleDebug", "assembleDebugAndroidTest"],
                   cwd=repo / "android", env=env, stdout=f, stderr=sp.STDOUT, check=True)

    app_apk = out_dir / "apks" / "app-debug.apk"
    test_apk = out_dir / "apks" / "app-debug-androidTest.apk"
    app_apk.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(app_apk_src, app_apk)
    shutil.copy2(test_apk_src, test_apk)

    commit_sha = run_checked(["git", "rev-parse", "HEAD"], env=env, cwd=repo).strip()
    app_sha = sha256_file(app_apk)
    test_sha = sha256_file(test_apk)
    server_sha = sha256_file(server_bin)
    (out_dir / "apk.sha256").write_text(
        f"{app_sha}  apks/app-debug.apk\n{test_sha}  apks/app-debug-androidTest.apk\n")
    (out_dir / "server.sha256").write_text(f"{server_sha}  {server_bin}\n")
    (out_dir / "commit.txt").write_text(commit_sha + "\n")

    with contextlib.ExitStack() as stack:
        tmp_root = Path(stack.enter_context(tempfile.TemporaryDirectory(dir="/tmp", prefix="sscombined-")))
        avd_home = tmp_root / "avd"
        avd_home.mkdir()
        adb_port = free_port()
        emu_port = free_emulator_port()
        serial = f"emulator-{emu_port}"

        dev_env = env.copy()
        dev_env.pop("ADB_SERVER_SOCKET", None)
        dev_env["ANDROID_AVD_HOME"] = str(avd_home)
        dev_env["ANDROID_ADB_SERVER_PORT"] = str(adb_port)

        print(f"Creating private API36 AVD {AVD_NAME}...", flush=True)
        run_checked(
            [str(sdk / "cmdline-tools/latest/bin/avdmanager"), "create", "avd", "--force",
             "-n", AVD_NAME, "-k", SYSTEM_IMAGE],
            env=dev_env, stdin_data="no\n", timeout=120)

        print(f"Starting private ADB server on port {adb_port}...", flush=True)
        adb_log = stack.enter_context((out_dir / "adb.log").open("w"))
        adb_proc = sp.Popen(["adb", "server", "nodaemon"], env=dev_env, stdout=adb_log, stderr=sp.STDOUT)
        stack.callback(stop_proc, adb_proc, 10.0)

        def adb_listening():
            if adb_proc.poll() is not None:
                raise RuntimeError(f"Owned adb server exited ({adb_proc.returncode})")
            try:
                with socket.create_connection(("127.0.0.1", adb_port), 0.5):
                    return True
            except OSError:
                return False

        until("private ADB server", 60, adb_listening)

        print(f"Starting private API36 emulator {serial}...", flush=True)
        emu_log = stack.enter_context((out_dir / "emulator.log").open("w"))
        emu_proc = sp.Popen(
            [str(sdk / "emulator/emulator"), "-avd", AVD_NAME, "-port", str(emu_port),
             "-no-window", "-no-audio", "-no-boot-anim", "-no-snapshot",
             "-gpu", "host", "-cores", "2", "-memory", "4096"],
            env=dev_env, stdout=emu_log, stderr=sp.STDOUT)

        def shutdown_emu():
            if emu_proc.poll() is None:
                sp.run(["adb", "-s", serial, "emu", "kill"], env=dev_env, capture_output=True, timeout=15)
            stop_proc(emu_proc, 30.0)

        stack.callback(shutdown_emu)

        def adb(*a: str, timeout: int = 120) -> str:
            return run_checked(["adb", "-s", serial, *a], env=dev_env, timeout=timeout)

        def emu_connected():
            if emu_proc.poll() is not None:
                raise RuntimeError(f"Owned emulator exited ({emu_proc.returncode})")
            res = sp.run(["adb", "-s", serial, "get-state"], env=dev_env, text=True, capture_output=True, timeout=10)
            return res.returncode == 0 and res.stdout.strip() == "device"

        until("emulator ADB registration", 180, emu_connected, interval=1.0)

        def boot_ready():
            if emu_proc.poll() is not None:
                raise RuntimeError(f"Owned emulator exited during boot")
            for prop, val in [("sys.boot_completed", "1"), ("sys.user.0.ce_available", "true")]:
                r = sp.run(["adb", "-s", serial, "shell", "getprop", prop], env=dev_env,
                           text=True, capture_output=True, timeout=10)
                if r.returncode != 0 or r.stdout.strip() != val:
                    return False
            r = sp.run(["adb", "-s", serial, "shell", "am", "get-started-user-state", "0"],
                       env=dev_env, text=True, capture_output=True, timeout=10)
            return r.returncode == 0 and r.stdout.strip() == "RUNNING_UNLOCKED"

        until("boot_completed + RUNNING_UNLOCKED", 240, boot_ready, interval=2.0)
        adb("shell", "am", "wait-for-broadcast-barrier", timeout=180)

        for setting in ("window_animation_scale", "transition_animation_scale", "animator_duration_scale"):
            adb("shell", "settings", "put", "global", setting, "0")
        adb("shell", "svc", "power", "stayon", "true")
        adb("shell", "input", "keyevent", "KEYCODE_WAKEUP")
        adb("shell", "wm", "dismiss-keyguard")
        adb("shell", "input", "keyevent", "KEYCODE_HOME")

        print("Installing APKs...", flush=True)
        adb("install", "-r", "-g", str(app_apk), timeout=180)
        adb("install", "-r", "-g", str(test_apk), timeout=180)

        slug, method = TESTS[0]
        peer_dir = tmp_root / f"peer-{slug}"
        data_dir = peer_dir / "data"
        data_dir.mkdir(parents=True)
        token = secrets.token_hex(24)
        token_file = peer_dir / "token"
        token_file.write_text(token + "\n")
        port = free_port()

        adb("shell", "pm", "clear", PKG)
        adb("shell", "pm", "grant", PKG, "android.permission.POST_NOTIFICATIONS")
        srv_env = {k: v for k, v in os.environ.items() if not k.startswith("SSYNC_")}
        srv_env["SSYNC_TOKENS_FILE"] = str(token_file)
        srv_log_path = out_dir / f"server-{slug}.log"
        with srv_log_path.open("w") as srv_log:
            srv_proc = sp.Popen(
                [str(server_bin), "--listen", f"127.0.0.1:{port}", "--data-dir", str(data_dir)],
                env=srv_env, stdout=srv_log, stderr=sp.STDOUT)
        try:
            def healthy():
                if srv_proc.poll() is not None:
                    raise RuntimeError(f"ssync-server exited ({srv_proc.returncode}); see {srv_log_path}")
                try:
                    with urllib.request.urlopen(f"http://127.0.0.1:{port}/v1/health", timeout=2) as r:
                        return json.load(r).get("status") == "ok"
                except OSError:
                    return False

            until(f"ssync-server {slug} health", 30, healthy, interval=0.25)
            adb("reverse", f"tcp:{port}", f"tcp:{port}")
            try:
                print(f"Running {method} against fresh peer 127.0.0.1:{port}...", flush=True)
                inst_cmd = [
                    "adb", "-s", serial, "shell", "am", "instrument", "-w", "-r",
                    "-e", "class", f"{TEST_CLASS}#{method}",
                    "-e", "url", f"http://127.0.0.1:{port}",
                    "-e", "token", token,
                    f"{PKG}.test/androidx.test.runner.AndroidJUnitRunner",
                ]
                inst_res = sp.run(inst_cmd, env=dev_env, text=True, capture_output=True, timeout=300)
                log_text = inst_res.stdout + (("\n" + inst_res.stderr) if inst_res.stderr else "")
                (out_dir / f"instr-{slug}.log").write_text(log_text)

                # extract checkpoint
                m = re.search(r"mixedLoadCheckpoint=(.+)", log_text)
                checkpoint = m.group(1).strip() if m else None
                ok = "OK (1 test)" in log_text and inst_res.returncode == 0
                if not ok:
                    raise RuntimeError(f"Instrumentation {method} failed (rc={inst_res.returncode})")
                print(f"PASS: {method}", flush=True)
                if checkpoint:
                    print(f"  checkpoint: {checkpoint}", flush=True)
            finally:
                sp.run(["adb", "-s", serial, "reverse", "--remove", f"tcp:{port}"],
                       env=dev_env, capture_output=True)
        finally:
            stop_proc(srv_proc, 15.0)

        peers_meta = [{
            "test": method, "slug": slug, "port": port,
            "data_dir": str(data_dir),
            "token_sha256": hashlib.sha256(token.encode()).hexdigest(),
            "adb_port": adb_port, "emulator_serial": serial,
        }]
        (out_dir / "peers.json").write_text(json.dumps(peers_meta, indent=2) + "\n")

    # summary
    summary = f"""# Mixed UI/Worker Combined-Focus Evidence

- Client commit: `{commit_sha}`
- App APK sha256: `{app_sha}`
- Test APK sha256: `{test_sha}`
- Server binary sha256: `{server_sha}`
- Test: `{TEST_CLASS}#{method}`
- Result: **PASS** (OK (1 test))
- Checkpoint: `{checkpoint if checkpoint else 'N/A'}`

Per-lane retained progress/bytes asserted without global cross-lane ordering.
"""
    (out_dir / "SUMMARY.md").write_text(summary)
    print(f"Evidence archived to {out_dir}", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
