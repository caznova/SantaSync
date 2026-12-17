#!/usr/bin/env python3
"""Host-only regressions for ios/scripts/test-rate-limit-real.py under -O and PYTHONOPTIMIZE.

Also covers the relay's request accounting: anything the app sends other than
the two forwarded GET /v1/vault (any method, any path, any framing) must be put
on the wire record and fail the run instead of being answered and forgotten.
"""

import ast
from collections import Counter
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest

HARNESS = Path(__file__).resolve().with_name("test-rate-limit-real.py")
EXPECTED_DEFAULT_PIN = "cff5ab9deb566dfa0ce2e24d8ae80eb0c5b57883797eaed08b0a73094f895c5e"
EXPECTED_MACOS_ARM64_PIN = "5bc26aaebf0fcaf2b057e5d1806f0861996e41041ba663281e120e8f3bca94bd"
PASS_MARKER = "RATE_LIMIT_NATIVE_AND_CALLER_PASS"

OPTIMIZED_MODES = (
    ("flag_-O", ["-O"], {}),
    ("env_PYTHONOPTIMIZE", [], {"PYTHONOPTIMIZE": "1"}),
)

STUB_SERVER_TEMPLATE = """#!{python}
import http.server
import json
import sys

MODE = {mode!r}

if MODE == "exit_early":
    print("simulated early server crash", flush=True)
    sys.exit(7)


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    call_count = 0

    def log_message(self, *_):
        pass

    def handle_one_request(self):
        super().handle_one_request()
        if self.raw_requestline.strip():
            # Receipt of what reached the server, read by the accounting tests.
            print("UPSTREAM %s %s" % (getattr(self, "command", None), getattr(self, "path", None)), flush=True)

    def do_GET(self):
        Handler.call_count += 1
        # Odd calls are relay priming calls; even calls are forwarded app requests.
        if Handler.call_count % 2 == 1:
            body = b'{{"error":{{"code":"not_found"}}}}'
            self.send_response(404)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return

        if MODE == "wrong_code":
            status = 429
            retry_after = "1"
            payload = {{"error": {{"code": "upload_busy"}}}}
        elif MODE == "wrong_retry_after":
            status = 429
            retry_after = "2"
            payload = {{"error": {{"code": "rate_limited"}}}}
        elif MODE == "wrong_status":
            status = 500
            retry_after = "1"
            payload = {{"error": {{"code": "rate_limited"}}}}
        else:
            status = 429
            retry_after = "1"
            payload = {{"error": {{"code": "rate_limited"}}}}

        body = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Retry-After", retry_after)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
print(f"listening on 127.0.0.1:{{server.server_port}}", flush=True)
server.serve_forever()
"""

# Runs test-rate-limit-real.py's main() inside a child Python process started with
# -O or PYTHONOPTIMIZE=1 (or neither), patching only the in-memory pin to match the
# temporary test stub server while verifying __debug__ actually has the expected value.
IN_PROCESS_DRIVER = """
import hashlib
import importlib.util
from pathlib import Path
import sys

if __debug__ is not {debug_expected}:
    raise SystemExit("expected __debug__ is {debug_expected}, got %s" % __debug__)

harness_path, server_path, out_dir, *cmd = sys.argv[1:]
spec = importlib.util.spec_from_file_location("test_rate_limit_real", harness_path)
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
mod.PIN = hashlib.sha256(Path(server_path).read_bytes()).hexdigest()
mod.main(["--server", server_path, "--output", out_dir, "--", *cmd])
"""


def make_stub_server(tmp: Path, mode: str = "valid") -> Path:
    server = tmp / f"stub-server-{mode}.py"
    server.write_text(
        STUB_SERVER_TEMPLATE.format(python=sys.executable, mode=mode),
        encoding="utf-8",
    )
    server.chmod(server.stat().st_mode | stat.S_IXUSR)
    return server


