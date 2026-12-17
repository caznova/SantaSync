#!/usr/bin/env python3
"""Strict first-denial Mac caller regression against a pinned real server.

SSYNC_SERVER_BIN, SSYNC_DAEMON_BIN, SSYNC_DAEMON_SHA256 (trusted build
record), and SSYNC_EVIDENCE_DIR are required. Server is pinned to exact 3a94.
No response fabrication: proxy only records real HTTP requests/429 headers.
The setup occupancy probe bypasses the daemon/proxy (and its admission state).
"""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import random
import socket
import subprocess
import threading
import tempfile
import time
import sys
import urllib.error
import urllib.request

# Loading fixture code must not leave __pycache__ in a source worktree.
sys.dont_write_bytecode = True

spec = importlib.util.spec_from_file_location(
    "vfs_fixture", Path(__file__).with_name("test-vfs-upload-cooldown-real.py"))
vfs = importlib.util.module_from_spec(spec)
spec.loader.exec_module(vfs)
# Fail closed before creating evidence or starting any server/helper, even -O.
# The caller-supplied daemon digest is checked first so each pin is testable alone.
hashes = {}
for binary, expected in (
    (vfs.DAEMON_BIN, os.environ["SSYNC_DAEMON_SHA256"]),
    (vfs.SERVER_BIN, "cff5ab9deb566dfa0ce2e24d8ae80eb0c5b57883797eaed08b0a73094f895c5e"),
):
    hashes[binary] = hashlib.sha256(Path(binary).read_bytes()).hexdigest()
    if hashes[binary] != expected:
        raise SystemExit(f"unverified binary: {binary}")
ROOT = Path(os.environ["SSYNC_EVIDENCE_DIR"])
ROOT.mkdir(parents=True, exist_ok=False)
(ROOT / "binary-hashes.json").write_text(json.dumps(hashes, indent=2))


def hold_slot(port, evidence):
    s = socket.create_connection(("127.0.0.1", port), timeout=5)
    s.sendall((f"POST /v1/log HTTP/1.1\r\nHost: localhost\r\n"
               f"Authorization: Bearer {vfs.TOKEN}\r\n"
               f"X-Ssync-Record-Id: {'11' * 16}\r\n"
               "Content-Length: 100\r\n\r\npart").encode())
    # A separate raw fixture request proves the held slot is occupied, rather
    # than hoping a fixed sleep scheduled the incomplete POST. It cannot arm
    # the daemon's shared floor. Probe route is distinct from measured blobs.
    try:
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            request = urllib.request.Request(
                f"http://127.0.0.1:{port}/v1/log", data=b"probe",
                headers={"Authorization": f"Bearer {vfs.TOKEN}",
                         "X-Ssync-Record-Id": "22" * 16})
            try:
                response = urllib.request.urlopen(request, timeout=1)
            except urllib.error.HTTPError as e:
                response = e
            with response:
                body = response.read().decode()
                with open(evidence / "occupancy.jsonl", "a") as out:
                    out.write(json.dumps({"t": time.monotonic(), "status": response.code,
                                          "headers": dict(response.headers), "body": body}) + "\n")
                if response.code == 429:
                    assert json.loads(body)["error"]["code"] == "upload_busy", body
                    assert response.headers["Retry-After"] == "1"
                    return s
            time.sleep(0.01)
        raise AssertionError("could not prove real upload slot occupancy")
    except BaseException:
        s.close()
        raise


class Proxy(vfs.WireProxy):
    def __init__(self, port, evidence, partial=False):
        self.log = open(evidence / "wire.jsonl", "w", buffering=1)
        self.partial = partial
        self.evidence = evidence
        self.put_lock = threading.Lock()
        self.put_connections = set()
        self.put_count = 0
        self.held_slot = None
        super().__init__(port)

    def emit(self, ev):
        if (self.partial and ev["kind"] == "req" and ev["method"] == "PUT"
                and ev["path"].startswith("/v1/blobs/")):
            # Serialize genuine PUTs only in the ACK-preservation case. The
            # second request cannot reach the server until the first genuine ACK;
            # then occupy the real slot before forwarding, never fake a 429.
            assert self.put_lock.acquire(timeout=10), "PUT barrier timeout"
            self.put_connections.add(ev["cid"])
            self.put_count += 1
            if self.put_count == 2:
                self.held_slot = hold_slot(self.target_port, self.evidence)
        super().emit(ev)
        self.log.write(json.dumps(ev) + "\n")
        if self.partial and ev["kind"] == "resp" and ev["cid"] in self.put_connections:
            self.put_connections.remove(ev["cid"])
            self.put_lock.release()


