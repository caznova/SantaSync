#!/usr/bin/env python3
"""Isolated host-only failure-path and happy-path tests for ios/scripts/sim-test.sh."""

import os
import re
import subprocess
import tempfile
import unittest
from pathlib import Path

SIM_TEST = Path(__file__).resolve().parent / "sim-test.sh"
BASH_BIN = "/bin/bash" if Path("/bin/bash").exists() else "bash"


def extract_cleanup_and_gate() -> tuple[str, str]:
    text = SIM_TEST.read_text(encoding="utf-8")
    cleanup_match = re.search(
        r"(cleanup\(\) \{\n.*?\n\})", text, flags=re.DOTALL
    )
    if not cleanup_match:
        raise AssertionError("Could not locate cleanup() in sim-test.sh")
    gate_match = re.search(
        r"(if \[\[ \$RESULT_BUNDLE \]\]; then\n\s*# Xcode exit alone is insufficient.*?\ngate_complete=true)",
        text,
        flags=re.DOTALL,
    )
    if not gate_match:
        raise AssertionError("Could not locate post-test RESULT_BUNDLE/cmp gate in sim-test.sh")
    gate_block = gate_match.group(1)
    if len(gate_block.splitlines()) > 20:
        raise AssertionError(f"Extracted gate block unexpectedly large ({len(gate_block.splitlines())} lines)")
    return cleanup_match.group(1), gate_block


