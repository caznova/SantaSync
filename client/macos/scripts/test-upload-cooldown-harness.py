#!/usr/bin/env python3
"""Fast harness regressions; run with Python 3.9 and the current Python.

No server/daemon is started: every test fails if the runner tries to launch a
process. Real terminal-denial coverage is provided by
test-upload-cooldown-real.py (see macos/README.md).
"""
import contextlib
import hashlib
import io
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
from typing import Optional
import zlib
import unittest
from unittest.mock import patch

SCRIPT = Path(__file__).with_name("test-upload-cooldown-real.py")
# Captured before setUp() forbids process launches; only CLI tests use it.
_ORIGINAL_POPEN = subprocess.Popen


def audit(request: int, route: str, outcome: str = "pre_entry_denied", **fields) -> str:
    return json.dumps({
        "schema": "ssync.audit.v1", "event": "request_end", "request": request,
        "route": route, "principal": "legacy", "role": "rw", "outcome": outcome,
        "elapsed_ms": 0, **fields,
    })


class HarnessTests(unittest.TestCase):
    def setUp(self):
        # Deliberately nonexistent: startup/dispatch must not launch binaries.
        self.env = {
            "SSYNC_SERVER_BIN": "/nonexistent/ssync-test-server",
            "SSYNC_DAEMON_BIN": "/nonexistent/ssync-test-daemon",
        }
        launches = patch.object(
            subprocess, "Popen",
            side_effect=AssertionError("harness test must not launch a process"),
        )
        launches.start()
        self.addCleanup(launches.stop)

    def load_harness(self):
        with patch.dict(os.environ, self.env):
            return runpy.run_path(str(SCRIPT), run_name="cooldown_harness_test")

    def test_cli_starts_on_running_interpreter(self):
        # `--help` must exit before any server/daemon launch; run it in a real child.
        with patch.object(subprocess, "Popen", _ORIGINAL_POPEN):
            result = subprocess.run(
                [sys.executable, str(SCRIPT), "--help"],
                env={k: v for k, v in os.environ.items() if k not in self.env},
                capture_output=True, text=True, timeout=10,
            )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--mode {single_blob,batch,both}", result.stdout)
        self.assertEqual(result.stderr, "")

    def test_optimized_runner_refuses_before_launch(self):
        with patch.object(subprocess, "Popen", _ORIGINAL_POPEN):
            result = subprocess.run(
                [sys.executable, "-O", str(SCRIPT)], env=dict(os.environ, **self.env),
                capture_output=True, text=True, timeout=10,
            )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("disable Python optimization", result.stderr)
        self.assertEqual(result.stdout, "")

    def test_annotations_remain_eager_and_optional(self):
        run_case = self.load_harness()["run_case"]
        self.assertIs(run_case.__annotations__["mode"], str)
        self.assertEqual(run_case.__annotations__["audit_log_path"], Optional[str])
        self.assertEqual(run_case.__defaults__, (None,))

    def test_mode_dispatch_and_audit_paths(self):
        main = self.load_harness()["main"]
        cases = [
            ([], None, [("single_blob", None), ("batch", None)]),
            ([], "trace.audit.log", [
                ("single_blob", "trace.audit-single_blob.log"),
                ("batch", "trace.audit-batch.log"),
            ]),
            (["--mode", "both"], "trace", [
                ("single_blob", "trace-single_blob"), ("batch", "trace-batch"),
            ]),
            (["--mode", "single_blob"], "trace.audit.log", [
                ("single_blob", "trace.audit.log"),
            ]),
            (["--mode", "batch"], "trace.audit.log", [("batch", "trace.audit.log")]),
        ]
        for args, audit_log, expected in cases:
            with self.subTest(args=args, audit=audit_log):
                calls = []
                env = {} if audit_log is None else {"SSYNC_AUDIT_LOG": audit_log}
                with patch.dict(os.environ, env, clear=True), \
                        patch.object(sys, "argv", [str(SCRIPT)] + args), \
                        patch.dict(main.__globals__, {"run_case": lambda *a: calls.append(a)}):
                    main()
                self.assertEqual(calls, expected)

    def test_invalid_mode_still_rejected(self):
        g = self.load_harness()
        calls = []
        with patch.object(sys, "argv", [str(SCRIPT), "--mode", "invalid"]), \
                patch.dict(g["main"].__globals__, {"run_case": lambda *a: calls.append(a)}), \
                contextlib.redirect_stderr(io.StringIO()) as err, \
                self.assertRaises(SystemExit) as raised:
            g["main"]()
        self.assertEqual(raised.exception.code, 2)
        self.assertIn("invalid choice", err.getvalue())
        self.assertEqual(calls, [])

    def test_run_case_rejects_unknown_mode_before_launch(self):
        run_case = self.load_harness()["run_case"]
        with self.assertRaises(ValueError):
            run_case("both")

    def test_fixtures_select_the_intended_core_lane(self):
        g = self.load_harness()
        single = g["fixture_bytes"]("single_blob")
        batch = g["fixture_bytes"]("batch")
        # Deterministic, and identical across runs/interpreters.
        self.assertEqual(single, g["fixture_bytes"]("single_blob"))
        self.assertEqual(len(single), 96 * 1024)
        self.assertEqual(single[:32], hashlib.sha256((0).to_bytes(4, "little")).digest())
        # Core's batch lane takes sealed blobs below 64 KiB (transfer::driver::SMALL);
        # the single-blob fixture must stay above it even if compressed.
        self.assertGreater(len(zlib.compress(single, 9)), 64 * 1024)
        self.assertEqual(batch, b"\x42" * 5000)
        self.assertLess(len(batch), 64 * 1024)
        with self.assertRaises(ValueError):
            g["fixture_bytes"]("both")

    def test_audit_requires_exact_route_sequence_per_mode(self):
        g = self.load_harness()
        check = g["check_audit"]
        noise = ["not json", "[1, 2]", audit(1, "blob_put", outcome="ok"), ""]
        good = {
            "single_blob": [audit(9, "blob_put"), audit(3, "blob_put")],
            "batch": [audit(40, "blob_put"), audit(16, "blob_batch")],
        }
        for mode, lines in good.items():
            with self.subTest(mode=mode):
                markers = [audit(n, "blob_get", "completed", status=404)
                           for n in ((5, 12) if mode == "single_blob" else (20, 45))]
                self.assertEqual(check(mode, noise + markers + lines), g["EXPECTED_ROUTES"][mode])
        bad = {
            # Inline retry (RetryInline regression): extra durable denial.
            "single_blob": [
                [audit(3, "blob_put"), audit(4, "blob_put"), audit(9, "blob_put")],
                [audit(3, "blob_put")],
                [audit(3, "blob_batch"), audit(9, "blob_put")],
                [],
            ],
            "batch": [
                # Order is by request number: legacy before batch is wrong.
                [audit(3, "blob_put"), audit(9, "blob_batch")],
                [audit(3, "blob_batch"), audit(4, "blob_batch"), audit(9, "blob_put")],
                # Gated IPC leaked one more request to the server.
                [audit(3, "blob_batch"), audit(9, "blob_put"), audit(10, "blob_put")],
                [audit(3, "blob_put"), audit(9, "blob_put")],
            ],
        }
        for mode, cases in bad.items():
            for lines in cases:
                with self.subTest(mode=mode, lines=lines), self.assertRaises(AssertionError) as raised:
                    check(mode, noise + lines)
                self.assertIn(f"mode={mode}: expected pre_entry_denied", str(raised.exception))

    def test_gated_windows_exclude_all_upload_outcomes_but_allow_recovery(self):
        g = self.load_harness()
        for mode, routes in g["EXPECTED_ROUTES"].items():
            baseline = [audit(10, routes[0]), audit(30, routes[1]),
                        audit(21, routes[0], "completed", status=201),
                        audit(41, "blob_batch", "aborted", status=200)]
            markers = [audit(n, "blob_get", "completed", status=404) for n in (20, 40)]
            check = g["check_audit"]
            with self.assertRaisesRegex(AssertionError, "recovery markers"):
                check(mode, baseline + markers[:1])
            self.assertEqual(check(mode, baseline + markers), routes)
            for request in (15, 35):
                for route in ("blob_put", "blob_batch", "log_append"):
                    for outcome in ("completed", "aborted"):
                        with self.subTest(mode=mode, request=request, route=route, outcome=outcome), \
                                self.assertRaisesRegex(AssertionError, "upload in gated window"):
                            check(mode, baseline + markers + [audit(request, route, outcome, status=200)])

    def test_mode_audit_path_only_splits_for_both(self):
        path = self.load_harness()["mode_audit_path"]
        self.assertIsNone(path(None, "both", "batch"))
        self.assertEqual(path("a/b.log", "both", "batch"), "a/b-batch.log")
        self.assertEqual(path("a/b.log", "batch", "batch"), "a/b.log")


if __name__ == "__main__":
    unittest.main(verbosity=2)