def make_client_script(paths: list[str], print_marker: bool = True, exit_code: int = 0) -> list[str]:
    code = (
        "import os, urllib.error, urllib.request\n"
        f"paths = {paths!r}\n"
        "base = os.environ['SSYNC_RATE_URL']\n"
        "token = os.environ['SSYNC_RATE_TOKEN']\n"
        "for path in paths:\n"
        "    req = urllib.request.Request(base + path, headers={'Authorization': 'Bearer ' + token})\n"
        "    try:\n"
        "        with urllib.request.urlopen(req, timeout=5) as resp:\n"
        "            resp.read()\n"
        "    except urllib.error.HTTPError as err:\n"
        "        err.read()\n"
        f"if {print_marker!r}:\n"
        f"    print({PASS_MARKER!r})\n"
        f"raise SystemExit({exit_code})\n"
    )
    return [sys.executable, "-c", code]

VALID_GET = {"method": "GET", "path": "/v1/vault"}
# Any token is a legal method. http.server answers each of these itself (501),
# including the case-sensitive near-miss, without ever calling the relay's do_GET.
STRAY_METHODS = ("PUT", "POST", "DELETE", "PATCH", "HEAD", "OPTIONS", "TRACE", "FROB", "get")
# The same leaks in framings that http.server's parser rejects before dispatch.
RAW_STRAY_LINES = (
    "PUT /v1/vault",                 # HTTP/0.9-style line: no version
    "PUT /v1/vault HTTP/x.y",        # unparsable version
    "PUT /v1/vault junk HTTP/1.1",   # four words
    "FROB/X /v1/vault HTTP/1.1",
    "GARBAGE",
    "GET /v1/vault HTTP/2.0",
)
RAW_STRAY_BLOBS = (
    ("long-header", b"PUT /v1/vault HTTP/1.1\r\nX-Long: " + b"a" * 70000 + b"\r\n\r\n", 431),
    ("long-line", b"PUT /" + b"a" * 70000 + b" HTTP/1.1\r\n\r\n", 414),
    ("expect-100", b"PUT /v1/vault HTTP/1.1\r\nExpect: 100-continue\r\nContent-Length: 5\r\n\r\n", 501),
)

# Adversarial stand-in for the app under test. It sends the planned requests in
# order (the two expected GETs plus whatever strays the plan leaks), then prints
# the pass marker and exits 0 like a test that is unaware of the leak. Every
# answer it gets is reported as a tab separated CLIENT line.
LEAKY_CLIENT = """\
import http.client, json, os, socket, sys, urllib.parse

PLAN = __PLAN__
url = urllib.parse.urlsplit(os.environ["SSYNC_RATE_URL"])
token = os.environ["SSYNC_RATE_TOKEN"]

def report(target, status):
    print("CLIENT\\t%s\\t%s" % (target, status), flush=True)

def http_request(spec):
    conn = http.client.HTTPConnection(url.hostname, url.port, timeout=10)
    headers = {"Authorization": "Bearer " + token}
    try:
        if spec.get("chunked"):
            conn.putrequest(spec["method"], spec["path"])
            for key, value in headers.items():
                conn.putheader(key, value)
            conn.putheader("Transfer-Encoding", "chunked")
            conn.endheaders()
            conn.send(b"3\\r\\nabc\\r\\n0\\r\\n\\r\\n")
        else:
            body = spec.get("body")
            conn.request(spec["method"], spec["path"], body=body.encode() if body else None, headers=headers)
        response = conn.getresponse()
        payload = response.read()
        status = str(response.status)
        try:
            status += " " + json.loads(payload)["error"]["code"]
        except Exception:
            pass
    except OSError as err:
        status = "!" + type(err).__name__
    finally:
        conn.close()
    report("%s %s" % (spec["method"], spec["path"]), status)

def raw_request(spec):
    if "raw_hex" in spec:
        payload = bytes.fromhex(spec["raw_hex"])
    else:
        payload = (spec["raw"] + "\\r\\n\\r\\n").encode()
    with socket.create_connection((url.hostname, url.port), timeout=10) as sock:
        try:
            sock.sendall(payload)
            reply = b""
            while True:
                data = sock.recv(65536)
                if not data:
                    break
                reply += data
        except OSError as err:
            reply += (" <<" + type(err).__name__ + ">>").encode()
    first = reply.split(b"\\r\\n")[0][:80].decode("iso-8859-1", "replace")
    report(spec.get("label", spec.get("raw")), first)

for spec in PLAN:
    if "raw" in spec or "raw_hex" in spec:
        raw_request(spec)
    else:
        http_request(spec)
print("RATE_LIMIT_NATIVE_AND_CALLER_PASS", flush=True)
"""

