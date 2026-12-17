#!/usr/bin/env python3
"""
Real server + daemon VFS admission regressions (no deployment).
Set SSYNC_SERVER_BIN and SSYNC_DAEMON_BIN. Requires working macOS NFS mounts;
mount failure is a test failure, never a skipped success. Isolated temp vaults.
Derived from the independent R3 remediation review's wire-trace reproducer.
Asserts cross-lane gating, masked cancellation, no-op unmount/flush, dirty
lock/unmount retention, background gating, and eligible retry wire timing.
"""
import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

SERVER_BIN = os.environ["SSYNC_SERVER_BIN"]
DAEMON_BIN = os.environ["SSYNC_DAEMON_BIN"]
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


class WireProxy:
    def __init__(self, target_port: int):
        self.target_port = target_port
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("127.0.0.1", 0))
        self.port = self.sock.getsockname()[1]
        self.sock.listen(64)
        self.stop_event = threading.Event()
        self.events = []
        self.lock = threading.Lock()
        self.conn_seq = 0
        self.request_methods = {}
        self.hold_next_429 = False
        self.held_429_seen = threading.Event()
        self.release_429 = threading.Event()
        self.accept_thread = threading.Thread(target=self._accept_loop, daemon=True)
        self.accept_thread.start()

    def arm_429_hold(self):
        with self.lock:
            self.hold_next_429 = True
            self.held_429_seen.clear()
            self.release_429.clear()

    def emit(self, ev: dict):
        ev.setdefault("t", time.monotonic())
        with self.lock:
            self.events.append(ev)

    def clear_events(self):
        with self.lock:
            self.events.clear()

    def snapshot_events(self):
        with self.lock:
            return list(self.events)

    def _accept_loop(self):
        self.sock.settimeout(0.2)
        while not self.stop_event.is_set():
            try:
                client_sock, _ = self.sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            with self.lock:
                self.conn_seq += 1
                cid = self.conn_seq
            threading.Thread(target=self._handle_conn, args=(cid, client_sock), daemon=True).start()

    def _handle_conn(self, cid: int, client_sock: socket.socket):
        try:
            server_sock = socket.create_connection(("127.0.0.1", self.target_port), timeout=5.0)
        except OSError:
            client_sock.close()
            return
        t1 = threading.Thread(target=self._pump, args=(cid, client_sock, server_sock, "req"), daemon=True)
        t2 = threading.Thread(target=self._pump, args=(cid, server_sock, client_sock, "resp"), daemon=True)
        t1.start()
        t2.start()
        t1.join()
        t2.join()
        for s in (client_sock, server_sock):
            try:
                s.close()
            except OSError:
                pass

    def _pump(self, cid: int, src: socket.socket, dst: socket.socket, direction: str):
        buf = b""
        rem = 0
        chunked = False
        try:
            while True:
                data = src.recv(65536)
                if not data:
                    break
                buf += data
                while buf:
                    if rem > 0:
                        take = min(rem, len(buf))
                        dst.sendall(buf[:take])
                        buf = buf[take:]
                        rem -= take
                        continue
                    if chunked:
                        idx = buf.find(b"\r\n0\r\n\r\n")
                        if idx != -1:
                            end = idx + 7
                            dst.sendall(buf[:end])
                            buf = buf[end:]
                            chunked = False
                            continue
                        dst.sendall(buf)
                        buf = b""
                        continue
                    hdr_end = buf.find(b"\r\n\r\n")
                    if hdr_end == -1:
                        break
                    head = buf[:hdr_end + 4]
                    rest = buf[hdr_end + 4:]
                    lines = head.decode("iso-8859-1", errors="replace").split("\r\n")
                    first = lines[0]
                    headers = {}
                    for ln in lines[1:]:
                        if ":" in ln:
                            k, v = ln.split(":", 1)
                            headers[k.strip().lower()] = v.strip()
                    cl = int(headers["content-length"]) if "content-length" in headers else 0
                    is_chunked = "chunked" in headers.get("transfer-encoding", "").lower()

                    if direction == "req":
                        parts = first.split(" ")
                        method = parts[0] if len(parts) >= 1 else ""
                        path = parts[1] if len(parts) >= 2 else ""
                        self.request_methods[cid] = method
                        self.emit({"kind": "req", "cid": cid, "method": method, "path": path,
                                   "content_length": cl})
                        dst.sendall(head)
                        buf = rest
                        rem = cl
                        chunked = is_chunked
                    else:
                        parts = first.split(" ")
                        status = int(parts[1]) if len(parts) >= 2 and parts[1].isdigit() else 0
                        # HEAD advertises the object length, but has no response body.
                        if self.request_methods.get(cid) == "HEAD":
                            cl = 0
                            is_chunked = False
                        self.emit({"kind": "resp", "cid": cid, "status": status})
                        ra = headers.get("retry-after")
                        should_hold = False
                        if status == 429:
                            self.emit({"kind": "429_rx", "cid": cid, "status": status, "retry_after": ra})
                            with self.lock:
                                if self.hold_next_429:
                                    self.hold_next_429 = False
                                    should_hold = True
                        if should_hold:
                            self.held_429_seen.set()
                            self.release_429.wait(timeout=10.0)
                            self.emit({"kind": "429_released", "cid": cid})
                        dst.sendall(head)
                        buf = rest
                        rem = cl
                        chunked = is_chunked
        except OSError:
            pass
        finally:
            try:
                dst.shutdown(socket.SHUT_WR)
            except OSError:
                pass

    def close(self):
        self.stop_event.set()
        try:
            self.sock.close()
        except OSError:
            pass


