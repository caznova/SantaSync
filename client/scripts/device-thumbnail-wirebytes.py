#!/usr/bin/env python3
"""Scoped Android API36 instrumentation harness for ThumbnailFocusDeviceTest.

Starts a private ADB server, a private API36 AVD, and two fresh single-vault
ssync-server peers (one per isolated named test). Archives APKs, hashes, logs,
and verifies real measured wire POST body bytes, framed lengths, 96 SHA-256
hashes, and 0 per-item blob GETs. Cleans up only owned processes and temp dirs.
"""
from __future__ import annotations

import argparse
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
TEST_CLASS = f"{PKG}.ThumbnailFocusDeviceTest"
SYSTEM_IMAGE = "system-images;android-36;default;arm64-v8a"
AVD_NAME = "ssync-api36-wirebytes"
TESTS = [
    ("budgeted", "budgetedGridDrainsInOneOrTwoBatches"),
    ("browser", "browserSwitchPrioritizesLargeThumbnailsAndDrainsSmallOnes"),
    ("fallback", "oversizedAndMixedThumbnailFallback"),
]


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
    for port in range(5554, 5682, 2):
        try:
            with socket.socket() as a, socket.socket() as b:
                a.bind(("127.0.0.1", port))
                b.bind(("127.0.0.1", port + 1))
            return port
        except OSError:
            continue
    raise RuntimeError("No free emulator console port in 5554..5680")


def until(label: str, timeout_s: float, pred, interval: float = 0.5):
    deadline = time.monotonic() + timeout_s
    last_err = None
    while time.monotonic() < deadline:
        try:
            if pred():
                return
        except Exception as e:
            last_err = e
        time.sleep(interval)
    msg = f"Timed out after {timeout_s}s waiting for {label}"
    if last_err is not None:
        msg += f" (last error: {last_err})"
    raise RuntimeError(msg)


def stop_proc(proc: sp.Popen | None, timeout_s: float = 20.0):
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=timeout_s)
    except sp.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=10)


def build_env() -> dict[str, str]:
    env = os.environ.copy()
    home = Path.home()
    jdk = Path(env.get("JAVA_HOME", ""))
    default_jdk = home / ".local/opt/ssync-android/jdk/Contents/Home"
    if not (jdk / "bin/java").is_file() and (default_jdk / "bin/java").is_file():
        env["JAVA_HOME"] = str(default_jdk)
    sdk = Path(env.get("ANDROID_HOME") or env.get("ANDROID_SDK_ROOT") or home / "Library/Android/sdk")
    env["ANDROID_HOME"] = str(sdk)
    env["ANDROID_SDK_ROOT"] = str(sdk)
    ndk = Path(env.get("ANDROID_NDK_HOME") or sdk / "ndk/28.2.13676358")
    env["ANDROID_NDK_HOME"] = str(ndk)
    extra_path = [
        str(home / ".cargo/bin"),
        str(Path(env["JAVA_HOME"]) / "bin"),
        str(sdk / "platform-tools"),
        str(sdk / "cmdline-tools/latest/bin"),
        str(sdk / "emulator"),
    ]
    env["PATH"] = ":".join(extra_path) + ":" + env.get("PATH", "")
    return env


def run_checked(cmd: list[str], env: dict[str, str], cwd: Path | None = None,
                timeout: int = 300, stdin_data: str | None = None) -> str:
    res = sp.run(
        cmd,
        cwd=cwd,
        env=env,
        input=stdin_data,
        text=True,
        capture_output=True,
        timeout=timeout,
    )
    if res.returncode != 0:
        raise RuntimeError(
            f"Command failed ({res.returncode}): {' '.join(cmd)}\n"
            f"stdout:\n{res.stdout}\nstderr:\n{res.stderr}"
        )
    return res.stdout.strip()


