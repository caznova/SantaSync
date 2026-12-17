#!/usr/bin/env python3
"""
Real-server + real-daemon Retry-After regression (no deployment).
Set SSYNC_SERVER_BIN and SSYNC_DAEMON_BIN to built binaries.
Uses an isolated temporary vault/server with a single held upload slot. Frees
that slot BEFORE retrying to prove the helper gates IPC locally, checks session
lock/unlock and both legacy/durable directions, then verifies expiry recovery.

The Mac durable caller opts into Core R3's `Defer` policy, so the first refusal
is returned immediately on both upload lanes:
- single_blob: a deterministic incompressible 96 KiB fixture (sealed size above
  Core's 64 KiB batch threshold) is refused once on `blob_put`;
- batch: a 5,000-byte fixture is refused once on `blob_batch`.
Each case then makes exactly one legacy `upload_file` denial (`blob_put`). The
server audit must show exactly those two pre-entry denials, in that route
order. Each denial starts a gated window; a read-only audit marker just before
recovery ends it. No upload may reach the server inside either window. Python 3.9+ compatible (eager annotations, no PEP 604 unions).

Usage: [SSYNC_AUDIT_LOG=path] test-upload-cooldown-real.py [--mode single_blob|batch|both]
With --mode both (default) and SSYNC_AUDIT_LOG set, each case writes
`<root>-<mode><ext>`.
"""
import argparse
import hashlib
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from typing import List, Optional

TOKEN = "REAL-SERVER-ADVERSARIAL-TOKEN-0123456789abcdef0123456789"


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def wait_server(port: int, proc: subprocess.Popen, timeout: float = 10.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            err = proc.stderr.read() if proc.stderr else ""
            raise RuntimeError(f"ssync-server exited rc={proc.returncode}: {err}")
        try:
            with urllib.request.urlopen(f"http://127.0.0.1:{port}/v1/health", timeout=0.5) as r:
                if r.status == 200:
                    return
        except Exception:
            time.sleep(0.05)
    raise RuntimeError("ssync-server did not become healthy in time")


class DaemonClient:
    def __init__(self, binary: str, state_dir: str):
        self.proc = subprocess.Popen(
            [binary, "--state-dir", state_dir],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
        )
        self.next_id = 1
        self.events = []

    def call(self, method: str, params: dict) -> dict:
        req_id = self.next_id
        self.next_id += 1
        line = json.dumps({"id": req_id, "method": method, "params": params})
        assert self.proc.stdin is not None
        self.proc.stdin.write(line + "\n")
        self.proc.stdin.flush()
        assert self.proc.stdout is not None
        while True:
            raw = self.proc.stdout.readline()
            if not raw:
                err = self.proc.stderr.read() if self.proc.stderr else ""
                raise RuntimeError(f"daemon EOF while waiting for id={req_id}; stderr={err}")
            msg = json.loads(raw)
            if "event" in msg:
                self.events.append(msg)
                continue
            if msg.get("id") == req_id:
                return msg

    def close(self):
        try:
            if self.proc.stdin:
                self.proc.stdin.close()
            self.proc.wait(timeout=5)
        except Exception:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=3)
            except Exception:
                self.proc.kill()


def open_stalled_upload(port: int) -> socket.socket:
    """Hold the single upload slot in ssync-server with an incomplete POST /log body."""
    s = socket.create_connection(("127.0.0.1", port), timeout=5.0)
    req = (
        f"POST /v1/log HTTP/1.1\r\n"
        f"Host: 127.0.0.1:{port}\r\n"
        f"Authorization: Bearer {TOKEN}\r\n"
        f"X-Ssync-Record-Id: {'11' * 16}\r\n"
        f"Content-Type: application/octet-stream\r\n"
        f"Content-Length: 100\r\n"
        f"\r\n"
        f"part"
    )
    s.sendall(req.encode("ascii"))
    time.sleep(0.2)
    return s


MODES = ("single_blob", "batch")
# Server audit `route` of each expected pre-entry denial, in request order.
EXPECTED_ROUTES = {
    "single_blob": ["blob_put", "blob_put"],
    "batch": ["blob_batch", "blob_put"],
}