class AsyncDaemonClient:
    def __init__(self, state_dir: str):
        self.proc = subprocess.Popen(
            [DAEMON_BIN, "--state-dir", state_dir],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
        )
        self.next_id = 1
        self.pending = {}
        self.events = []
        self.lock = threading.Lock()
        self.reader = threading.Thread(target=self._read_loop, daemon=True)
        self.reader.start()

    def _read_loop(self):
        assert self.proc.stdout is not None
        for line in self.proc.stdout:
            line = line.strip()
            if not line:
                continue
            msg = json.loads(line)
            if "id" in msg:
                with self.lock:
                    slot = self.pending.pop(msg["id"], None)
                if slot is not None:
                    ev, box = slot
                    box.append(msg)
                    ev.set()
            else:
                with self.lock:
                    self.events.append(msg)

    def send(self, method: str, params: dict):
        ev = threading.Event()
        box = []
        with self.lock:
            rid = self.next_id
            self.next_id += 1
            self.pending[rid] = (ev, box)
            assert self.proc.stdin is not None
            self.proc.stdin.write(json.dumps({"id": rid, "method": method, "params": params}) + "\n")
            self.proc.stdin.flush()
        return rid, ev, box

    def wait(self, ev, box, timeout=15.0):
        if not ev.wait(timeout=timeout):
            raise TimeoutError("daemon RPC timed out")
        return box[0]

    def call(self, method: str, params: dict, timeout=15.0):
        _, ev, box = self.send(method, params)
        return self.wait(ev, box, timeout=timeout)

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
    time.sleep(0.15)
    return s


def upload_reqs(events):
    return [
        e for e in events
        if e["kind"] == "req" and (e["path"] == "/v1/blobs/batch" or e["path"].startswith("/v1/blobs/"))
    ]


def check_unmount_window(t_denied, t_start, t_end, dirty):
    # Keep the strict completion-inside-floor oracle. A slow kernel unmount
    # must be diagnosed, not silently counted as cooldown coverage.
    dt = t_end - t_denied
    timing = (f"dirty={dirty} dt_from_429={dt:.6f}s "
              f"start_from_429={t_start - t_denied:.6f}s "
              f"unmount_duration={t_end - t_start:.6f}s floor=1.000000s")
    print(f"  [Case 5] {timing}", flush=True)
    assert dt < 1.0, f"missed active cooldown: {timing}"