def make_leaky_client_script(plan: list[dict]) -> list[str]:
    return [sys.executable, "-c", LEAKY_CLIENT.replace("__PLAN__", repr(plan))]  # plan as a Python literal

def load_harness_module():
    spec = importlib.util.spec_from_file_location("test_rate_limit_real_under_test", HARNESS)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module

def wire_events(out: Path) -> list[dict]:
    lines = (out / "wire.jsonl").read_text(encoding="utf-8").splitlines()
    return [json.loads(line) for line in lines if line.strip()]

def upstream_requests(out: Path) -> list[str]:
    lines = (out / "server.log").read_text(encoding="utf-8").splitlines()
    return [line[len("UPSTREAM "):] for line in lines if line.startswith("UPSTREAM ")]

def client_reports(out: Path) -> dict[str, str]:
    lines = (out / "tests.log").read_text(encoding="utf-8").splitlines()
    return dict(line.split("\t", 2)[1:] for line in lines if line.startswith("CLIENT\t"))


class RateLimitRealHarnessTests(unittest.TestCase):
    def _clean_env(self, extra_env: dict[str, str]) -> dict[str, str]:
        env = dict(os.environ)
        env.pop("PYTHONOPTIMIZE", None)
        env.update(extra_env)
        return env

    def _run_harness_with_stub(
        self,
        tmp: Path,
        py_flags: list[str],
        extra_env: dict[str, str],
        client_cmd: list[str],
        *,
        server_mode: str = "valid",
        out_name: str = "out",
        optimized: bool = True,
    ) -> tuple[subprocess.CompletedProcess[str], Path, Path]:
        server = make_stub_server(tmp, mode=server_mode)
        out = tmp / out_name
        proc = subprocess.run(
            [sys.executable, *py_flags, "-c", IN_PROCESS_DRIVER.format(debug_expected=not optimized),
             str(HARNESS), str(server), str(out), *client_cmd],
            env=self._clean_env(extra_env),
            capture_output=True,
            text=True,
            timeout=20,
        )
        return proc, out, server

    def test_harness_has_no_assert_statements(self):
        tree = ast.parse(HARNESS.read_text(encoding="utf-8"), filename=str(HARNESS))
        assert_lines = [node.lineno for node in ast.walk(tree) if isinstance(node, ast.Assert)]
        self.assertEqual(assert_lines, [], f"assert statements found at lines {assert_lines}")

    def test_exact_pin_constants_preserved(self):
        text = HARNESS.read_text(encoding="utf-8")
        self.assertIn(f'PIN = "{EXPECTED_DEFAULT_PIN}"', text)
        self.assertIn(f'MACOS_ARM64_PIN = "{EXPECTED_MACOS_ARM64_PIN}"', text)

    def test_pin_mismatch_rejected_before_output_dir_in_all_modes(self):
        modes = (("default", [], {}),) + OPTIMIZED_MODES
        for mode_name, py_flags, extra_env in modes:
            for macos_flag in (False, True):
                with self.subTest(mode=mode_name, macos_arm64_pin=macos_flag):
                    with tempfile.TemporaryDirectory() as td:
                        tmp = Path(td)
                        dummy_server = tmp / "wrong-server"
                        dummy_server.write_bytes(b"not-the-pinned-binary")
                        out = tmp / "out"
                        cmd = [sys.executable, *py_flags, str(HARNESS), "--server", str(dummy_server), "--output", str(out)]
                        if macos_flag:
                            cmd.append("--macos-arm64-pin")
                        cmd.extend(["--", sys.executable, "-c", "raise SystemExit(0)"])
                        proc = subprocess.run(
                            cmd,
                            env=self._clean_env(extra_env),
                            capture_output=True,
                            text=True,
                            timeout=10,
                        )
                        self.assertEqual(proc.returncode, 2)
                        expected_pin = EXPECTED_MACOS_ARM64_PIN if macos_flag else EXPECTED_DEFAULT_PIN
                        self.assertIn("server binary pin mismatch", proc.stderr)
                        self.assertIn(expected_pin, proc.stderr)
                        self.assertFalse(out.exists(), "output dir must not be created on pin mismatch")

    def test_failing_command_rejected_under_optimized_python(self):
        for mode_name, py_flags, extra_env in OPTIMIZED_MODES:
            with self.subTest(mode=mode_name):
                with tempfile.TemporaryDirectory() as td:
                    proc, out, _ = self._run_harness_with_stub(
                        Path(td),
                        py_flags,
                        extra_env,
                        [sys.executable, "-c", "raise SystemExit(1)"],
                    )
                    self.assertNotEqual(proc.returncode, 0)
                    self.assertIn("test exit 1", proc.stderr)
                    self.assertFalse((out / "PASS.json").exists())

    def test_missing_marker_rejected_under_optimized_python(self):
        for mode_name, py_flags, extra_env in OPTIMIZED_MODES:
            with self.subTest(mode=mode_name):
                with tempfile.TemporaryDirectory() as td:
                    proc, out, _ = self._run_harness_with_stub(
                        Path(td),
                        py_flags,
                        extra_env,
                        make_client_script(["/v1/vault", "/v1/vault"], print_marker=False),
                    )
                    self.assertNotEqual(proc.returncode, 0)
                    self.assertIn("real test did not run", proc.stderr)
                    self.assertFalse((out / "PASS.json").exists())

    def test_wrong_request_counts_rejected_under_optimized_python(self):
        for mode_name, py_flags, extra_env in OPTIMIZED_MODES:
            for count in (0, 1, 3):
                with self.subTest(mode=mode_name, count=count):
                    with tempfile.TemporaryDirectory() as td:
                        proc, out, _ = self._run_harness_with_stub(
                            Path(td),
                            py_flags,
                            extra_env,
                            make_client_script(["/v1/vault"] * count, print_marker=True),
                        )
                        self.assertNotEqual(proc.returncode, 0)
                        self.assertIn("unexpected request", proc.stderr)
                        self.assertFalse((out / "PASS.json").exists())

    def test_wrong_response_semantics_rejected_under_optimized_python(self):
        for mode_name, py_flags, extra_env in OPTIMIZED_MODES:
            for server_mode in ("wrong_code", "wrong_retry_after", "wrong_status"):
                with self.subTest(mode=mode_name, server_mode=server_mode):
                    with tempfile.TemporaryDirectory() as td:
                        proc, out, _ = self._run_harness_with_stub(
                            Path(td),
                            py_flags,
                            extra_env,
                            make_client_script(["/v1/vault", "/v1/vault"], print_marker=True),
                            server_mode=server_mode,
                        )
                        self.assertNotEqual(proc.returncode, 0)
                        self.assertFalse((out / "PASS.json").exists())

    def test_unexpected_path_rejected_under_optimized_python(self):
        for mode_name, py_flags, extra_env in OPTIMIZED_MODES:
            with self.subTest(mode=mode_name):
                with tempfile.TemporaryDirectory() as td:
                    proc, out, _ = self._run_harness_with_stub(
                        Path(td),
                        py_flags,
                        extra_env,
                        make_client_script(["/v1/other", "/v1/vault", "/v1/vault"], print_marker=True),
                    )
                    self.assertNotEqual(proc.returncode, 0)
                    self.assertIn("unexpected request path", proc.stderr)
                    self.assertFalse((out / "PASS.json").exists())

    def test_early_server_exit_rejected_under_optimized_python(self):
        for mode_name, py_flags, extra_env in OPTIMIZED_MODES:
            with self.subTest(mode=mode_name):
                with tempfile.TemporaryDirectory() as td:
                    proc, out, _ = self._run_harness_with_stub(
                        Path(td),
                        py_flags,
                        extra_env,
                        [sys.executable, "-c", "raise SystemExit(0)"],
                        server_mode="exit_early",
                    )
                    self.assertNotEqual(proc.returncode, 0)
                    self.assertIn("server exited early", proc.stderr)
                    self.assertFalse((out / "PASS.json").exists())

    def test_valid_run_passes_and_writes_receipt_under_optimized_python(self):
        for mode_name, py_flags, extra_env in OPTIMIZED_MODES:
            with self.subTest(mode=mode_name):
                with tempfile.TemporaryDirectory() as td:
                    proc, out, server = self._run_harness_with_stub(
                        Path(td),
                        py_flags,
                        extra_env,
                        make_client_script(["/v1/vault", "/v1/vault"], print_marker=True),
                    )
                    self.assertEqual(proc.returncode, 0, proc.stderr)
                    pass_file = out / "PASS.json"
                    self.assertTrue(pass_file.exists())
                    receipt = json.loads(pass_file.read_text(encoding="utf-8"))
                    expected_sha = hashlib.sha256(server.read_bytes()).hexdigest()
                    self.assertEqual(receipt["server_sha256"], expected_sha)
                    self.assertEqual(receipt["app_requests"], 2)
                    self.assertEqual(receipt["denials"], 2)
                    self.assertEqual(receipt["inline_or_automatic_or_early_manual_retries"], 0)

    # --- request accounting: anything but the two forwarded GETs must be on the wire ---

    def _assert_stray_rejected_and_recorded(
        self,
        proc: subprocess.CompletedProcess[str],
        out: Path,
        *,
        stray_count: int,
        methods: tuple[tuple[str, str], ...] = (),
        request_lines: tuple[str, ...] = (),
        relay_statuses: tuple[int, ...] = (),
    ) -> None:
        """A leaked request is answered with an error, recorded, and sinks the run."""
        self.assertNotEqual(proc.returncode, 0, "a leaked request must fail the run")
        self.assertFalse((out / "PASS.json").exists(), "no receipt may be written for a run with a stray request")
        self.assertIn("unexpected request", proc.stderr)
        events = wire_events(out)
        forwarded = [event for event in events if event.get("kind") in ("prime", "request", "response")]
        self.assertEqual([event.get("kind") for event in forwarded], ["prime", "request", "response"] * 2,
                         "the two real denials must still be recorded")
        for event in (e for e in forwarded if e.get("kind") == "response"):
            self.assertEqual((event.get("status"), event.get("retry_after"), event.get("body", {}).get("error", {}).get("code")),
                             (429, "1", "rate_limited"))
        strays = [event for event in events if event.get("kind") == "unexpected_request"]
        self.assertEqual(len(strays), stray_count, f"stray events on the wire: {strays}")
        recorded = Counter((event.get("method"), event.get("path")) for event in strays)
        for pair in methods:
            self.assertGreaterEqual(recorded[pair], methods.count(pair), f"{pair} not on the wire record: {strays}")
        for line in request_lines:
            self.assertIn(line, [event.get("request_line") for event in strays], f"{line!r} not on the wire record")
        for status in relay_statuses:
            self.assertTrue(any(event.get("relay_status") == status for event in strays), f"no stray answered with {status}")
        self.assertEqual(upstream_requests(out), ["GET /v1/vault"] * 4, "a stray must be neither forwarded nor primed")
        for target, report in client_reports(out).items():
            if target == "GET /v1/vault":
                self.assertEqual(report, "429 rate_limited")
                continue
            self.assertNotIn("rate_limited", report, f"{target} must not be answered with the expected denial")
            if not report.startswith("!") and report[:3].isdigit():
                self.assertGreaterEqual(int(report[:3]), 400, f"{target} answered {report!r}")

    def test_verify_run_fails_closed_on_unaccounted_wire_events(self):
        verify = load_harness_module().verify_run
        denial = [
            dict(kind="prime", status=404),
            dict(kind="request", method="GET", path="/v1/vault"),
            dict(kind="response", status=429, retry_after="1", body={"error": {"code": "rate_limited"}}),
        ]
        verify(0, PASS_MARKER, denial * 2)
        leaked = [
            ("unexpected request method: PUT /v1/vault",
             dict(kind="unexpected_request", method="PUT", path="/v1/vault", relay_status=501,
                  detail="Unsupported method ('PUT')", request_line="PUT /v1/vault HTTP/1.1", time=0.0)),
            ("unexpected request line: 'GARBAGE'",
             dict(kind="unexpected_request", method=None, path=None, relay_status=400,
                  detail="Bad request syntax ('GARBAGE')", request_line="GARBAGE", time=0.0)),
            ("unexpected request on the wire: never_seen_before", dict(kind="never_seen_before", time=0.0)),
        ]
        for message, event in leaked:
            with self.subTest(kind=event["kind"]):
                with self.assertRaises(RuntimeError) as caught:
                    verify(0, PASS_MARKER, denial + [event] + denial)
                self.assertEqual(str(caught.exception), message)
        with self.assertRaisesRegex(RuntimeError, r"unexpected request path: /v1/other"):
            verify(0, PASS_MARKER, denial * 2 + [dict(kind="unexpected_path", method="GET", path="/v1/other", time=0.0)])

    def test_each_stray_method_is_recorded_and_fails_the_run(self):
        for method in STRAY_METHODS:
            with self.subTest(method=method):
                with tempfile.TemporaryDirectory() as td:
                    stray = dict(method=method, path="/v1/vault", body="x")
                    proc, out, _ = self._run_harness_with_stub(
                        Path(td), [], {}, make_leaky_client_script([VALID_GET, stray, VALID_GET]), optimized=False
                    )
                    self._assert_stray_rejected_and_recorded(
                        proc, out, stray_count=1, methods=[(method, "/v1/vault")],
                        request_lines=[f"{method} /v1/vault HTTP/1.1"],
                    )

    def test_stray_methods_rejected_under_optimized_python(self):
        plan = [VALID_GET] + [dict(method=m, path="/v1/vault") for m in STRAY_METHODS] + [VALID_GET]
        for mode_name, py_flags, extra_env in OPTIMIZED_MODES + (("flag_-OO", ["-OO"], {}),):
            with self.subTest(mode=mode_name):
                with tempfile.TemporaryDirectory() as td:
                    proc, out, _ = self._run_harness_with_stub(Path(td), py_flags, extra_env, make_leaky_client_script(plan))
                    self._assert_stray_rejected_and_recorded(
                        proc, out, stray_count=len(STRAY_METHODS), methods=[(m, "/v1/vault") for m in STRAY_METHODS],
                        request_lines=[f"{m} /v1/vault HTTP/1.1" for m in STRAY_METHODS],
                    )

    def test_stray_methods_in_undispatched_framing_are_recorded_and_fail_the_run(self):
        for line in RAW_STRAY_LINES:
            with self.subTest(line=line):
                with tempfile.TemporaryDirectory() as td:
                    proc, out, _ = self._run_harness_with_stub(
                        Path(td), [], {}, make_leaky_client_script([VALID_GET, dict(raw=line), VALID_GET]), optimized=False
                    )
                    self._assert_stray_rejected_and_recorded(proc, out, stray_count=1, request_lines=[line])
        for label, blob, status in RAW_STRAY_BLOBS:
            with self.subTest(label=label):
                with tempfile.TemporaryDirectory() as td:
                    proc, out, _ = self._run_harness_with_stub(
                        Path(td), [], {}, make_leaky_client_script([VALID_GET, dict(label=label, raw_hex=blob.hex()), VALID_GET]),
                        optimized=False,
                    )
                    self._assert_stray_rejected_and_recorded(proc, out, stray_count=1, relay_statuses=[status])

    def test_stray_framing_rejected_under_optimized_python(self):
        plan = (
            [VALID_GET]
            + [dict(raw=line) for line in RAW_STRAY_LINES]
            + [dict(label=label, raw_hex=blob.hex()) for label, blob, _ in RAW_STRAY_BLOBS]
            + [VALID_GET]
        )
        for mode_name, py_flags, extra_env in OPTIMIZED_MODES + (("flag_-OO", ["-OO"], {}),):
            with self.subTest(mode=mode_name):
                with tempfile.TemporaryDirectory() as td:
                    proc, out, _ = self._run_harness_with_stub(Path(td), py_flags, extra_env, make_leaky_client_script(plan))
                    self._assert_stray_rejected_and_recorded(
                        proc, out, stray_count=len(RAW_STRAY_LINES) + len(RAW_STRAY_BLOBS),
                        request_lines=RAW_STRAY_LINES, relay_statuses=[status for _, _, status in RAW_STRAY_BLOBS],
                    )

    def test_stray_request_position_does_not_hide_it(self):
        stray = dict(method="PUT", path="/v1/vault", body="x")
        plans = {
            "before": [stray, VALID_GET, VALID_GET],
            "between": [VALID_GET, stray, VALID_GET],
            "after": [VALID_GET, VALID_GET, stray],
        }
        for name, plan in plans.items():
            with self.subTest(position=name):
                with tempfile.TemporaryDirectory() as td:
                    proc, out, _ = self._run_harness_with_stub(Path(td), [], {}, make_leaky_client_script(plan), optimized=False)
                    self._assert_stray_rejected_and_recorded(
                        proc, out, stray_count=1, methods=[("PUT", "/v1/vault")], request_lines=["PUT /v1/vault HTTP/1.1"]
                    )

    def test_distinct_strays_are_each_recorded_and_none_reach_the_server(self):
        strays = [
            dict(method="PUT", path="/v1/vault", body="x"),
            dict(method="POST", path="/v1/other", body="y"),
            dict(method="MKCOL", path="/dav"),
            dict(method="PUT", path="/v1/vault", chunked=True),
        ]
        with tempfile.TemporaryDirectory() as td:
            proc, out, _ = self._run_harness_with_stub(
                Path(td), [], {}, make_leaky_client_script([VALID_GET, *strays, VALID_GET]), optimized=False
            )
            self._assert_stray_rejected_and_recorded(
                proc, out, stray_count=4, methods=[("PUT", "/v1/vault"), ("POST", "/v1/other"), ("MKCOL", "/dav"), ("PUT", "/v1/vault")]
            )

    def test_valid_run_wire_has_exactly_the_six_accounted_events(self):
        for mode_name, py_flags, extra_env in (("default", [], {}),) + OPTIMIZED_MODES + (("flag_-OO", ["-OO"], {}),):
            with self.subTest(mode=mode_name):
                with tempfile.TemporaryDirectory() as td:
                    proc, out, _ = self._run_harness_with_stub(
                        Path(td), py_flags, extra_env, make_client_script(["/v1/vault", "/v1/vault"], print_marker=True),
                        optimized=mode_name != "default",
                    )
                    self.assertEqual(proc.returncode, 0, proc.stderr)
                    self.assertEqual([e.get("kind") for e in wire_events(out)], ["prime", "request", "response"] * 2)
                    self.assertEqual(upstream_requests(out), ["GET /v1/vault"] * 4)


if __name__ == "__main__":
    unittest.main()
