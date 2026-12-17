#!/usr/bin/python3
"""Headless contract checks of the Recovery UI fixture, and the proof its runner binds before a spawn.

    check-recovery-fixture.py <prepared root> <shipping executable>   from `prepare-recovery.sh`, after signing
    check-recovery-fixture.py                                        headless unit tests

The unit tests drive the committed helper as the fixture app does (as text, never as a file) and
prove, without a GUI, that the fixture cannot reach host state: the provider refuses
`set_network_class`; the app sources compile the host path monitor, the Keychain session store, the
login-item service and the standard-defaults initializer out of both fixture builds only; and a
fixture executable is told from a shipping one by its names, its framework linkage and the helper
embedded in it. Nothing here is launched but the helper on a pipe.
"""
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True  # Leave nothing beside the sources.
import fixture_proof  # noqa: E402
from fixture_proof import RECOVERY

PENDING = "gc_declare_pending"
INSPECT = "gc_declare_inspect_mismatch_v1"
RECOVER = "gc_declare_recover_mismatch_v1"
DEFINE = "SSYNC_RECOVERY_UI_FIXTURE"
QUEUE_DEFINE = "SSYNC_QUEUE_UI_FIXTURE"
# Optional: a prepared fixture root, for the proofs of what `prepare-recovery.sh` recorded.
FIXTURE_ROOT = os.environ.get("SSYNC_RECOVERY_UI_ROOT")
CDHASH_KEY = "SSYNC_RECOVERY_UI_CDHASH"
HELPER_KEY = "SSYNC_RECOVERY_UI_HELPER_SHA256"
POINTER_KEY = "SSYNC_UI_POINTER_RESIDUAL"


def run_helper(state, **options):
    """The committed helper, started as the fixture app starts it: `python3 -I -c <text>`."""
    return subprocess.Popen(["/usr/bin/python3", "-I", "-c", RECOVERY.helper.read_text(), "--state-dir", str(state)],
                            **options)


class FixtureTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        (self.root / "recovery-fixture-root").touch()
        self.helper = run_helper(self.root / "state", stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        self.addCleanup(self.close_helper)
        self.request_id = 0

    def close_helper(self):
        self.helper.stdin.close()
        try:
            self.helper.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.helper.kill()
            self.helper.wait()
        self.helper.stdout.close()

    def rpc(self, method, params=None, error=None):
        self.request_id += 1
        self.helper.stdin.write(json.dumps(dict(id=self.request_id, method=method, params=params or {})) + "\n")
        self.helper.stdin.flush()
        reply = json.loads(self.helper.stdout.readline())
        self.assertEqual(reply["id"], self.request_id)
        self.assertEqual(reply["ok"], error is None)
        if error is None:
            return reply["result"]
        self.assertEqual(reply["error"]["code"], error)

    def inspect(self):
        return self.rpc(INSPECT)["record"]

    def audit(self):
        return [json.loads(line) for line in (self.root / "recovery-audit.ndjson").read_text().splitlines()]

    def test_snapshot_and_capabilities(self):
        self.assertEqual(self.rpc("gc_capabilities"), dict(version=1, fresh_declare=False,
                         exact_discard=False, cancellable_declare=False, mismatch_recovery_version=1))
        snapshot = self.rpc(PENDING)["pending"]
        self.assertEqual(set(snapshot), {"scope", "generation", "manifest", "request_id", "head"})
        record = self.inspect()
        self.assertEqual(snapshot, {key: record[key] for key in snapshot})
        self.assertNotEqual(record["recorded_vault_etag"], record["current_vault_etag"])
        self.assertEqual(self.rpc(PENDING), {"pending": snapshot})

    def test_header_change_then_exact_recovery(self):
        first = self.inspect()
        snapshot = self.rpc(PENDING)
        (self.root / "advance-header").touch()
        self.rpc(RECOVER, first, error="conflict")
        self.assertEqual(self.rpc(PENDING), snapshot)
        fresh = self.inspect()
        self.assertNotEqual(fresh["fingerprint"], first["fingerprint"])
        self.assertEqual(self.rpc(RECOVER, fresh), {"recovered": True})
        self.assertEqual(self.rpc(PENDING), {"pending": None})
        self.assertEqual(self.rpc(INSPECT), {"record": None})
        self.rpc(RECOVER, fresh, error="conflict")
        audit = [json.loads(line) for line in (self.root / "recovery-audit.ndjson").read_text().splitlines()]
        self.assertTrue(all(set(event) == {"method", "outcome"} for event in audit))
        self.assertEqual([event["outcome"] for event in audit if event["method"] == RECOVER],
                         ["stale", "cleared", "conflict"])

    def test_reinspection_and_any_field_change_invalidate_consent(self):
        old = self.inspect()
        fresh = self.inspect()
        self.assertTrue(old["confirmation"] != fresh["confirmation"], "Nonce must rotate")
        self.rpc(RECOVER, old, error="conflict")
        self.rpc(RECOVER, fresh, error="conflict")
        snapshot = self.rpc(PENDING)
        for key in fresh:
            with self.subTest(field=key):
                fresh = self.inspect()
                self.rpc(RECOVER, dict(fresh, **{key: 74 if key == "head" else "changed"}), error="conflict")
                self.rpc(RECOVER, fresh, error="conflict")
                self.assertEqual(self.rpc(PENDING), snapshot)
        fresh = self.inspect()
        self.rpc(RECOVER, dict(fresh, head=float(fresh["head"])), error="conflict")
        self.assertEqual(self.rpc(PENDING), snapshot)

    def test_lock_and_unsupported_calls_fail_closed(self):
        review = self.inspect()
        self.rpc("gc_declare_retry", review, error="invalid_argument")
        self.rpc("gc_declare_forget", review, error="invalid_argument")
        self.rpc("gc_declare_fresh", error="invalid_argument")
        self.assertIsNotNone(self.rpc(PENDING)["pending"])
        self.rpc("lock")
        self.rpc(RECOVER, review, error="locked")
        self.rpc(INSPECT, error="locked")
        self.rpc(PENDING, error="locked")

    def test_set_network_class_stays_unmodeled_and_fail_closed(self):
        # A shipping app forwards host path changes as `set_network_class` while unlocked. The fixture
        # app must compile that monitor out instead of the provider modelling the call, so any leak
        # still surfaces as `<unexpected>` in the exact audit the UI test asserts.
        self.rpc("status")  # Also guarantees the helper has created its audit file.
        before = len(self.audit())
        self.rpc("set_network_class", {"network": "wifi"}, error="invalid_argument")
        self.rpc("set_network_class", {"network": "lan"}, error="invalid_argument")
        self.assertEqual(self.audit()[before:], [dict(method="<unexpected>", outcome="unexpected")] * 2)
        self.assertEqual(self.rpc("status")["vault_state"], "unlocked", "Refusal must not derange the fixture")
        self.assertIsNotNone(self.rpc(PENDING)["pending"])


class UnmarkedRootTests(unittest.TestCase):
    def test_helper_refuses_a_state_path_outside_a_prepared_root(self):
        # No `recovery-fixture-root` marker, or a directory not named `state`: nothing is created.
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            for state in (root / "state", root / "other"):
                (root / "recovery-fixture-root").unlink(missing_ok=True)
                if state.name != "state":
                    (root / "recovery-fixture-root").touch()
                helper = run_helper(state, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
                self.assertEqual(helper.wait(timeout=5), 2)
                self.assertFalse((root / "recovery-audit.ndjson").exists())


DIRECTIVE = re.compile(r"^\s*#(if|elseif|else|endif)\b(.*)$")
CONDITION = re.compile(r"\s*(&&|\|\||!|\(|\)|[A-Za-z_][A-Za-z0-9_]*)")
VARIANTS = dict(
    shipping=frozenset(),
    shipping_debug=frozenset({"DEBUG"}),
    recovery=frozenset({DEFINE}),
    recovery_debug=frozenset({DEFINE, "DEBUG"}),
    queue=frozenset({QUEUE_DEFINE}),
    queue_debug=frozenset({QUEUE_DEFINE, "DEBUG"}),
)


def holds(condition, defined):
    """Whether the `#if` condition holds with exactly `defined` set. Only the two fixture defines,
    `DEBUG`, `!`, `&&`, `||` and parentheses are modelled; anything else is refused, never guessed."""
    words, position = [], 0
    condition = condition.split("//")[0].strip()
    while position < len(condition):
        token = CONDITION.match(condition, position)
        if not token:
            raise ValueError("unmodelled condition: " + condition)
        word, position = token.group(1), token.end()
        if word in (DEFINE, QUEUE_DEFINE, "DEBUG"):
            words.append(str(word in defined))
        elif word in ("&&", "||", "!", "(", ")"):
            words.append({"&&": "and", "||": "or", "!": "not"}.get(word, word))
        else:
            raise ValueError("unmodelled condition: " + condition)
    try:
        return bool(eval(" ".join(words), {"__builtins__": {}}))  # Only True/False/and/or/not/().
    except SyntaxError:
        raise ValueError("unmodelled condition: " + condition) from None


def compiled(text, defined):
    """Per line of `text`: whether the compiler sees it with exactly `defined` set."""
    seen, stack = [], []  # stack: [this branch is active, a branch of this #if was already taken]
    for line in text.splitlines():
        directive = DIRECTIVE.match(line)
        if directive:
            kind, condition = directive.groups()
            if kind == "if":
                active = holds(condition, defined)
                stack.append([active, active])
            elif not stack:
                raise ValueError("unbalanced #" + kind)
            elif kind == "elseif":
                active = not stack[-1][1] and holds(condition, defined)
                stack[-1] = [active, stack[-1][1] or active]
            elif kind == "else":
                stack[-1] = [not stack[-1][1], True]
            else:
                stack.pop()
        seen.append(all(active for active, _ in stack))
    if stack:
        raise ValueError("unbalanced #if")
    return seen


def compiled_variants(text):
    """Per line of `text`: (shipping, Recovery fixture) = whether the compiler sees it."""
    return compiled(text, VARIANTS["shipping"]), compiled(text, VARIANTS["recovery"])


class ConditionModelTests(unittest.TestCase):
    def test_every_condition_the_sources_use(self):
        both = "%s || %s" % (QUEUE_DEFINE, DEFINE)
        order = ("shipping", "shipping_debug", "recovery", "recovery_debug", "queue", "queue_debug")
        for condition, expected in [
                (DEFINE, [False, False, True, True, False, False]),
                (QUEUE_DEFINE, [False, False, False, False, True, True]),
                ("DEBUG", [False, True, False, True, False, True]),
                ("!%s && !%s" % (DEFINE, QUEUE_DEFINE), [True, True, False, False, False, False]),
                (both, [False, False, True, True, True, True]),
                ("!(%s)" % both, [True, True, False, False, False, False])]:
            with self.subTest(condition=condition):
                self.assertEqual([holds(condition, VARIANTS[v]) for v in order], expected)

    def test_chains_take_exactly_one_branch(self):
        text = "\n".join(["#if " + QUEUE_DEFINE, "queue", "#elseif " + DEFINE, "recovery", "#else", "shipping",
                           "#endif", "always"])
        for variant, line in (("queue", 1), ("recovery", 3), ("shipping", 5)):
            seen = compiled(text, VARIANTS[variant])
            self.assertEqual([n for n in (1, 3, 5) if seen[n]], [line], variant)
            self.assertTrue(seen[7])
        nested = "\n".join(["#if " + DEFINE, "#if " + QUEUE_DEFINE, "never", "#else", "inner", "#endif", "#endif"])
        self.assertEqual([compiled(nested, VARIANTS[v])[4] for v in ("shipping", "recovery", "queue")],
                         [False, True, False])

    def test_unknown_or_unbalanced_conditions_are_refused(self):
        for condition in ("RELEASE", "os(macOS)", DEFINE + " &&", DEFINE + " == 1", ""):
            with self.subTest(condition=condition), self.assertRaises(ValueError):
                holds(condition, VARIANTS["shipping"])
        for text in ("#if " + DEFINE, "#endif", "#else\n#endif"):
            with self.subTest(text=text), self.assertRaises((ValueError, IndexError)):
                compiled(text, VARIANTS["shipping"])


class SourceContractTests(unittest.TestCase):
    MONITOR_SITES = (r"^import Network$", r"NWPathMonitor\(", r"networkMonitor\.start\(", r"observeDurableNetwork\(")

    # Code that reaches the host: its Keychain, its login items, its standard defaults.
    HOST_SITES = (r"^import ServiceManagement$", r"^import Security$", r"^import LocalAuthentication$",
                  r"SMAppService\.mainApp", r"SMAppServiceLaunchAtLogin\(\)", r"UserDefaults = \.standard",
                  r"KeychainSessionStore\(")

    def setUp(self):
        self.package = Path(__file__).resolve().parent.parent
        self.sources = self.package / "Sources/SsyncMacApp"

    def test_host_state_is_compiled_out_of_both_fixtures_only(self):
        # Every site that reaches the host's Keychain, login items or standard defaults, in any
        # source file of the app or its core, reaches the compiler in a shipping build and in
        # neither fixture build.
        seen = set()
        for path in sorted((self.package / "Sources").rglob("*.swift")):
            lines = path.read_text().splitlines()
            variants = {name: compiled("\n".join(lines), defined) for name, defined in VARIANTS.items()}
            for n, line in enumerate(lines):
                if line.lstrip().startswith("//"):
                    continue
                for pattern in self.HOST_SITES:
                    if re.search(pattern, line):
                        seen.add(pattern)
                        with self.subTest(source="%s:%d" % (path.name, n + 1), text=line.strip()):
                            self.assertEqual(
                                [variants[v][n] for v in ("shipping", "shipping_debug", "recovery", "recovery_debug", "queue", "queue_debug")],
                                [True, True, False, False, False, False])
        self.assertEqual(seen, set(self.HOST_SITES), "Shipping must keep its host integrations")

    def test_fixtures_run_only_their_embedded_helper(self):
        # In a fixture build the daemon client has no path to a helper file or a located daemon.
        client = (self.package / "Sources/SsyncMacCore/DaemonClient.swift").read_text()
        lines = client.splitlines()
        variants = {name: compiled(client, defined) for name, defined in VARIANTS.items()}
        embedded = [n for n, line in enumerate(lines) if "embeddedHelperSource" in line and not line.lstrip().startswith("//")]
        self.assertTrue(embedded)
        for n in embedded:
            with self.subTest(source="DaemonClient.swift:%d" % (n + 1)):
                self.assertEqual(
                    [variants[v][n] for v in ("shipping", "shipping_debug", "recovery", "recovery_debug", "queue", "queue_debug")],
                    [False, False, True, True, True, True])
        app = (self.package / "Sources/SsyncMacApp/SsyncMacApp.swift").read_text()
        self.assertIn('getsectiondata(', app)
        self.assertIn('"__ssync_helper"', app)
        for script, helper in (("prepare-recovery.sh", "recovery-fixture.py"), ("run.sh", "queue-fixture.py")):
            text = (self.package / "UITests" / script).read_text()
            self.assertIn('-Xlinker -sectcreate -Xlinker __TEXT -Xlinker __ssync_helper -Xlinker "$here/%s"' % helper, text)
            self.assertNotIn("Contents/Resources", text)

    def test_host_network_monitor_is_compiled_out_of_the_fixture_only(self):
        # Every site that observes the host network path, in any app source file, must reach the
        # compiler in a shipping build and never in the fixture build.
        seen, sites = set(), []
        for path in sorted(self.sources.glob("*.swift")):
            lines = path.read_text().splitlines()
            variants = {name: compiled("\n".join(lines), defined) for name, defined in VARIANTS.items()}
            for n, line in enumerate(lines):
                for pattern in self.MONITOR_SITES:
                    if re.search(pattern, line):
                        seen.add(pattern)
                        sites.append((path.name, n + 1, lines[n].strip(),
                                      [variants[v][n] for v in ("shipping", "shipping_debug", "recovery", "recovery_debug", "queue", "queue_debug")]))
        self.assertEqual(seen, set(self.MONITOR_SITES), "Shipping must keep its host network monitor")
        self.assertTrue(sites)
        for name, line, text, presence in sites:
            with self.subTest(source="%s:%d" % (name, line), text=text):
                self.assertEqual(presence, [True, True, False, False, False, False],
                                 "must be compiled into shipping only, never into a fixture")

    def test_fixture_define_is_passed_only_by_the_preparation_script(self):
        passed = re.compile(r"-D\s*" + DEFINE)
        for directory, subdirs, files in os.walk(self.package):
            subdirs[:] = sorted(d for d in subdirs if d != ".build")  # Never scan build output.
            for name in sorted(files):
                path = Path(directory) / name
                if path.suffix in (".py", ".md"):
                    continue
                text = path.read_bytes().decode("utf-8", "replace")
                if path == self.package / "UITests/prepare-recovery.sh":
                    self.assertRegex(text, passed, "preparation must build the fixture with " + DEFINE)
                    continue
                self.assertIsNone(passed.search(text), "%s must not define %s" % (path, DEFINE))
                if path.suffix == ".swift" and "Sources" in path.parts:
                    for n, line in enumerate(text.splitlines(), 1):
                        if DEFINE in line:
                            self.assertRegex(line, r"^\s*#(if|elseif)\b.*" + DEFINE,
                                             "%s:%d uses %s outside a conditional" % (path, n, DEFINE))
                else:
                    self.assertNotIn(DEFINE, text, "%s must not reference %s" % (path, DEFINE))

    def test_preparation_records_the_provenance_the_runner_requires(self):
        # The runner refuses any bundle or process whose CDHash or embedded helper differs from what
        # `prepare-recovery.sh` records after its binary proof, under exactly these keys.
        script = (self.package / "UITests/prepare-recovery.sh").read_text()
        support = (self.package / "UITests/VisibleWindowSupport.swift").read_text()
        monitor = script.index("Recovery fixture app omits NWPathMonitor")
        proof = script.index('check-recovery-fixture.py" "$root" "$shipping_bin/SsyncMacApp"')
        for key in (CDHASH_KEY, HELPER_KEY):
            self.assertIn('"%s"' % key, support)
            self.assertLess(monitor, proof)
            self.assertLess(proof, script.index("EnvironmentVariables." + key))

    def test_no_script_accepts_the_pointer_residual(self):
        # Pointer input stays refused unless the operator of a verified GUI session accepts the
        # residual; no script or project file of this package may do that for them.
        support = (self.package / "UITests/VisibleWindowSupport.swift").read_text()
        self.assertIn('static let pointerResidualKey = "%s"' % POINTER_KEY, support)
        accepted = re.search(r'static let pointerResidualAccepted = "([a-z-]+)"', support).group(1)
        for path in sorted((self.package / "UITests").rglob("*")):
            if not path.is_file() or path.suffix in (".md", ".swift", ".py"):
                continue
            text = path.read_bytes().decode("utf-8", "replace")
            with self.subTest(path=path.name):
                self.assertNotIn(accepted, text)
                for line in text.splitlines():
                    if POINTER_KEY in line or re.search(r"xcodebuild\s+test\b|test-without-building", line):
                        self.assertRegex(line, r"^printf '", "only ever printed for the operator, never run")
        for script in ("run.sh", "prepare-recovery.sh"):
            self.assertIn(POINTER_KEY, (self.package / "UITests" / script).read_text())


class BinaryProofTests(fixture_proof.ProofCases, unittest.TestCase):
    KIND = RECOVERY


class PreparedRootTests(unittest.TestCase):
    """Inspects what `prepare-recovery.sh` left; skipped unless its root is supplied (see Recovery.md)."""

    def setUp(self):
        if not FIXTURE_ROOT:
            self.skipTest("set SSYNC_RECOVERY_UI_ROOT to a prepared fixture root")
        self.root = Path(FIXTURE_ROOT)
        self.app = self.root / RECOVERY.bundle
        self.record = json.loads((self.root / RECOVERY.proof).read_text())

    def recorded(self, key):
        runs = sorted((self.root / "derived/Build/Products").glob("*.xctestrun"))
        self.assertEqual(len(runs), 1)
        return subprocess.run(["/usr/bin/plutil", "-extract", "QueueUITests.EnvironmentVariables." + key,
                               "raw", "-o", "-", str(runs[0])], capture_output=True, text=True)

    def test_prepared_fixture_and_shipping_builds_are_still_separate(self):
        shipping = self.root / "shipping-build/release/SsyncMacApp"
        self.assertIsNone(fixture_proof.inspect(shipping, None))
        helper = fixture_proof.inspect(self.app / fixture_proof.EXECUTABLE, RECOVERY)
        self.assertEqual(helper, RECOVERY.helper.read_bytes(), "Embedded helper must be the committed fail-closed provider")
        self.assertFalse((self.app / "Contents/Resources").exists())

    def test_prepared_runner_records_the_fixture_cdhash_and_helper(self):
        subprocess.run(["/usr/bin/codesign", "--verify", "--strict", str(self.app)], check=True)
        self.assertEqual(self.recorded(CDHASH_KEY).stdout.strip(), fixture_proof.cdhash(self.app))
        self.assertEqual(self.record["cdhash"], fixture_proof.cdhash(self.app))
        helper = fixture_proof.embedded_helper((self.app / fixture_proof.EXECUTABLE).read_bytes())
        digest = __import__("hashlib").sha256(helper).hexdigest()
        self.assertEqual(self.recorded(HELPER_KEY).stdout.strip(), digest)
        self.assertEqual(self.record["sha256"][RECOVERY.helper.name], digest)

    def test_prepared_runner_does_not_accept_the_pointer_residual(self):
        self.assertNotEqual(self.recorded(POINTER_KEY).returncode, 0)

    def test_preparation_started_nothing(self):
        # Neither the helper's audit nor the app's state directory exists before a GUI run.
        self.assertFalse((self.root / "recovery-audit.ndjson").exists())
        self.assertFalse((self.root / "state").exists())


if __name__ == "__main__":
    if len(sys.argv) == 3:
        fixture_proof.prove(RECOVERY, Path(sys.argv[1]), Path(sys.argv[2]))
    else:
        unittest.main()