def main():
    with tempfile.TemporaryDirectory(prefix="ssync-r3-rem-") as tmp:
        data_dir = os.path.join(tmp, "srv")
        state_dir = os.path.join(tmp, "st")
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

        srv_port = free_port()
        env = os.environ.copy()
        env["SSYNC_TOKENS"] = TOKEN
        server = subprocess.Popen(
            [
                SERVER_BIN,
                "--data-dir", data_dir,
                "--listen", f"127.0.0.1:{srv_port}",
                "--enable-limits",
                "--audit-json",
                "--ops-config-file", ops_path,
            ],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        proxy = None
        daemon = None
        stalled = None
        try:
            wait_server(srv_port, server)
            proxy = WireProxy(srv_port)
            print(f"[SETUP] real ssync-server binary={SERVER_BIN} on 127.0.0.1:{srv_port}, wire proxy on 127.0.0.1:{proxy.port}")

            daemon = AsyncDaemonClient(state_dir)
            init = daemon.call("init_vault", {
                "url": f"http://127.0.0.1:{proxy.port}",
                "token": TOKEN,
                "device_name": "r3-rem-review",
                "password": "review-test-password",
            })
            assert init["ok"], f"init_vault failed: {init}"
            folder = daemon.call("create_folder", {"name": "Adv"})
            assert folder["ok"], folder
            folder_id = folder["result"]["id"]
            session_key = daemon.call("export_session_key", {})["result"]["session_key_b64"]

            def mkfile(name, byte_val, size=4096):
                p = os.path.join(tmp, name)
                with open(p, "wb") as f:
                    f.write(bytes([byte_val]) * size)
                return p

            f_c1 = mkfile("c1.bin", 0x11)
            f_leg = mkfile("leg.bin", 0x22)
            f_c4 = mkfile("c4.bin", 0x44)
            imp_dir = os.path.join(tmp, "imp")
            os.makedirs(imp_dir)
            with open(os.path.join(imp_dir, "i.bin"), "wb") as f:
                f.write(b"\x33" * 2048)

            # ============================================================
            # CASE 1: Durable 429 -> slot release -> lock/unlock -> cross-lane + flush_uploads -> eligible retry
            # ============================================================
            print("\n=== CASE 1: Durable 429 + lock/unlock + cross-lane (upload_file, import_folder, flush_uploads) ===")
            proxy.clear_events()
            enq1 = daemon.call("transfer_enqueue", {"local_path": f_c1, "parent_id": folder_id, "name": "c1.bin"})
            assert enq1["ok"], enq1
            stalled = open_stalled_upload(srv_port)
            t0 = time.monotonic()
            r1 = daemon.call("transfer_run_queue", {"max_jobs": 4})
            t1 = time.monotonic()
            print(f"  run1 ({(t1-t0)*1000:.1f}ms): {json.dumps(r1)}")
            assert not r1["ok"] and r1["error"] == {"code": "upload_busy", "message": "upload busy", "retry_after_ms": 1000}, r1
            evs1 = proxy.snapshot_events()
            ups1 = upload_reqs(evs1)
            r429s1 = [e for e in evs1 if e["kind"] == "429_rx"]
            assert len(ups1) == 1 and len(r429s1) == 1, f"expected 1 wire upload & 1 429, got {ups1} / {r429s1}"
            t_429_c1 = r429s1[0]["t"]

            stalled.close(); stalled = None
            time.sleep(0.05)

            assert daemon.call("lock", {})["ok"]
            assert daemon.call("unlock_session_key", {"session_key_b64": session_key})["ok"]

            proxy.clear_events()
            r_same = daemon.call("transfer_run_queue", {"max_jobs": 4})
            r_up = daemon.call("upload_file", {
                "local_path": f_leg, "parent_id": folder_id, "relative_path": "leg.bin",
                "conflict_policy": "keep_both", "thumbnails": False, "job_id": "c1-leg",
            })
            r_imp = daemon.call("import_folder", {
                "local_path": imp_dir, "remote_dir": "/Adv/imp", "jobs": 1, "thumbnails": False,
            })
            r_flush = daemon.call("flush_uploads", {})
            print(f"  transfer_run_queue: {json.dumps(r_same)}")
            print(f"  upload_file:        {json.dumps(r_up)}")
            print(f"  import_folder:      {json.dumps(r_imp)}")
            print(f"  flush_uploads:      {json.dumps(r_flush)}")
            assert r_flush["ok"] and r_flush["result"]["flushed_files"] == 0, r_flush
            for label, r in [("same", r_same), ("upload_file", r_up), ("import_folder", r_imp)]:
                assert not r["ok"] and r["error"]["code"] == "upload_busy", f"{label} was not gated: {r}"
            gated_ups = upload_reqs(proxy.snapshot_events())
            assert len(gated_ups) == 0, f"expected 0 wire uploads during cooldown, got {gated_ups}"
            print("  [PASS] Case 1: 3 upload lanes gated; empty flush succeeds; 0 wire uploads")

            # ============================================================
            # CASE 2: Unmount regression during active 429 cooldown with 0 staged files
            # ============================================================
            print("\n=== CASE 2: unmount during active 429 cooldown with 0 dirty staged files ===")
            r_um = daemon.call("unmount", {})
            print(f"  unmount (0 staged files, active cooldown): {json.dumps(r_um)}")
            assert r_um["ok"], r_um
            assert time.monotonic() - t_429_c1 < 1.0, "missed active cooldown"
            print("  [PASS] Case 2: empty unmount succeeds inside cooldown")

            # Wait for expiry and confirm eligible retry succeeds >= 1.0s after 429
            time.sleep(max(0, t_429_c1 + 1.08 - time.monotonic()))
            proxy.clear_events()
            r_ok = daemon.call("transfer_run_queue", {"max_jobs": 4})
            evs_ok = proxy.snapshot_events()
            ups_ok = upload_reqs(evs_ok)
            assert r_ok["ok"] and r_ok["result"]["done"] == 1, r_ok
            gap = ups_ok[0]["t"] - t_429_c1
            print(f"  eligible retry succeeded: done=1, wire gap={gap:.3f}s (>=1.0s)")
            assert gap >= 1.0, f"wire gap too short: {gap}"

            # ============================================================
            # CASE 3: 429 held at wire on upload_file + cancel_upload -> cross-lane gating
            # ============================================================
            print("\n=== CASE 3: Adversarial 429 on upload_file + cancel_upload -> cross-lane gating ===")
            stalled = open_stalled_upload(srv_port)
            proxy.clear_events()
            proxy.arm_429_hold()
            _, ev_up, box_up = daemon.send("upload_file", {
                "local_path": f_c4, "parent_id": folder_id, "relative_path": "c4.bin",
                "conflict_policy": "keep_both", "thumbnails": False, "job_id": "c4-cancel",
            })
            assert proxy.held_429_seen.wait(timeout=5.0), "429 was not seen on wire"
            r_cancel = daemon.call("cancel_upload", {"job_id": "c4-cancel"})
            print(f"  cancel_upload: {json.dumps(r_cancel)}")
            proxy.release_429.set()
            r_up4 = daemon.wait(ev_up, box_up)
            print(f"  upload_file after cancel+429: {json.dumps(r_up4)}")
            assert r_cancel["ok"], r_cancel
            assert not r_up4["ok"] and r_up4["error"]["code"] == "cancelled", r_up4
            stalled.close(); stalled = None
            time.sleep(0.05)

            proxy.clear_events()
            enq4 = daemon.call("transfer_enqueue", {"local_path": f_c4, "parent_id": folder_id, "name": "c4-dur.bin"})
            assert enq4["ok"], enq4
            r_dur4 = daemon.call("transfer_run_queue", {"max_jobs": 4})
            r_imp4 = daemon.call("import_folder", {
                "local_path": imp_dir, "remote_dir": "/Adv/imp4", "jobs": 1, "thumbnails": False,
            })
            r_fl4 = daemon.call("flush_uploads", {})
            print(f"  transfer_run_queue: {json.dumps(r_dur4)}")
            print(f"  import_folder:      {json.dumps(r_imp4)}")
            print(f"  flush_uploads:      {json.dumps(r_fl4)}")
            assert not r_dur4["ok"] and r_dur4["error"]["code"] == "upload_busy", r_dur4
            assert not r_imp4["ok"] and r_imp4["error"]["code"] == "upload_busy", r_imp4
            assert r_fl4["ok"] and r_fl4["result"]["flushed_files"] == 0, r_fl4
            assert len(upload_reqs(proxy.snapshot_events())) == 0
            print("  [PASS] Case 3: masked 429 gates durable/import; empty flush succeeds; 0 wire uploads")

            # Wait for cooldown to expire before Case 4
            time.sleep(1.1)

            # ============================================================
            # CASE 4: VFS mount + staged file -> active 429 -> check sync_loop & lock cleanup bypass
            # ============================================================
            print("\n=== CASE 4: VFS mount + staged file during active 429 -> sync_loop & lock bypass check ===")
            mnt = os.path.join(tmp, "mnt")
            os.makedirs(mnt)
            r_mnt = daemon.call("mount", {"mount_path": mnt, "mount_mode": "folder"})
            print(f"  mount result: {json.dumps(r_mnt)}")
            assert r_mnt["ok"], f"VFS mount required: {r_mnt}"
            if r_mnt["ok"]:
                try:
                    # --- Case 4a: lock cleanup() Overlay::flush bypass ---
                    stalled = open_stalled_upload(srv_port)
                    proxy.clear_events()
                    r_429 = daemon.call("upload_file", {
                        "local_path": f_leg, "parent_id": folder_id, "relative_path": "leg-vfs.bin",
                        "conflict_policy": "keep_both", "thumbnails": False, "job_id": "vfs-trigger",
                    })
                    assert not r_429["ok"] and r_429["error"]["code"] == "upload_busy", r_429
                    t_429_vfs = [e for e in proxy.snapshot_events() if e["kind"] == "429_rx"][0]["t"]
                    stalled.close(); stalled = None
                    time.sleep(0.05)

                    # Stage a file in VFS while 429 cooldown is active (< 1.0s)
                    proxy.clear_events()
                    with open(os.path.join(mnt, "staged_lock.bin"), "wb") as f:
                        f.write(b"\x77" * 2048)

                    # Call lock immediately while staged file exists & cooldown is still active (< 1.0s)
                    t_lock_start = time.monotonic()
                    r_lock = daemon.call("lock", {})
                    t_lock_end = time.monotonic()
                    evs_lock = proxy.snapshot_events()
                    ups_lock = upload_reqs(evs_lock)
                    print(f"  [Case 4a] lock ({(t_lock_end - t_lock_start)*1000:.1f}ms, dt_from_429={t_lock_start - t_429_vfs:.3f}s): {json.dumps(r_lock)}")
                    for u in ups_lock:
                        print(f"    wire upload: {u['method']} {u['path']} at +{u['t'] - t_429_vfs:.3f}s after 429")
                    early = [u["t"] - t_429_vfs for u in ups_lock if u["t"] - t_429_vfs < 1.0]
                    assert not r_lock["ok"] and r_lock["error"]["code"] == "upload_busy", r_lock
                    assert t_lock_end - t_429_vfs < 1.0, "missed active cooldown"
                    assert not ups_lock, ups_lock
                    status = daemon.call("status", {})["result"]
                    assert not status["mounted"] and status["vault_state"] == "unlocked", status
                    assert status["pending_uploads"] == 1, status
                    print("  [PASS] Case 4a: lock gates dirty flush, mount removed, unlocked stage retained")
                    # Explicit force-flush must also be gated with staged work.
                    blocked = daemon.call("flush_uploads", {})
                    assert not blocked["ok"] and blocked["error"]["code"] == "upload_busy", blocked
                    assert not upload_reqs(proxy.snapshot_events())
                    time.sleep(max(0, t_429_vfs + 1.08 - time.monotonic()))
                    recovered = daemon.call("flush_uploads", {})
                    assert recovered["ok"], recovered
                    ups = upload_reqs(proxy.snapshot_events())
                    assert ups and all(u["t"] - t_429_vfs >= 1.0 for u in ups), ups
                    print(f"  [PASS] lock retained data retry wire gap={ups[0]['t'] - t_429_vfs:.3f}s")
                    assert daemon.call("lock", {})["ok"]

                    # --- Case 4b: background sync_loop.rs Overlay::flush bypass ---
                    time.sleep(1.1)
                    assert daemon.call("unlock_session_key", {"session_key_b64": session_key})["ok"]
                    r_mnt2 = daemon.call("mount", {"mount_path": mnt, "mount_mode": "folder"})
                    assert r_mnt2["ok"], r_mnt2
                    # Write staged file first, wait 0.55s so it is nearly at the 0.80s dirty threshold
                    with open(os.path.join(mnt, "staged_bg.bin"), "wb") as f:
                        f.write(b"\x88" * 2048)
                    time.sleep(0.55)
                    # Trigger real 429 (Retry-After: 1s)
                    stalled = open_stalled_upload(srv_port)
                    proxy.clear_events()
                    r_429_bg = daemon.call("upload_file", {
                        "local_path": f_leg, "parent_id": folder_id, "relative_path": "leg-bg.bin",
                        "conflict_policy": "keep_both", "thumbnails": False, "job_id": "vfs-bg-trigger",
                    })
                    assert not r_429_bg["ok"] and r_429_bg["error"]["code"] == "upload_busy", r_429_bg
                    t_429_bg = [e for e in proxy.snapshot_events() if e["kind"] == "429_rx"][0]["t"]
                    stalled.close(); stalled = None
                    proxy.clear_events()
                    # Wait 0.55s (still well inside 1.0s Retry-After, while staged_bg.bin crosses 0.80s dirty threshold)
                    time.sleep(0.55)
                    ups_bg = upload_reqs(proxy.snapshot_events())
                    print(f"  [Case 4b] background sync_loop wire uploads inside 1s cooldown: {len(ups_bg)}")
                    for u in ups_bg:
                        print(f"    wire upload: {u['method']} {u['path']} at +{u['t'] - t_429_bg:.3f}s after 429")
                    early_bg = [u["t"] - t_429_bg for u in ups_bg if u["t"] - t_429_bg < 1.0]
                    assert time.monotonic() - t_429_bg < 1.0, "missed active cooldown"
                    assert not ups_bg, ups_bg
                    # Wait for the actual background retry, without forcing a flush.
                    deadline = time.monotonic() + 6
                    while time.monotonic() < deadline:
                        status = daemon.call("status", {})["result"]
                        if status["pending_uploads"] == 0:
                            break
                        time.sleep(0.05)
                    assert status["pending_uploads"] == 0, status
                    ups_bg = upload_reqs(proxy.snapshot_events())
                    assert ups_bg and all(u["t"] - t_429_bg >= 1.0 for u in ups_bg), ups_bg
                    print(f"  [PASS] Case 4b: background retry wire gap={ups_bg[0]['t'] - t_429_bg:.3f}s; stage drained")

                    # Mounted no-op unmount while busy, then dirty unmount during a
                    # fresh floor: kernel cache must drain before the gated flush.
                    for dirty in (False, True):
                        stalled = open_stalled_upload(srv_port)
                        proxy.clear_events()
                        denied = daemon.call("upload_file", {
                            "local_path": f_leg, "parent_id": folder_id,
                            "relative_path": "unmount-trigger.bin", "thumbnails": False,
                            "job_id": "unmount-trigger",
                        })
                        assert not denied["ok"] and denied["error"]["code"] == "upload_busy", denied
                        t_denied = [e for e in proxy.snapshot_events() if e["kind"] == "429_rx"][0]["t"]
                        stalled.close(); stalled = None
                        proxy.clear_events()
                        if dirty:
                            with open(os.path.join(mnt, "staged_unmount.bin"), "wb") as f:
                                f.write(b"unmount retained data" * 100)
                        else:
                            # Scratch writes must not turn a no-op into upload_busy.
                            with open(os.path.join(mnt, ".DS_Store"), "wb") as f:
                                f.write(b"scratch")
                        t_unmount_start = time.monotonic()
                        result = daemon.call("unmount", {})
                        check_unmount_window(t_denied, t_unmount_start, time.monotonic(), dirty)
                        assert not upload_reqs(proxy.snapshot_events())
                        status = daemon.call("status", {})["result"]
                        assert not status["mounted"] and status["vault_state"] == "unlocked", status
                        if dirty:
                            assert not result["ok"] and result["error"]["code"] == "upload_busy", result
                            assert status["pending_uploads"] == 1, status
                        else:
                            assert result["ok"] and status["pending_uploads"] == 0, (result, status)
                        time.sleep(max(0, t_denied + 1.08 - time.monotonic()))
                        assert daemon.call("flush_uploads", {})["ok"]
                        ups = upload_reqs(proxy.snapshot_events())
                        if dirty:
                            assert ups and all(u["t"] - t_denied >= 1.0 for u in ups), ups
                            print(f"  [PASS] dirty unmount retains stage; retry wire gap={ups[0]['t'] - t_denied:.3f}s")
                        else:
                            assert not ups, ups
                            print("  [PASS] mounted scratch-only unmount succeeds inside cooldown")
                            assert daemon.call("mount", {"mount_path": mnt, "mount_mode": "folder"})["ok"]
                finally:
                    time.sleep(1.1)
                    daemon.call("unmount", {})
            print("[PASS] all VFS/cross-lane wire assertions")

        finally:
            if stalled is not None:
                try:
                    stalled.close()
                except Exception:
                    pass
            if daemon is not None:
                daemon.close()
            if proxy is not None:
                proxy.close()
            server.terminate()
            try:
                out, err = server.communicate(timeout=5)
            except Exception:
                server.kill()
                out, err = server.communicate()
            if os.environ.get("SSYNC_AUDIT_LOG"):
                with open(os.environ["SSYNC_AUDIT_LOG"], "w") as log:
                    log.write(out + "\n" + err)


if __name__ == "__main__":
    main()