def verify_logs(out_dir: Path, peers: list[dict]) -> dict:
    assert len(peers) == len(TESTS)
    assert len({p["data_dir"] for p in peers}) == len(TESTS), "Peers did not use distinct data dirs"
    assert len({p["port"] for p in peers}) == len(TESTS), "Peers did not use distinct ports"
    assert len({p["token_sha256"] for p in peers}) == len(TESTS), "Peers did not use distinct tokens"

    parsed = {}
    for slug, expected_frames in [("budgeted", "[4, 92]"), ("browser", "[4, 4, 2]")]:
        log_path = out_dir / f"instr-{slug}.log"
        text = log_path.read_text(encoding="utf-8")
        assert "OK (1 test)" in text, f"{slug}: missing 'OK (1 test)' in {log_path}"
        assert "INSTRUMENTATION_CODE: -1" in text, f"{slug}: missing INSTRUMENTATION_CODE: -1"
        assert "FAILURES!!!" not in text, f"{slug}: unexpected FAILURES!!!"

        m_wire = re.search(
            r"INSTRUMENTATION_STATUS: thumbnailWire=POST request/response body bytes:\[([^\]]+)\] "
            r"totals:(\d+)/(\d+) frames:(\[[^\]]+\]) jpegBytes:(\d+) observedBlobGets:(\d+)",
            text,
        )
        assert m_wire, f"{slug}: missing/malformed thumbnailWire in {log_path}"
        pairs_raw, req_total_s, resp_total_s, frames_s, jpeg_bytes_s, blob_gets_s = m_wire.groups()
        pairs = [(int(a), int(b)) for a, b in re.findall(r"\((\d+),\s*(\d+)\)", pairs_raw)]
        req_total, resp_total, jpeg_bytes, blob_gets = (
            int(req_total_s),
            int(resp_total_s),
            int(jpeg_bytes_s),
            int(blob_gets_s),
        )
        assert pairs and all(a > 0 and b > 0 for a, b in pairs), f"{slug}: non-positive body pairs {pairs}"
        assert sum(a for a, _ in pairs) == req_total and req_total > 0
        assert sum(b for _, b in pairs) == resp_total and resp_total > 0
        assert frames_s == expected_frames, f"{slug}: expected frames {expected_frames}, got {frames_s}"
        assert jpeg_bytes > 0, f"{slug}: jpegBytes must be positive"
        assert blob_gets == 0, f"{slug}: observedBlobGets must be 0, got {blob_gets}"

        entry = {
            "pairs": pairs,
            "request_bytes_total": req_total,
            "response_bytes_total": resp_total,
            "frames": frames_s,
            "jpeg_bytes": jpeg_bytes,
            "observed_blob_gets": blob_gets,
        }
        if slug == "budgeted":
            m_grid = re.search(r"INSTRUMENTATION_STATUS: budgetedGrid=(.+)", text)
            assert m_grid, f"{slug}: missing budgetedGrid line"
            grid_line = m_grid.group(1).strip()
            for token in (
                "thumbs:96",
                "batches:2(4,92)",
                "perItemGets:0",
                "bytes:sha256:96/96",
                "reserve:NoSpace",
                "stale:zeroed",
                "focus:switched",
            ):
                assert token in grid_line, f"{slug}: missing {token!r} in {grid_line!r}"
            entry["budgetedGrid"] = grid_line
        else:
            m_stale = re.search(r"INSTRUMENTATION_STATUS: thumbnailStale=(.+)", text)
            assert m_stale, f"{slug}: missing thumbnailStale line"
            stale_line = m_stale.group(1).strip()
            assert "retained:4@rev" in stale_line and "zeroed:" in stale_line
            entry["thumbnailStale"] = stale_line
        parsed[slug] = entry

    fb_log = out_dir / "instr-fallback.log"
    fb_text = fb_log.read_text(encoding="utf-8")
    assert "OK (1 test)" in fb_text, f"fallback: missing 'OK (1 test)' in {fb_log}"
    assert "INSTRUMENTATION_CODE: -1" in fb_text, "fallback: missing INSTRUMENTATION_CODE: -1"
    assert "FAILURES!!!" not in fb_text, "fallback: unexpected FAILURES!!!"
    m_fb = re.search(
        r"INSTRUMENTATION_STATUS: thumbnailFallback="
        r"estimatedBudget:(\d+) mixedReqResp:(\d+)/(\d+) contractedGets:(\d+) "
        r"noSpaceReqResp:(\d+)/(\d+) noSpacePublished:(\d+) "
        r"oversizeReqResp:(\d+)/(\d+) oversizeGet:(\d+)/(\d+) "
        r"oversizeGood:(\d+) oversizeBadFailed:(\d+) oversizeBadCached:(\d+) "
        r"overCapReqDeclared:(\d+)/(\d+) overCapCap:(\d+) overCapErr:(\S+) overCapPublished:(\d+) "
        r"nextNormalReqResp:(\d+)/(\d+) nextNormalSha256:(\d+)/(\d+) "
        r"totalBatchPosts:(\d+) totalBlobGets:(\d+)",
        fb_text,
    )
    assert m_fb, f"fallback: missing/malformed thumbnailFallback in {fb_log}"
    (
        est_budget, mixed_req, mixed_resp, contracted_gets,
        ns_req, ns_resp, ns_pub,
        os_req, os_resp, os_get, os_cap,
        os_good, os_bad_failed, os_bad_cached,
        oc_req, oc_decl, oc_cap, oc_err, oc_pub,
        nxt_req, nxt_resp, nxt_ok, nxt_total,
        tot_posts, tot_gets,
    ) = m_fb.groups()
    est_budget_i, mixed_req_i, mixed_resp_i = int(est_budget), int(mixed_req), int(mixed_resp)
    ns_req_i, ns_resp_i, ns_pub_i = int(ns_req), int(ns_resp), int(ns_pub)
    os_req_i, os_resp_i, os_get_i, os_cap_i = int(os_req), int(os_resp), int(os_get), int(os_cap)
    oc_req_i, oc_decl_i, oc_cap_i, oc_pub_i = int(oc_req), int(oc_decl), int(oc_cap), int(oc_pub)
    nxt_req_i, nxt_resp_i = int(nxt_req), int(nxt_resp)
    assert est_budget_i == 16384
    assert mixed_req_i == 9 + 67 * 6
    assert est_budget_i < mixed_resp_i <= oc_cap_i, "mixed batch must exceed soft estimate while staying under hard 32 MiB cap"
    assert int(contracted_gets) == 2
    assert ns_req_i == 9 + 67 * 3 and ns_resp_i > 100_000 and ns_pub_i == 0
    assert os_req_i == 9 + 67 * 4 and os_resp_i > 0
    assert os_cap_i == 1_048_576 + 41 and os_get_i == os_cap_i + 1
    assert int(os_good) == 3 and int(os_bad_failed) == 1 and int(os_bad_cached) == 0
    assert oc_req_i == 9 + 67 * 2 and oc_cap_i == 32 * 1024 * 1024 and oc_decl_i == oc_cap_i + 1 and oc_pub_i == 0
    assert nxt_req_i == 9 + 67 * 2 and nxt_resp_i > 0 and int(nxt_ok) == 2 and int(nxt_total) == 2
    assert int(tot_posts) == 7 and int(tot_gets) == 3
    parsed["fallback"] = {
        "estimated_dispatch_budget_bytes": est_budget_i,
        "mixed_batch": {"request_bytes": mixed_req_i, "response_bytes": mixed_resp_i},
        "contracted_fallback_gets": int(contracted_gets),
        "nospace_resize": {"request_bytes": ns_req_i, "response_bytes": ns_resp_i, "published_blobs": ns_pub_i},
        "oversize_fallback": {
            "request_bytes": os_req_i,
            "response_bytes": os_resp_i,
            "fallback_get_bytes": os_get_i,
            "hard_thumb_cap_bytes": os_cap_i,
            "good_delivered": int(os_good),
            "bad_failed": int(os_bad_failed),
            "bad_cached": int(os_bad_cached),
        },
        "batch_response_hard_cap": {
            "request_bytes": oc_req_i,
            "declared_response_bytes": oc_decl_i,
            "hard_batch_cap_bytes": oc_cap_i,
            "error": oc_err,
            "published_blobs": oc_pub_i,
        },
        "next_normal_preview": {
            "request_bytes": nxt_req_i,
            "response_bytes": nxt_resp_i,
            "sha256_verified": f"{nxt_ok}/{nxt_total}",
        },
        "total_batch_posts": int(tot_posts),
        "total_blob_gets": int(tot_gets),
    }
    return parsed


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--server-bin", required=True, type=Path, help="Path to release ssync-server binary")
    ap.add_argument("--out", required=True, type=Path, help="Directory to archive evidence logs and hashes")
    ap.add_argument("--skip-build", action="store_true", help="Skip Gradle APK build if APKs already exist")
    args = ap.parse_args()

    repo = Path(__file__).resolve().parent.parent
    server_bin = args.server_bin.resolve()
    if not (server_bin.is_file() and os.access(server_bin, os.X_OK)):
        raise SystemExit(f"Executable ssync-server not found at {server_bin}")

    out_dir = args.out.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    env = build_env()

    sdk = Path(env["ANDROID_SDK_ROOT"])
    sysimg_dir = sdk / "system-images/android-36/default/arm64-v8a"
    if not sysimg_dir.is_dir():
        raise SystemExit(f"Missing API36 arm64-v8a system image at {sysimg_dir}")

    app_apk_src = repo / "android/app/build/outputs/apk/debug/app-debug.apk"
    test_apk_src = repo / "android/app/build/outputs/apk/androidTest/debug/app-debug-androidTest.apk"
    jni_arm = repo / "android/app/src/main/jniLibs/arm64-v8a/libssync_android.so"

    if not args.skip_build or not (app_apk_src.is_file() and test_apk_src.is_file()):
        if not jni_arm.is_file():
            print("Building Android native libraries...", flush=True)
            with (out_dir / "native-build.log").open("w") as f:
                sp.run(["./scripts/build-android-libs.sh"], cwd=repo, env=env, stdout=f, stderr=sp.STDOUT, check=True)
        print("Building debug and androidTest APKs...", flush=True)
        with (out_dir / "apk-build.log").open("w") as f:
            sp.run(
                [
                    "./gradlew",
                    "--no-daemon",
                    "--max-workers=4",
                    "-Pkotlin.compiler.execution.strategy=in-process",
                    ":app:assembleDebug",
                    ":app:assembleDebugAndroidTest",
                ],
                cwd=repo / "android",
                env=env,
                stdout=f,
                stderr=sp.STDOUT,
                check=True,
            )

    apks_dir = out_dir / "apks"
    apks_dir.mkdir(exist_ok=True)
    app_apk = apks_dir / "app-debug.apk"
    test_apk = apks_dir / "app-debug-androidTest.apk"
    shutil.copy2(app_apk_src, app_apk)
    shutil.copy2(test_apk_src, test_apk)

    app_sha = sha256_file(app_apk)
    test_sha = sha256_file(test_apk)
    server_sha = sha256_file(server_bin)
    (out_dir / "apk.sha256").write_text(
        f"{app_sha}  apks/app-debug.apk\n{test_sha}  apks/app-debug-androidTest.apk\n",
        encoding="utf-8",
    )
    (out_dir / "server.sha256").write_text(f"{server_sha}  {server_bin}\n", encoding="utf-8")

    with contextlib.ExitStack() as stack:
        tmp_root = Path(stack.enter_context(tempfile.TemporaryDirectory(dir="/tmp", prefix="sswb-")))
        avd_home = tmp_root / "avd"
        avd_home.mkdir()
        adb_port = free_port()
        emu_port = free_emulator_port()
        serial = f"emulator-{emu_port}"

        dev_env = env.copy()
        dev_env.pop("ADB_SERVER_SOCKET", None)
        dev_env["ANDROID_AVD_HOME"] = str(avd_home)
        dev_env["ANDROID_ADB_SERVER_PORT"] = str(adb_port)

        print(f"Creating private API36 AVD {AVD_NAME} in {avd_home}...", flush=True)
        run_checked(
            [
                str(sdk / "cmdline-tools/latest/bin/avdmanager"),
                "create",
                "avd",
                "--force",
                "-n",
                AVD_NAME,
                "-k",
                SYSTEM_IMAGE,
            ],
            env=dev_env,
            stdin_data="no\n",
            timeout=120,
        )

        print(f"Starting private ADB server on port {adb_port}...", flush=True)
        adb_log = stack.enter_context((out_dir / "adb.log").open("w"))
        adb_proc = sp.Popen(["adb", "server", "nodaemon"], env=dev_env, stdout=adb_log, stderr=sp.STDOUT)
        stack.callback(stop_proc, adb_proc, 10.0)

        def adb_listening():
            if adb_proc.poll() is not None:
                raise RuntimeError(f"Owned adb server exited ({adb_proc.returncode})")
            with socket.create_connection(("127.0.0.1", adb_port), 0.5):
                return True

        until("private ADB server", 60, adb_listening)

        print(f"Starting private API36 emulator {serial}...", flush=True)
        emu_log = stack.enter_context((out_dir / "emulator.log").open("w"))
        emu_proc = sp.Popen(
            [
                str(sdk / "emulator/emulator"),
                "-avd",
                AVD_NAME,
                "-port",
                str(emu_port),
                "-no-window",
                "-no-audio",
                "-no-boot-anim",
                "-no-snapshot",
                "-gpu",
                "host",
                "-cores",
                "2",
                "-memory",
                "4096",
            ],
            env=dev_env,
            stdout=emu_log,
            stderr=sp.STDOUT,
        )

        def shutdown_emu():
            if emu_proc.poll() is None:
                sp.run(["adb", "-s", serial, "emu", "kill"], env=dev_env, capture_output=True, timeout=15)
            stop_proc(emu_proc, 30.0)

        stack.callback(shutdown_emu)

        def adb(*a: str, timeout: int = 120) -> str:
            return run_checked(["adb", "-s", serial, *a], env=dev_env, timeout=timeout)

        def emu_connected():
            if emu_proc.poll() is not None:
                raise RuntimeError(f"Owned emulator exited ({emu_proc.returncode}); see {out_dir / 'emulator.log'}")
            res = sp.run(["adb", "-s", serial, "get-state"], env=dev_env, text=True, capture_output=True, timeout=10)
            return res.returncode == 0 and res.stdout.strip() == "device"

        until("emulator ADB registration", 180, emu_connected, interval=1.0)

        def boot_ready():
            if emu_proc.poll() is not None:
                raise RuntimeError(f"Owned emulator exited during boot; see {out_dir / 'emulator.log'}")
            bc = sp.run(
                ["adb", "-s", serial, "shell", "getprop", "sys.boot_completed"],
                env=dev_env,
                text=True,
                capture_output=True,
                timeout=10,
            )
            if bc.returncode != 0 or bc.stdout.strip() != "1":
                return False
            ce = sp.run(
                ["adb", "-s", serial, "shell", "getprop", "sys.user.0.ce_available"],
                env=dev_env,
                text=True,
                capture_output=True,
                timeout=10,
            )
            if ce.returncode != 0 or ce.stdout.strip() != "true":
                return False
            usr = sp.run(
                ["adb", "-s", serial, "shell", "am", "get-started-user-state", "0"],
                env=dev_env,
                text=True,
                capture_output=True,
                timeout=10,
            )
            if usr.returncode != 0 or usr.stdout.strip() != "RUNNING_UNLOCKED":
                return False
            pm = sp.run(
                ["adb", "-s", serial, "shell", "pm", "path", "android"],
                env=dev_env,
                text=True,
                capture_output=True,
                timeout=10,
            )
            return pm.returncode == 0 and "package:" in pm.stdout

        until("Android boot_completed + RUNNING_UNLOCKED + package manager", 240, boot_ready, interval=2.0)
        adb("shell", "am", "wait-for-broadcast-barrier", timeout=180)

        for setting in ("window_animation_scale", "transition_animation_scale", "animator_duration_scale"):
            adb("shell", "settings", "put", "global", setting, "0")
        adb("shell", "svc", "power", "stayon", "true")
        adb("shell", "input", "keyevent", "KEYCODE_WAKEUP")
        adb("shell", "wm", "dismiss-keyguard")
        adb("shell", "input", "keyevent", "KEYCODE_HOME")

        def launcher_ready():
            dump = adb("shell", "dumpsys", "window", "displays", timeout=15)
            m = re.search(r"mCurrentFocus=([^\n]+)", dump)
            return bool(m and "launcher" in m.group(1).lower())

        until("launcher window focused", 120, launcher_ready, interval=1.0)

        print("Installing archived APKs...", flush=True)
        adb("install", "-r", "-g", str(app_apk), timeout=180)
        adb("install", "-r", "-g", str(test_apk), timeout=180)

        peers_meta = []
        for slug, method in TESTS:
            peer_dir = tmp_root / f"peer-{slug}"
            data_dir = peer_dir / "data"
            data_dir.mkdir(parents=True)
            token = secrets.token_hex(24)
            token_file = peer_dir / "token"
            token_file.write_text(token + "\n", encoding="utf-8")
            port = free_port()

            adb("shell", "pm", "clear", PKG)
            adb("shell", "pm", "grant", PKG, "android.permission.POST_NOTIFICATIONS")
            srv_env = {k: v for k, v in os.environ.items() if not k.startswith("SSYNC_")}
            srv_env["SSYNC_TOKENS_FILE"] = str(token_file)
            srv_log_path = out_dir / f"server-{slug}.log"
            with srv_log_path.open("w") as srv_log:
                srv_proc = sp.Popen(
                    [str(server_bin), "--listen", f"127.0.0.1:{port}", "--data-dir", str(data_dir)],
                    env=srv_env,
                    stdout=srv_log,
                    stderr=sp.STDOUT,
                )
            try:
                def healthy():
                    if srv_proc.poll() is not None:
                        raise RuntimeError(f"ssync-server ({slug}) exited ({srv_proc.returncode})")
                    with urllib.request.urlopen(f"http://127.0.0.1:{port}/v1/health", timeout=2) as r:
                        return json.load(r).get("status") == "ok"

                until(f"ssync-server {slug} health", 30, healthy, interval=0.25)
                adb("reverse", f"tcp:{port}", f"tcp:{port}")
                try:
                    print(f"Running isolated test {method} against fresh peer 127.0.0.1:{port}...", flush=True)
                    inst_cmd = [
                        "adb",
                        "-s",
                        serial,
                        "shell",
                        "am",
                        "instrument",
                        "-w",
                        "-r",
                        "-e",
                        "class",
                        f"{TEST_CLASS}#{method}",
                        "-e",
                        "url",
                        f"http://127.0.0.1:{port}",
                        "-e",
                        "token",
                        token,
                        f"{PKG}.test/androidx.test.runner.AndroidJUnitRunner",
                    ]
                    inst_res = sp.run(inst_cmd, env=dev_env, text=True, capture_output=True, timeout=300)
                    log_text = inst_res.stdout + (("\n" + inst_res.stderr) if inst_res.stderr else "")
                    (out_dir / f"instr-{slug}.log").write_text(log_text, encoding="utf-8")
                    if inst_res.returncode != 0:
                        raise RuntimeError(f"Instrumentation {method} exited {inst_res.returncode}")
                finally:
                    sp.run(["adb", "-s", serial, "reverse", "--remove", f"tcp:{port}"], env=dev_env, capture_output=True)
            finally:
                stop_proc(srv_proc, 15.0)

            peers_meta.append(
                {
                    "test": method,
                    "slug": slug,
                    "port": port,
                    "data_dir": str(data_dir),
                    "token_sha256": hashlib.sha256(token.encode()).hexdigest(),
                    "adb_port": adb_port,
                    "emulator_serial": serial,
                }
            )

        (out_dir / "peers.json").write_text(json.dumps(peers_meta, indent=2) + "\n", encoding="utf-8")
        verified = verify_logs(out_dir, peers_meta)
        (out_dir / "verified.json").write_text(json.dumps(verified, indent=2) + "\n", encoding="utf-8")

        client_sha = run_checked(["git", "rev-parse", "--short", "HEAD"], env=env, cwd=repo)
        fb = verified["fallback"]
        summary = (
            f"Client commit {client_sha}. Private API36 AVD {AVD_NAME} ({serial}, private ADB port {adb_port}), "
            f"fresh single-vault ssync-server peer per isolated test.\n"
            f"- app-debug.apk sha256: {app_sha}\n"
            f"- app-debug-androidTest.apk sha256: {test_sha}\n"
            f"- ssync-server sha256: {server_sha}\n"
            f"- budgetedGridDrainsInOneOrTwoBatches: {verified['budgeted']['budgetedGrid']}\n"
            f"  wire: pairs={verified['budgeted']['pairs']} totals={verified['budgeted']['request_bytes_total']}/{verified['budgeted']['response_bytes_total']} "
            f"frames={verified['budgeted']['frames']} jpegBytes={verified['budgeted']['jpeg_bytes']} observedBlobGets={verified['budgeted']['observed_blob_gets']}\n"
            f"- browserSwitchPrioritizesLargeThumbnailsAndDrainsSmallOnes: {verified['browser']['thumbnailStale']}\n"
            f"  wire: pairs={verified['browser']['pairs']} totals={verified['browser']['request_bytes_total']}/{verified['browser']['response_bytes_total']} "
            f"frames={verified['browser']['frames']} jpegBytes={verified['browser']['jpeg_bytes']} observedBlobGets={verified['browser']['observed_blob_gets']}\n"
            f"- oversizedAndMixedThumbnailFallback: totalBatchPosts={fb['total_batch_posts']} totalBlobGets={fb['total_blob_gets']}\n"
            f"  estimated dispatch budget ({fb['estimated_dispatch_budget_bytes']} B) vs hard limits (thumb {fb['oversize_fallback']['hard_thumb_cap_bytes']} B, batch {fb['batch_response_hard_cap']['hard_batch_cap_bytes']} B):\n"
            f"  - mixed batch req/resp={fb['mixed_batch']['request_bytes']}/{fb['mixed_batch']['response_bytes']} B (exceeded soft estimate, stayed within hard caps); contractedGets={fb['contracted_fallback_gets']}\n"
            f"  - NoSpace claim.resize req/resp={fb['nospace_resize']['request_bytes']}/{fb['nospace_resize']['response_bytes']} B published={fb['nospace_resize']['published_blobs']}\n"
            f"  - oversize GET fallback batch req/resp={fb['oversize_fallback']['request_bytes']}/{fb['oversize_fallback']['response_bytes']} B get={fb['oversize_fallback']['fallback_get_bytes']} B (> {fb['oversize_fallback']['hard_thumb_cap_bytes']} B) good={fb['oversize_fallback']['good_delivered']} badFailed={fb['oversize_fallback']['bad_failed']} badCached={fb['oversize_fallback']['bad_cached']}\n"
            f"  - batch >32 MiB hard cap req/declared={fb['batch_response_hard_cap']['request_bytes']}/{fb['batch_response_hard_cap']['declared_response_bytes']} B err={fb['batch_response_hard_cap']['error']} published={fb['batch_response_hard_cap']['published_blobs']}\n"
            f"  - next normal preview req/resp={fb['next_normal_preview']['request_bytes']}/{fb['next_normal_preview']['response_bytes']} B sha256={fb['next_normal_preview']['sha256_verified']}\n"
            f"- Scope note: W4 scanner omitted for this scoped gate; isolated disposable peer and AVD per run.\n"
        )
        (out_dir / "SUMMARY.md").write_text(summary, encoding="utf-8")
        print("\n=== VERIFIED ===\n" + summary, flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