class Client(vfs.AsyncDaemonClient):
    def __init__(self, state, evidence):
        self.log = open(evidence / "ipc.jsonl", "w", buffering=1)
        super().__init__(str(state))
        self.stderr_log = open(evidence / "daemon.stderr", "w", buffering=1)
        self.stderr_thread = threading.Thread(target=self.drain_stderr, daemon=True)
        self.stderr_thread.start()

    def drain_stderr(self):
        for line in self.proc.stderr:
            self.stderr_log.write(line)

    def call(self, method, params, timeout=15):
        t = time.monotonic()
        result = super().call(method, params, timeout)
        self.log.write(json.dumps({"method": method, "start": t, "end": time.monotonic(),
                                  "reply": "<session-key redacted>" if method == "export_session_key" else result}) + "\n")
        return result


def busy(reply, exact=False):
    assert not reply["ok"], reply
    error = reply["error"]
    assert error["code"] == "upload_busy" and error["message"] == "upload busy", reply
    assert 0 < error["retry_after_ms"] <= 1000, reply
    if exact:
        assert error == {"code": "upload_busy", "message": "upload busy", "retry_after_ms": 1000}, reply


def uploads(proxy):
    return [e for e in proxy.snapshot_events() if e["kind"] == "req"
            and e["method"] in ("PUT", "POST") and e["path"].startswith("/v1/blobs/")]