def incompressible_bytes(size: int) -> bytes:
    chunks = []
    remaining = size
    counter = 0
    while remaining > 0:
        digest = hashlib.sha256(counter.to_bytes(4, "little")).digest()
        chunks.append(digest[:remaining])
        remaining -= len(digest)
        counter += 1
    return b"".join(chunks)


def fixture_bytes(mode: str) -> bytes:
    if mode == "single_blob":
        # Above Core's 64 KiB sealed batch-lane threshold even after compression.
        return incompressible_bytes(96 * 1024)
    if mode == "batch":
        return b"\x42" * 5000
    raise ValueError(f"unsupported mode: {mode}")


def mark_recovery(port: int):
    """A read-only request distinguishable in the audit before each recovery RPC."""
    req = urllib.request.Request(
        f"http://127.0.0.1:{port}/v1/blobs/{'00' * 32}",
        headers={"Authorization": f"Bearer {TOKEN}"},
    )
    try:
        with urllib.request.urlopen(req, timeout=5):
            raise AssertionError("unexpectedly found marker blob in isolated vault")
    except urllib.error.HTTPError as err:
        with err:
            if err.code != 404:
                raise

def audit_requests(audit_lines: List[str]) -> List[dict]:
    entries = []
    for line in audit_lines:
        try:
            entry = json.loads(line)
        except ValueError:
            continue
        if isinstance(entry, dict) and entry.get("event") == "request_end":
            entries.append(entry)
    entries.sort(key=lambda entry: entry["request"])
    return entries


def check_audit(mode: str, audit_lines: List[str]) -> List[str]:
    entries = audit_requests(audit_lines)
    denials = [e for e in entries if e.get("outcome") == "pre_entry_denied"]
    routes = [e["route"] for e in denials]
    expected = EXPECTED_ROUTES[mode]
    if routes != expected:
        raise AssertionError(
            f"mode={mode}: expected pre_entry_denied route sequence {expected}, got {routes}"
        )
    starts = [e["request"] for e in denials]
    ends = [e["request"] for e in entries if e["route"] == "blob_get" and e.get("status") == 404]
    if len(ends) != 2 or not starts[0] < ends[0] < starts[1] < ends[1]:
        raise AssertionError(f"mode={mode}: missing or misplaced recovery markers {ends} for {starts}")
    for start, end in zip(starts, ends):
        for e in entries:
            if start < e["request"] < end and e["route"] in (
                "blob_put", "blob_batch", "log_append", "vault_put", "checkpoint_put",
            ):
                raise AssertionError(f"mode={mode}: upload in gated window ({start}, {end}): {e}")
    return routes


def mode_audit_path(audit_log: Optional[str], mode_arg: str, mode: str) -> Optional[str]:
    if audit_log and mode_arg == "both":
        root, ext = os.path.splitext(audit_log)
        return f"{root}-{mode}{ext}"
    return audit_log