class SimGateFailureTests(unittest.TestCase):
    def setUp(self) -> None:
        self.cleanup_fn, self.gate_block = extract_cleanup_and_gate()

    def _run_harness(
        self,
        tmp: Path,
        *,
        notes_bytes: bytes = b"hello world\n",
        xlsx_bytes: bytes = bytes([0xAB]) * 2048,
        with_result_bundle: bool = False,
        has_info_plist: bool = True,
        xcrun_fail_subcmd: str = "",
        early_exit_zero: bool = False,
        picker_name: str = "SsyncUITest.TEST1234",
        itest_run: str = "",
    ) -> tuple[subprocess.CompletedProcess[str], Path, Path]:
        picker_dir = tmp / picker_name
        picker_dir.mkdir(parents=True, exist_ok=True)
        (picker_dir / "notes.txt").write_bytes(notes_bytes)
        (picker_dir / "งบประมาณ.xlsx").write_bytes(xlsx_bytes)

        marker = tmp / "picker_existed_during_simctl"
        bin_dir = tmp / "bin"
        bin_dir.mkdir(exist_ok=True)
        xcrun_stub = bin_dir / "xcrun"
        xcrun_stub.write_text(
            "#!/bin/sh\n"
            f'if [ "$1" = "simctl" ] && [ -d "{picker_dir}" ]; then\n'
            f'  touch "{marker}"\n'
            "fi\n"
            f'if [ -n "{xcrun_fail_subcmd}" ] && echo "$*" | grep -q "{xcrun_fail_subcmd}"; then\n'
            f'  echo "xcrun-stub: simulated failure at {xcrun_fail_subcmd}" >&2\n'
            "  exit 1\n"
            "fi\n"
            "exit 0\n",
            encoding="utf-8",
        )
        xcrun_stub.chmod(0o755)

        result_bundle = tmp / "gate.xcresult"
        if with_result_bundle:
            result_bundle.mkdir(exist_ok=True)
            if has_info_plist:
                (result_bundle / "Info.plist").write_text("<plist/>", encoding="utf-8")

        work_dir = tmp / "work"
        work_dir.mkdir(exist_ok=True)

        body = "exit 0\n" if early_exit_zero else f"{self.gate_block}\n"
        script = (
            f"#!{BASH_BIN}\n"
            "set -euo pipefail\n"
            f'WORK="{work_dir}"\n'
            f'PICKER_DIR="{picker_dir}"\n'
            f'ITEST_RUN="{itest_run}"\n'
            'DEVICE="SIM-UUID"\n'
            "tests_started=false\n"
            "gate_complete=false\n"
            "pre=; empty=; audit=; durable=; queue=; peer=\n"
            f'RESULT_BUNDLE="{result_bundle if with_result_bundle else ""}"\n'
            f"{self.cleanup_fn}\n"
            "trap cleanup EXIT\n"
            f"{body}"
        )
        harness = tmp / "harness.sh"
        harness.write_text(script, encoding="utf-8")
        harness.chmod(0o755)

        env = os.environ.copy()
        env["PATH"] = f"{bin_dir}:{env['PATH']}"
        proc = subprocess.run(
            [BASH_BIN, str(harness)],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        return proc, picker_dir, marker

    def test_happy_path_with_result_bundle(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            proc, picker_dir, _ = self._run_harness(
                Path(td), with_result_bundle=True, has_info_plist=True
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            self.assertFalse(picker_dir.exists())

    def test_happy_path_without_result_bundle(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            proc, picker_dir, _ = self._run_harness(
                Path(td), with_result_bundle=False
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            self.assertFalse(picker_dir.exists())

    def test_first_cmp_failure_fails_gate_and_cleans_picker_dir(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            proc, picker_dir, _ = self._run_harness(
                Path(td), notes_bytes=b"wrong\n"
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertNotIn("unbound variable", proc.stderr)
            self.assertIn("notes.txt", proc.stdout + proc.stderr)
            self.assertFalse(picker_dir.exists())

    def test_second_cmp_failure_fails_gate_and_cleans_picker_dir(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            proc, picker_dir, _ = self._run_harness(
                Path(td), xlsx_bytes=b"wrong-xlsx"
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertNotIn("unbound variable", proc.stderr)
            self.assertIn("งบประมาณ.xlsx", proc.stdout + proc.stderr)
            self.assertFalse(picker_dir.exists())

    def test_missing_info_plist_fails_gate_even_if_xcrun_succeeds(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            proc, picker_dir, _ = self._run_harness(
                Path(td), with_result_bundle=True, has_info_plist=False
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("missing Info.plist", proc.stderr)
            self.assertFalse(picker_dir.exists())

    def test_xcresulttool_summary_failure_fails_gate(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            proc, picker_dir, _ = self._run_harness(
                Path(td),
                with_result_bundle=True,
                has_info_plist=True,
                xcrun_fail_subcmd="summary",
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("xcrun-stub: simulated failure at summary", proc.stderr)
            self.assertFalse(picker_dir.exists())

    def test_xcresulttool_tests_failure_fails_gate(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            proc, picker_dir, _ = self._run_harness(
                Path(td),
                with_result_bundle=True,
                has_info_plist=True,
                xcrun_fail_subcmd="tests",
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("xcrun-stub: simulated failure at tests", proc.stderr)
            self.assertFalse(picker_dir.exists())

    def test_early_exit_before_gate_complete_forces_nonzero_and_cleans_owned_only(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            proc, picker_dir, _ = self._run_harness(
                Path(td), early_exit_zero=True, picker_name="SsyncUITest.OWNED1"
            )
            self.assertEqual(proc.returncode, 1)
            self.assertFalse(picker_dir.exists())

        with tempfile.TemporaryDirectory() as td:
            proc, unowned_dir, _ = self._run_harness(
                Path(td), early_exit_zero=True, picker_name="NotOwnedPickerDir"
            )
            self.assertEqual(proc.returncode, 1)
            self.assertTrue(unowned_dir.exists())

    def test_cleanup_removes_picker_dir_before_itest_run_simctl(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            proc, picker_dir, marker = self._run_harness(
                Path(td),
                early_exit_zero=True,
                picker_name="SsyncUITest.ORDER1",
                itest_run="run123",
            )
            self.assertEqual(proc.returncode, 1)
            self.assertFalse(picker_dir.exists())
            self.assertFalse(marker.exists(), "PICKER_DIR was still present when simctl ran")

    def test_empty_test_result_args_under_bash32_nounset(self) -> None:
        text = SIM_TEST.read_text(encoding="utf-8")
        match = re.search(r"xcodebuild test-without-building.*", text)
        self.assertIsNotNone(match)
        xcodebuild_line = match.group(0).rstrip(" \\")
        # Replace xcodebuild with a shell function that counts args
        script = (
            f"#!{BASH_BIN}\n"
            "set -euo pipefail\n"
            "sim_args=(-project SsyncIOS.xcodeproj)\n"
            "test_result_args=()\n"
            "xcodebuild() { printf '%s\\n' \"$#\"; }\n"
            f"{xcodebuild_line}\n"
        )
        proc = subprocess.run(
            [BASH_BIN, "-c", script],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, msg=proc.stderr)
        self.assertEqual(proc.stdout.strip(), "3")


if __name__ == "__main__":
    unittest.main()