def case(mode):
    evidence = ROOT / mode
    evidence.mkdir()
    runtime = tempfile.TemporaryDirectory(prefix="fb-", dir="/tmp")
    state = Path(runtime.name) / "state"
    state.mkdir(mode=0o700)
    ops = evidence / "ops.toml"
    ops.write_text("[limits]\nrequests_per_second=1000\nrequest_burst=1000\n"
                   "global_requests_per_second=1000\nglobal_request_burst=1000\n"
                   "uploads_per_credential=1\nuploads_global=1\n")
    port = vfs.free_port()
    out = open(evidence / "server.stdout", "w")
    err = open(evidence / "server.stderr", "w")
    server = subprocess.Popen([vfs.SERVER_BIN, "--data-dir", str(Path(runtime.name) / "server"),
                               "--listen", f"127.0.0.1:{port}", "--enable-limits",
                               "--audit-json", "--ops-config-file", str(ops)],
                              env={**os.environ, "SSYNC_TOKENS": vfs.TOKEN}, stdout=out, stderr=err)
    daemon = proxy = stalled = None
    try:
        vfs.wait_server(port, server)
        proxy = Proxy(port, evidence, partial=mode == "partial_ack")
        daemon = Client(state, evidence)
        init = daemon.call("init_vault", {"url": f"http://127.0.0.1:{proxy.port}",
                          "token": vfs.TOKEN, "device_name": "firstbusy",
                          "password": "isolated-test-password"})
        assert init["ok"], init
        folder = daemon.call("create_folder", {"name": "Q"})["result"]["id"]
        key = daemon.call("export_session_key", {})["result"]["session_key_b64"]
        payload = (random.Random(571).randbytes(16 * 1024 * 1024) if mode == "partial_ack"
                   else random.Random(571).randbytes(96 * 1024) if mode == "single_blob" else b"B" * 5000)
        source = evidence / "source.bin"
        source.write_bytes(payload)
        print(mode, "fixture_sha256", hashlib.sha256(payload).hexdigest(), flush=True)
        enq = daemon.call("transfer_enqueue", {"local_path": str(source), "parent_id": folder, "name": "a.bin"})
        assert enq["ok"], enq
        initial = enq["result"]
        job_id, node_id = initial["id"], initial["node_id"]
        assert initial["bytes_done"] == 0
        stalled = hold_slot(port, evidence) if mode != "partial_ack" else None
        proxy.clear_events()
        start = time.monotonic()
        denied = daemon.call("transfer_run_queue", {"max_jobs": 4})
        end = time.monotonic()
        busy(denied, exact=True)
        assert end - start < 1.0, (mode, end - start)
        requests = uploads(proxy)
        denials = [e for e in proxy.snapshot_events() if e["kind"] == "429_rx"]
        acknowledged = set()
        ack_bytes = 0
        if mode == "partial_ack":
            assert len(requests) == 4 and len(denials) == 3, (requests, denials)
            assert len({r["path"] for r in requests}) == 4, requests
            acknowledged = {requests[0]["path"]}
            assert any(e["kind"] == "resp" and e["cid"] == requests[0]["cid"]
                       and 200 <= e["status"] < 300 for e in proxy.snapshot_events())
            ack_bytes = 4 * 1024 * 1024
            stalled = proxy.held_slot
        else:
            assert len(requests) == len(denials) == 1, (requests, denials)
        if mode == "single_blob":
            assert requests[0]["method"] == "PUT" and requests[0]["content_length"] > 65536, requests
        elif mode == "batch":
            assert requests[0]["path"] == "/v1/blobs/batch", requests
        floor = denials[0]["t"]
        print(mode, f"first denial {(end-start)*1000:.3f}ms", requests, flush=True)
        stalled.close()
        stalled = None
        def job():
            reply = daemon.call("transfer_list", {})
            assert reply["ok"], reply
            row = next(j for j in reply["result"]["jobs"] if j["id"] == job_id)
            assert row["node_id"] == node_id
            return row
        assert job()["state"] == "queued" and job()["bytes_done"] == ack_bytes
        proxy.clear_events()
        assert daemon.call("lock", {})["ok"]
        if mode == "partial_ack":
            daemon.close()
            (evidence / "queued-reopen").mkdir()
            daemon = Client(state, evidence / "queued-reopen")
            assert daemon.call("unlock_session_key", {"session_key_b64": key})["ok"]
            assert job()["state"] == "queued" and job()["bytes_done"] == ack_bytes
            # Process-scoped admission is not asserted across process restart.
            # Journal survival is; wait out the original wire floor before retry.
        else:
            assert daemon.call("unlock_session_key", {"session_key_b64": key})["ok"]
        remaining = 1000
        for _ in range(0 if mode == "partial_ack" else 3):
            reply = daemon.call("transfer_run_queue", {"max_jobs": 4})
            busy(reply)
            assert reply["error"]["retry_after_ms"] <= remaining
            remaining = reply["error"]["retry_after_ms"]
        if mode != "partial_ack":
            busy(daemon.call("upload_file", {"local_path": str(source), "parent_id": folder,
                 "relative_path": "legacy.bin", "thumbnails": False, "job_id": "gated"}))
        assert time.monotonic() < floor + 1.0, "missed original active floor"
        assert not uploads(proxy), uploads(proxy)
        assert job()["state"] == "queued" and job()["bytes_done"] == ack_bytes
        time.sleep(max(0, floor + 1.08 - time.monotonic()))
        recovered = daemon.call("transfer_run_queue", {"max_jobs": 4})
        assert recovered["ok"] and recovered["result"]["done"] == 1, recovered
        retry = uploads(proxy)
        expected_puts = 3 if mode == "partial_ack" else 1
        assert len(retry) == expected_puts and all(r["t"] - floor >= 1.0 for r in retry), retry
        assert not acknowledged.intersection(r["path"] for r in retry), retry
        final = job()
        assert final["state"] == "done" and final["bytes_done"] == len(payload), final
        assert daemon.call("transfer_run_queue", {"max_jobs": 4})["result"]["done"] == 0
        children = daemon.call("list_children", {"parent_id": folder})["result"]["items"]
        assert len(children) == 1 and children[0]["name"] == "a.bin" and children[0]["id"] == node_id, children
        assert len(uploads(proxy)) == expected_puts
        # Reopen the actual on-disk vault in a fresh daemon; completed job stays
        # the same and does not republish. No enqueue/resume occurs after denial.
        daemon.close()
        (evidence / "reopen").mkdir()
        daemon = Client(state, evidence / "reopen")
        assert daemon.call("unlock_session_key", {"session_key_b64": key})["ok"]
        assert job() == final
        assert daemon.call("transfer_run_queue", {"max_jobs": 4})["result"]["done"] == 0
        assert len(uploads(proxy)) == expected_puts
        exported = Path(runtime.name) / "exported.bin"
        result = daemon.call("export_file", {"id": node_id, "dest_path": str(exported)})
        assert result["ok"], result
        assert hashlib.sha256(exported.read_bytes()).digest() == hashlib.sha256(payload).digest()
        print(mode, f"PASS same job/node, queued {ack_bytes} -> done {len(payload)}, retry gap={retry[0]['t']-floor:.6f}s", flush=True)
    finally:
        if stalled:
            stalled.close()
        if daemon:
            daemon.close()
        if proxy:
            if proxy.held_slot:
                proxy.held_slot.close()
            proxy.close()
        server.terminate()
        try:
            server.wait(timeout=5)
        except subprocess.TimeoutExpired:
            server.kill()
            server.wait(timeout=5)
        out.close()
        err.close()
        runtime.cleanup()


if __name__ == "__main__":
    for mode in ("single_blob", "batch", "partial_ack"):
        case(mode)