def run_case(mode: str, audit_log_path: Optional[str] = None):
    if not __debug__:
        raise SystemExit("cooldown regression requires assertions; disable Python optimization")
    if mode not in MODES:
        raise ValueError(f"unsupported mode: {mode}")
    server_bin = os.environ["SSYNC_SERVER_BIN"]
    daemon_bin = os.environ["SSYNC_DAEMON_BIN"]
    print(f"=== Running real-server cooldown case: mode={mode} ===")
    with tempfile.TemporaryDirectory(prefix="ssync-real-adv-") as tmp:
        data_dir = os.path.join(tmp, "server-data")
        state_dir = os.path.join(tmp, "daemon-state")
        os.makedirs(data_dir)
        os.makedirs(state_dir, mode=0o700)

        ops_path = os.path.join(tmp, "ops.toml")
        with open(ops_path, "w") as f:
            f.write(
                "[limits]\n"
                "requests_per_second = 100\n"
                "request_burst = 100\n"
                "global_requests_per_second = 100\n"
                "global_request_burst = 100\n"
                "auth_denials_per_second = 10\n"
                "auth_denial_burst = 10\n"
                "uploads_per_credential = 1\n"
                "uploads_global = 1\n"
            )

        port = free_port()
        env = os.environ.copy()
        env["SSYNC_TOKENS"] = TOKEN
        server = subprocess.Popen(
            [
                server_bin,
                "--data-dir", data_dir,
                "--listen", f"127.0.0.1:{port}",
                "--enable-limits",
                "--audit-json",
                "--ops-config-file", ops_path,
            ],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        daemon = None
        stalled = None
        try:
            wait_server(port, server)
            print(f"[PASS] Real ssync-server healthy on 127.0.0.1:{port} (uploads_global=1, uploads_per_credential=1)")

            daemon = DaemonClient(daemon_bin, state_dir)
            init = daemon.call("init_vault", {
                "url": f"http://127.0.0.1:{port}",
                "token": TOKEN,
                "device_name": "adv-mac",
                "password": "secure-test-password",
            })
            assert init["ok"], f"init_vault failed: {init}"
            print(f"[PASS] init_vault ok: keys={sorted(init['result'].keys())}")

            folder = daemon.call("create_folder", {"name": "Q"})
            assert folder["ok"], f"create_folder failed: {folder}"
            folder_id = folder["result"]["id"]

            small_file = os.path.join(tmp, "a.bin")
            with open(small_file, "wb") as f:
                f.write(fixture_bytes(mode))

            enq = daemon.call("transfer_enqueue", {
                "local_path": small_file,
                "parent_id": folder_id,
                "name": "a.bin",
            })
            assert enq["ok"], f"transfer_enqueue failed: {enq}"
            job_id = enq["result"]["id"]
            print(f"[PASS] transfer_enqueue ok: job_id={job_id} state={enq['result']['state']}")

            # Hold the single server upload slot.
            stalled = open_stalled_upload(port)

            t0 = time.monotonic()
            run1 = daemon.call("transfer_run_queue", {"max_jobs": 4})
            t1 = time.monotonic()
            print(f"[INFO] run1 ({(t1 - t0)*1000:.1f}ms): {json.dumps(run1)}")
            assert not run1["ok"], f"expected upload_busy, got {run1}"
            assert run1["error"] == {
                "code": "upload_busy",
                "message": "upload busy",
                "retry_after_ms": 1000,
            }, f"unexpected error envelope: {run1['error']}"
            assert t1 - t0 < 1.0, f"Core R3 must defer 429 immediately without inline retries (took {t1 - t0:.3f}s)"
            print(f"[PASS] Real server 429 upload_busy ({mode}) -> exact daemon IPC envelope; Core R3 deferred immediately")

            # Verify durable row stayed Queued with 0 bytes done.
            lst = daemon.call("transfer_list", {})
            job = [j for j in lst["result"]["jobs"] if j["id"] == job_id][0]
            assert job["state"] == "queued" and job["bytes_done"] == 0, f"unexpected job state: {job}"
            print(f"[PASS] Durable job preserved: state={job['state']}, bytes_done={job['bytes_done']}")

            # Free the slot BEFORE retrying: any request reaching the real server
            # now would succeed. A busy reply proves local admission, not another 429.
            stalled.close()
            stalled = None
            time.sleep(0.1)
            # Exercise lifecycle without expensive password KDF during the 1s window.
            key = daemon.call("export_session_key", {})["result"]["session_key_b64"]
            assert daemon.call("lock", {})["ok"]
            assert daemon.call("unlock_session_key", {"session_key_b64": key})["ok"]
            del key

            # Immediate direct IPC inside the original Retry-After window.
            t2 = time.monotonic()
            run2 = daemon.call("transfer_run_queue", {"max_jobs": 4})
            t3 = time.monotonic()
            gap_before_run2_ms = (t2 - t1) * 1000.0
            print(f"[INFO] run2 (duration={(t3 - t2)*1000:.1f}ms, gap_after_run1={gap_before_run2_ms:.1f}ms): {json.dumps(run2)}")
            assert not run2["ok"] and run2["error"]["code"] == "upload_busy"
            assert gap_before_run2_ms < 900, "test failed to exercise active deadline"
            assert 0 < run2["error"]["retry_after_ms"] < 1000
            print("[PASS] Direct IPC still gated after slot release AND lock/session-key unlock")

            # The slot is free; legacy upload_file must also be gated locally.
            one_shot = os.path.join(tmp, "legacy.bin")
            with open(one_shot, "wb") as f:
                f.write(b"\x99" * 1024)
            up = daemon.call("upload_file", {
                "local_path": one_shot,
                "parent_id": folder_id,
                "relative_path": "legacy.bin",
                "conflict_policy": "keep_both",
                "thumbnails": False,
                "job_id": "legacy-1",
            })
            print(f"[INFO] legacy upload_file: {json.dumps(up)}")
            assert not up["ok"] and up["error"]["code"] == "upload_busy", up
            assert 0 < up["error"]["retry_after_ms"] < 1000
            print("[PASS] Legacy upload_file shares the active durable cooldown")

            # Repeated denials must not extend/restart the deadline.
            for _ in range(3):
                repeated = daemon.call("transfer_run_queue", {"max_jobs": 4})
                assert not repeated["ok"] and repeated["error"]["code"] == "upload_busy"
                assert repeated["error"]["retry_after_ms"] <= run2["error"]["retry_after_ms"]
            time.sleep(max(0, t1 + 1.05 - time.monotonic()))

            mark_recovery(port)
            run3 = daemon.call("transfer_run_queue", {"max_jobs": 4})
            print(f"[INFO] run3 after slot release: ok={run3['ok']} done={run3.get('result', {}).get('done')}")
            assert run3["ok"] and run3["result"]["done"] == 1, f"expected recovery done=1, got {run3}"
            children = daemon.call("list_children", {"parent_id": folder_id})
            names = [it["name"] for it in children["result"]["items"]]
            assert names == ["a.bin"], f"unexpected children: {names}"
            print(f"[PASS] Clean recovery only after deadline: done=1, children={names}")

            # Reverse direction: a genuine legacy denial must gate durable IPC too.
            stalled = open_stalled_upload(port)
            denied = daemon.call("upload_file", {
                "local_path": one_shot, "parent_id": folder_id,
                "relative_path": "legacy.bin", "thumbnails": False, "job_id": "legacy-2",
            })
            assert not denied["ok"] and denied["error"]["retry_after_ms"] == 1000, denied
            legacy_deadline = time.monotonic() + 1.05
            stalled.close()
            stalled = None
            time.sleep(0.1)
            assert daemon.call("transfer_enqueue", {
                "local_path": one_shot, "parent_id": folder_id, "name": "legacy.bin",
            })["ok"]
            blocked = daemon.call("transfer_run_queue", {"max_jobs": 4})
            assert not blocked["ok"] and blocked["error"]["code"] == "upload_busy", blocked
            time.sleep(max(0, legacy_deadline - time.monotonic()))
            mark_recovery(port)
            recovered = daemon.call("transfer_run_queue", {"max_jobs": 4})
            assert recovered["ok"] and recovered["result"]["done"] == 1, recovered
            print("[PASS] Real legacy denial gates durable IPC; recovery after expiry")

        finally:
            if stalled is not None:
                try:
                    stalled.close()
                except Exception:
                    pass
            if daemon is not None:
                daemon.close()
            server.terminate()
            try:
                out, err = server.communicate(timeout=5)
            except Exception:
                server.kill()
                out, err = server.communicate()
            audit_lines = (out + "\n" + err).splitlines()
            if audit_log_path:
                with open(audit_log_path, "w") as log:
                    log.write(out + "\n" + err)
                print(f"[AUDIT] Full {mode} server log saved to {audit_log_path}")
            if sys.exc_info()[0] is None:
                routes = check_audit(mode, audit_lines)
                print(f"[PASS] Server audit ({mode}): route sequence {routes}; no upload requests in either gated window")


def main():
    parser = argparse.ArgumentParser(description="Real-server Retry-After regression")
    parser.add_argument("--mode", choices=["single_blob", "batch", "both"], default="both")
    args = parser.parse_args()
    modes = list(MODES) if args.mode == "both" else [args.mode]
    audit_log = os.environ.get("SSYNC_AUDIT_LOG")
    for mode in modes:
        run_case(mode, mode_audit_path(audit_log, args.mode, mode))


if __name__ == "__main__":
    main()
