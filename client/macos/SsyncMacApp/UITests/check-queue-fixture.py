#!/usr/bin/python3
"""Binary separation of the Queue UI fixture, and the proof the UI test runner binds before a spawn.

    check-queue-fixture.py <prepared root> <shipping executable>   after `run.sh` has signed the fixture
    check-queue-fixture.py                                        headless unit tests

Nothing here is launched. The fixture, the shipping executable and the stand-ins the tests compile
are only read, copied and signed.
"""
import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True  # Leave nothing beside the sources.
import fixture_proof  # noqa: E402
from fixture_proof import QUEUE

HELPER = QUEUE.helper
BUNDLE = QUEUE.bundle


def branches(source):
    """Methods the helper's dispatch names in an explicit `if`/`elif method ...` condition."""
    named = set()
    for condition in re.findall(r"(?:el)?if method (?:==|in) ([^\n]+):", source):
        named.update(re.findall(r'"([a-z_]+)"', condition))
    return named


class QueueHelperTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        (self.root / BUNDLE).mkdir()
        self.source = HELPER.read_text()
        self.gate = self.root / "ssync-queue-allow-run-test"

    def session(self):
        """The helper on its RPC pipe, run as the fixture app runs it: as text, never as a file, with
        exactly the environment the runner gives it."""
        return subprocess.Popen(["/usr/bin/python3", "-I", "-c", self.source, "--state-dir", str(self.root / "state")],
                                env={"SSYNC_QUEUE_ALLOW_RUN": str(self.gate)}, stdin=subprocess.PIPE,
                                stdout=subprocess.PIPE, text=True)

    @staticmethod
    def rpc(proc, request):
        proc.stdin.write(json.dumps(request) + "\n")
        proc.stdin.flush()
        return json.loads(proc.stdout.readline())

    def test_schedule_and_gate_then_admit_synthetic_job(self):
        windows = [{"start_minute": 1380, "end_minute": 60, "ignored": "not logged"}]
        requests = []
        for method, params in [("status", {}), ("list_children", {}), ("list_pins", {}),
                               ("set_network_class", {"network": "unknown"}),
                               ("set_transfer_policy", {"windows": windows}), ("transfer_policy_block", {}),
                               ("transfer_run_queue", {}), ("set_transfer_policy", {"windows": []}),
                               ("transfer_policy_block", {}), ("transfer_run_queue", {}),
                               ("unlock_session_key", {"sensitive": "not logged"})]:
            requests.append({"id": len(requests) + 1, "method": method, "params": params})
        with self.session() as proc:
            try:
                replies = [self.rpc(proc, request) for request in requests]
                self.assertEqual([r["id"] for r in replies], list(range(1, 12)))
                self.assertEqual(replies[0]["result"]["vault_state"], "unlocked")
                self.assertEqual(replies[1]["result"], {"items": [], "total": 0})
                self.assertEqual(replies[2]["result"], {"items": [], "total": 0})
                self.assertTrue(replies[3]["ok"])
                self.assertEqual(replies[5]["result"], {"block": "schedule"})
                self.assertEqual(replies[6]["error"]["code"], "policy_blocked")
                self.assertEqual(replies[8]["result"], {"block": "network"})
                self.assertEqual(replies[9]["error"]["code"], "policy_blocked")
                self.assertEqual(replies[10]["error"]["code"], "invalid_argument")
                root = "0" * 32
                self.assertEqual(self.rpc(proc, {"id": 17, "method": "set_active_folder", "params": {"folder_id": root}})["result"],
                                 {"folder_id": root})
                self.gate.touch()
                self.assertEqual(self.rpc(proc, {"id": 12, "method": "transfer_policy_block"})["result"], {"block": None})
                result = self.rpc(proc, {"id": 13, "method": "transfer_run_queue"})["result"]
                self.assertEqual(result["jobs"][0]["state"], "done")
                self.assertTrue(self.rpc(proc, {"id": 14, "method": "lock"})["ok"])
                self.assertEqual(self.rpc(proc, {"id": 15, "method": "status"})["result"]["vault_state"], "locked")
                self.assertTrue(self.rpc(proc, {"id": 16, "method": "shutdown"})["ok"])
                self.assertEqual(proc.wait(timeout=5), 0)
            finally:
                if proc.poll() is None:
                    proc.kill()
        audit = (self.root / "requests.ndjson").read_text()
        self.assertIn('"start_minute":1380,"end_minute":60', audit)
        self.assertIn('"method":"<unexpected>"', audit)
        self.assertNotIn("not logged", audit)

    def test_wrong_state_path_never_creates_audit(self):
        result = subprocess.run(["/usr/bin/python3", "-I", "-c", self.source, "--state-dir", str(self.root / "other")],
                                env={"SSYNC_QUEUE_ALLOW_RUN": str(self.gate)}, capture_output=True, timeout=5)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse((self.root / "requests.ndjson").exists())

    def test_state_path_outside_a_prepared_root_never_creates_audit(self):
        # The right directory name, but no fixture bundle beside it.
        with tempfile.TemporaryDirectory() as elsewhere:
            result = subprocess.run(["/usr/bin/python3", "-I", "-c", self.source, "--state-dir",
                                     str(Path(elsewhere).resolve() / "state")],
                                    env={"SSYNC_QUEUE_ALLOW_RUN": str(self.gate)}, capture_output=True, timeout=5)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(list(Path(elsewhere).iterdir()), [])

    def test_gc_capabilities_is_audited_by_its_name_and_refused_as_an_older_helper_would(self):
        # `known` lists it, so the audit names it. The refusal is the one an older helper gives, and the
        # app fails closed on it.
        with self.session() as proc:
            self.assertEqual(self.rpc(proc, {"id": 1, "method": "gc_capabilities", "params": {}}),
                             {"id": 1, "ok": False, "error": {"code": "invalid_argument",
                                                              "message": "Unsupported Queue fixture request"}})
            self.assertTrue(self.rpc(proc, {"id": 2, "method": "shutdown"})["ok"])
            self.assertEqual(proc.wait(timeout=5), 0)
        audit = [json.loads(line)["method"] for line in (self.root / "requests.ndjson").read_text().splitlines()]
        self.assertEqual(audit, ["gc_capabilities", "shutdown"])

    def test_every_audited_method_has_an_explicit_branch(self):
        # A listed method without a branch is audited under its own name yet answered by the refusal
        # meant for methods this helper has never heard of.
        source = HELPER.read_text()
        known = set(re.findall(r'"([a-z_]+)"', re.search(r"\nknown = \{(.*?)\}", source, re.S).group(1)))
        self.assertIn("gc_capabilities", known)
        self.assertEqual(known - branches(source), set())
        unbranched = source.replace('elif method == "gc_capabilities":', 'elif method == "gone":')
        self.assertEqual(known - branches(unbranched), {"gc_capabilities"})


class BinaryProofTests(fixture_proof.ProofCases, unittest.TestCase):
    KIND = QUEUE


if __name__ == "__main__":
    if len(sys.argv) == 3:
        fixture_proof.prove(QUEUE, Path(sys.argv[1]), Path(sys.argv[2]))
    else:
        unittest.main()
