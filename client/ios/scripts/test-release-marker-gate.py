#!/usr/bin/env python3
"""Host-only regressions for release-marker-gate.py (stubbed xcrun/strings; no Xcode build)."""
import importlib.util
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import tokenize
import unittest
from pathlib import Path

sys.dont_write_bytecode = True  # importing the gate must not leave __pycache__ in the tree
HERE = Path(__file__).resolve().parent
GATE = HERE / "release-marker-gate.py"
ROOT = HERE.parents[1]
spec = importlib.util.spec_from_file_location("release_marker_gate", GATE)
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)

MACHO = b"\xcf\xfa\xed\xfe" + b"\0" * 28
FAT32 = b"\xca\xfe\xba\xbe" + b"\0" * 28
FAT64 = b"\xca\xfe\xba\xbf" + b"\0" * 28  # what `lipo -create -fat64` writes
FAT64_SWAPPED = b"\xbf\xba\xfe\xca" + b"\0" * 28


class StubbedGate(unittest.TestCase):
    """Run the real script against a fake bundle with stub `xcrun` and `strings` tools."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.app = self.root / "Release-iphoneos" / "SsyncIOS.app"
        self.app.mkdir(parents=True)
        (self.app / "SsyncIOS").write_bytes(MACHO)
        (self.app / "Info.plist").write_bytes(b"<plist/>")
        self.strings_out = "Wi-Fi or LAN Only Transfers\n"
        self.nm_out = "0000 T _$s11SsyncIOSCore15RealVaultClientC\n"
        self.archs = "arm64"
        self.platform = "IOS"
        self.fail_tool = ""
        self.slice_strings_out = "slice\n"
        self.slice_nm_out = "_slice\n"
        self.thin_result = "ok"

    def tearDown(self):
        self.tmp.cleanup()

    def write_stubs(self):
        root = self.root
        (root / "strings.txt").write_text(self.strings_out)
        (root / "nm.txt").write_text(self.nm_out)
        (root / "slice-strings.txt").write_text(self.slice_strings_out)
        (root / "slice-nm.txt").write_text(self.slice_nm_out)
        fail = self.fail_tool
        # Thinned slices (named *.arm64 by the gate) get their own scanner output, so a test
        # can prove that a fat container's slice, not just the main executable, was scanned.
        (self.bin / "strings").write_text(
            "#!/bin/sh\n"
            + (f'[ "{fail}" = strings ] && exit 3\n' if fail else "")
            + f'case "$2" in *.arm64) cat "{root}/slice-strings.txt";; *) cat "{root}/strings.txt";; esac\n')
        (self.bin / "xcrun").write_text(
            "#!/bin/sh\n"
            + (f'[ "$1" = "{fail}" ] && exit 4\n' if fail else "")
            + 'magic() { head -c 4 "$1" | od -An -tx1 | tr -d " \\n"; }\n'
            + 'case "$1" in\n'
            '  lipo) if [ "$3" = -thin ]; then\n'
            f'          [ "{self.thin_result}" = fail ] && exit 5\n'
            f'          [ "{self.thin_result}" = bogus ] && {{ printf "junk" > "$6"; exit 0; }}\n'
            '          printf "\\317\\372\\355\\376" > "$6"; echo "$2" >> "' + str(root) + '/thinned.txt"\n'
            f'        else echo "{self.archs}"; fi;;\n'
            # The real vtool rejects fat64 ("file is not mach-o"); refuse every fat container.
            '  vtool) case "$(magic "$3")" in cafeba*|bebafe*|bfbafe*) echo "not mach-o" >&2; exit 1;; esac\n'
            f'         printf "Load command 11\\n      cmd LC_BUILD_VERSION\\n platform {self.platform}\\n";;\n'
            f'  nm) case "$3" in *.arm64) cat "{root}/slice-nm.txt";; *) cat "{root}/nm.txt";; esac;;\n'
            '  *) exit 9;;\n'
            'esac\n')
        for tool in ("strings", "xcrun"):
            (self.bin / tool).chmod(0o755)

    def run_gate(self, *args, app=None):
        self.write_stubs()
        env = dict(os.environ, PATH=f"{self.bin}:{os.environ['PATH']}")
        return subprocess.run([sys.executable, str(GATE), "--app", str(app or self.app), *args],
                              env=env, capture_output=True, text=True, timeout=30)

    def test_clean_shipping_passes(self):
        proc = self.run_gate()
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("ARTIFACT SCAN PASS (shipping=absent; artifact-only", proc.stdout)
        self.assertNotIn("release-marker-gate: PASS", proc.stdout)

    def test_each_marker_fails_shipping(self):
        for marker, kind in gate.MARKERS:
            with self.subTest(marker=marker):
                self.strings_out = "Wi-Fi or LAN Only Transfers\n" + (marker + "\n" if kind == "literal" else "")
                self.nm_out = "_RealVaultClient\n" + (f"_$s8SsyncIOS{marker}C\n" if kind == "symbol" else "")
                proc = self.run_gate()
                self.assertEqual(proc.returncode, 1)
                self.assertIn(marker, proc.stderr)

    def test_control_requires_every_marker(self):
        literals = [m for m, k in gate.MARKERS if k == "literal"]
        symbols = [m for m, k in gate.MARKERS if k == "symbol"]
        self.strings_out = "\n".join(["Wi-Fi or LAN Only Transfers", *literals]) + "\n"
        self.nm_out = "\n".join(["_RealVaultClient", *symbols]) + "\n"
        self.assertEqual(self.run_gate("--expect", "present").returncode, 0)
        # A literal seen only by nm is not proof that strings can detect it.
        self.strings_out = "Wi-Fi or LAN Only Transfers\n" + "\n".join(literals[1:]) + "\n"
        self.nm_out += literals[0] + "\n"
        proc = self.run_gate("--expect", "present")
        self.assertEqual(proc.returncode, 1)
        self.assertIn(literals[0], proc.stderr)

    def test_fails_closed(self):
        cases = {
            "missing strings anchor": dict(strings_out="unrelated\n"),
            "missing nm anchor": dict(nm_out="_unrelated\n"),
            "empty strings": dict(strings_out=""),
            "empty nm": dict(nm_out=""),
            "simulator slice": dict(platform="IOSSIMULATOR"),
            "fat binary": dict(archs="arm64 x86_64"),
            "strings error": dict(fail_tool="strings"),
            "nm error": dict(fail_tool="nm"),
            "lipo error": dict(fail_tool="lipo"),
        }
        defaults = {key: getattr(self, key) for attrs in cases.values() for key in attrs}
        for name, attrs in cases.items():
            with self.subTest(name):
                for key, value in {**defaults, **attrs}.items():
                    setattr(self, key, value)
                proc = self.run_gate()
                self.assertEqual(proc.returncode, 1, f"{name}: {proc.stdout}")
                self.assertIn("FAIL", proc.stderr)

    def test_rejects_non_release_product_and_missing_executable(self):
        debug = self.root / "Debug-iphoneos" / "SsyncIOS.app"
        debug.mkdir(parents=True)
        (debug / "SsyncIOS").write_bytes(MACHO)
        self.assertEqual(self.run_gate(app=debug).returncode, 1)
        (self.app / "SsyncIOS").write_bytes(b"#!/bin/sh\n")
        proc = self.run_gate()
        self.assertEqual(proc.returncode, 1)
        self.assertIn("main executable", proc.stderr)

    def test_scans_embedded_mach_o(self):
        framework = self.app / "Frameworks" / "Extra.framework"
        framework.mkdir(parents=True)
        (framework / "Extra").write_bytes(MACHO)
        report = self.root / "report.json"
        self.assertEqual(self.run_gate("--report", str(report)).returncode, 0)
        self.assertIn("Frameworks/Extra.framework/Extra", report.read_text())

    def embed(self, data, name="Extra"):
        framework = self.app / "Frameworks" / f"{name}.framework"
        framework.mkdir(parents=True, exist_ok=True)
        (framework / name).write_bytes(data)
        return f"SsyncIOS.app/Frameworks/{name}.framework/{name}"

    def test_embedded_fat_containers_are_scanned_through_arm64_slice(self):
        """FAT_MAGIC_64 (`ca fe ba bf`) and every other fat magic must be scanned, not skipped."""
        for label, data in (("fat64", FAT64), ("fat64 swapped", FAT64_SWAPPED), ("fat32", FAT32)):
            for marker, kind in gate.MARKERS:
                with self.subTest(label=label, marker=marker):
                    shutil.rmtree(self.app / "Frameworks", ignore_errors=True)
                    (self.root / "thinned.txt").unlink(missing_ok=True)
                    name = self.embed(data)
                    self.slice_strings_out = "slice\n" + (marker + "\n" if kind == "literal" else "")
                    self.slice_nm_out = "_slice\n" + (f"_$s5Extra{marker}C\n" if kind == "symbol" else "")
                    report = self.root / "report.json"
                    proc = self.run_gate("--report", str(report))
                    self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
                    self.assertIn(marker, proc.stderr)
                    doc = json.loads(report.read_text())
                    self.assertIn(name, doc["shipping"]["binaries"])
                    self.assertEqual(doc["shipping"]["fat_containers"], [name])
                    self.assertIn(str(self.app / "Frameworks"), (self.root / "thinned.txt").read_text())

    def test_clean_embedded_fat64_passes_and_control_detects_through_it(self):
        self.embed(FAT64)
        self.assertEqual(self.run_gate().returncode, 0)
        # Control: markers only inside the fat64 slice still count as detected.
        literals = [m for m, k in gate.MARKERS if k == "literal"]
        symbols = [m for m, k in gate.MARKERS if k == "symbol"]
        self.slice_strings_out = "\n".join(literals) + "\n"
        self.slice_nm_out = "\n".join(symbols) + "\n"
        self.assertEqual(self.run_gate("--expect", "present").returncode, 0)

    def test_fat64_fails_closed(self):
        cases = {"non-arm64 slice": dict(archs="arm64 x86_64"), "lipo -thin error": dict(thin_result="fail"),
                 "thin output not Mach-O": dict(thin_result="bogus"),
                 "simulator slice": dict(platform="IOSSIMULATOR")}
        for name, attrs in cases.items():
            with self.subTest(name):
                self.archs, self.thin_result, self.platform = "arm64", "ok", "IOS"
                for key, value in attrs.items():
                    setattr(self, key, value)
                self.embed(FAT64)
                proc = self.run_gate()
                self.assertEqual(proc.returncode, 1, f"{name}: {proc.stdout}")
                self.assertIn("FAIL", proc.stderr)

    def test_fat64_main_executable(self):
        (self.app / "SsyncIOS").write_bytes(FAT64)
        self.slice_strings_out = self.strings_out
        self.slice_nm_out = self.nm_out
        self.assertEqual(self.run_gate().returncode, 0)

    def test_artifact_scan_is_not_a_paired_qualification(self):
        report = self.root / "report.json"
        proc = self.run_gate("--report", str(report))
        self.assertEqual(proc.returncode, 0, proc.stderr)
        doc = json.loads(report.read_text())
        self.assertEqual(doc["result"], "ARTIFACT_SCAN_PASS")
        self.assertEqual(doc["qualification"], "artifact-only")
        self.assertIs(doc["qualified"], False)
        # Control-only scans are artifact-only too.
        literals = [m for m, k in gate.MARKERS if k == "literal"]
        symbols = [m for m, k in gate.MARKERS if k == "symbol"]
        self.strings_out += "\n".join(literals) + "\n"
        self.nm_out += "\n".join(symbols) + "\n"
        proc = self.run_gate("--expect", "present", "--report", str(report))
        self.assertEqual(proc.returncode, 0, proc.stderr)
        doc = json.loads(report.read_text())
        self.assertEqual((doc["result"], doc["qualified"]), ("ARTIFACT_SCAN_PASS", False))
        # Failures stay FAIL and unqualified.
        proc = self.run_gate("--report", str(report))
        self.assertEqual(proc.returncode, 1)
        doc = json.loads(report.read_text())
        self.assertEqual((doc["result"], doc["qualification"], doc["qualified"]), ("FAIL", "artifact-only", False))

class PairedQualification(unittest.TestCase):
    """--build reports the bare PASS only for a paired shipping + control result."""

    def run_main(self, outcomes):
        reports = {"shipping": "S", "control": "C"}
        original = (gate.build, gate.scan, gate.evaluate)
        built = {}
        def fake_build(derived, project, control):
            built[control] = derived
            return reports["control" if control else "shipping"]
        def fake_scan(app):
            return {"app": app, "markers": {}, "anchors": {}}
        def fake_evaluate(report, expect):
            return outcomes[report["app"]]
        gate.build, gate.scan, gate.evaluate = fake_build, fake_scan, fake_evaluate
        try:
            with tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp) / "r.json"
                out, err = io.StringIO(), io.StringIO()
                saved = sys.stdout, sys.stderr
                sys.stdout, sys.stderr = out, err
                try:
                    rc = gate.main(["--build", "--work-dir", str(Path(tmp) / "w"), "--report", str(path)])
                finally:
                    sys.stdout, sys.stderr = saved
                return rc, json.loads(path.read_text()), out.getvalue()
        finally:
            gate.build, gate.scan, gate.evaluate = original

    def test_paired_pass(self):
        rc, doc, out = self.run_main({"S": [], "C": []})
        self.assertEqual(rc, 0)
        self.assertEqual((doc["result"], doc["qualification"], doc["qualified"]), ("PASS", "paired", True))
        self.assertEqual((doc["shipping"]["expect"], doc["control"]["expect"]), ("absent", "present"))
        self.assertIn("release-marker-gate: PASS (paired qualification: shipping=absent, control=present)", out)

    def test_paired_fail_when_control_cannot_detect(self):
        rc, doc, _ = self.run_main({"S": [], "C": ["FakeVaultClient"]})
        self.assertEqual(rc, 1)
        self.assertEqual((doc["result"], doc["qualification"], doc["qualified"]), ("FAIL", "paired", False))


class MarkerDefinition(unittest.TestCase):
    def test_exactly_twelve_detectable_markers(self):
        gate.validate_markers()
        self.assertEqual(len(gate.MARKERS), 12)

    def test_short_literal_is_rejected(self):
        original = gate.MARKERS
        try:
            gate.MARKERS = (("-uiTestDemo", "literal"),) + original[1:]
            with self.assertRaisesRegex(gate.GateError, "invisible"):
                gate.validate_markers()
        finally:
            gate.MARKERS = original

    def test_markers_are_debug_only_app_sources(self):
        """Each marker must still exist in app sources, and only in DEBUG/excluded code."""
        app = ROOT / "ios/SsyncIOSApp/SsyncIOS"
        fake = ROOT / "ios/SsyncIOSKit/Sources/SsyncIOSFake/FakeVaultClient.swift"
        shipped = list(app.glob("*.swift")) + list((ROOT / "ios/SsyncIOSKit/Sources/SsyncIOSCore").glob("*.swift"))
        for marker, _ in gate.MARKERS:
            with self.subTest(marker=marker):
                seen = False
                for path in shipped:
                    for line, active in debug_lines(path.read_text(encoding="utf-8")):
                        if marker in line:
                            seen = True
                            self.assertFalse(active, f"{marker} outside #if DEBUG in {path.name}")
                seen |= marker in fake.read_text(encoding="utf-8")
                self.assertTrue(seen, f"{marker} no longer appears in app or fake sources")

    def test_debug_region_parser(self):
        src = ('#if DEBUG\nlet a = "M1"\n#else\nlet b = "M2"\n#endif\n'
               'let c = "x" // M3\nlet d = "http://M4"\n#if os(iOS)\nlet e = M5\n#endif\n')
        active = {m: a for line, a in debug_lines(src) for m in ("M1", "M2", "M3", "M4", "M5") if m in line}
        self.assertEqual(active, {"M1": False, "M2": True, "M4": True, "M5": True})

    def test_unknown_conditions_are_conservative(self):
        """Branches of non-DEBUG conditions may compile on iOS and must count as Release code."""
        def active(src):
            return {m: a for line, a in debug_lines(src) for m in ("M1", "M2", "M3", "M4") if m in line}
        # The #else of an unknown condition compiles on iOS (the reviewer's counterexample).
        self.assertEqual(active("#if os(macOS)\nlet a = M1\n#else\nlet b = M2\n#endif\n"),
                         {"M1": True, "M2": True})
        self.assertEqual(active("#if !targetEnvironment(simulator)\nM1\n#else\nM2\n#endif\n"),
                         {"M1": True, "M2": True})
        # #elseif chains: only DEBUG branches (or branches after a definitely-taken one) are excluded.
        self.assertEqual(active("#if os(macOS)\nM1\n#elseif DEBUG\nM2\n#elseif os(iOS)\nM3\n#else\nM4\n#endif\n"),
                         {"M1": True, "M2": False, "M3": True, "M4": True})
        self.assertEqual(active("#if DEBUG\nM1\n#elseif os(iOS)\nM2\n#else\nM3\n#endif\n"),
                         {"M1": False, "M2": True, "M3": True})
        self.assertEqual(active("#if !DEBUG\nM1\n#elseif os(iOS)\nM2\n#else\nM3\n#endif\n"),
                         {"M1": True, "M2": False, "M3": False})
        self.assertEqual(active("#if DEBUG\nM1\n#elseif DEBUG\nM2\n#else\nM3\n#endif\n"),
                         {"M1": False, "M2": False, "M3": True})
        # Compound conditions: && with DEBUG is excluded; || and negation are unknown.
        self.assertEqual(active("#if DEBUG && os(iOS)\nM1\n#else\nM2\n#endif\n#if DEBUG || os(iOS)\nM3\n#endif\n"
                                "#if !(DEBUG && os(iOS))\nM4\n#endif\n"),
                         {"M1": False, "M2": True, "M3": True, "M4": True})
        self.assertEqual(active("#if (DEBUG)\nM1\n#endif\n#if DEBUGX\nM2\n#endif\n"), {"M1": False, "M2": True})
        # Nesting: an unknown #else inside DEBUG stays excluded; DEBUG inside unknown stays excluded.
        self.assertEqual(active("#if DEBUG\n#if os(macOS)\nM1\n#else\nM2\n#endif\n#endif\n"
                                "#if os(iOS)\n#if DEBUG\nM3\n#else\nM4\n#endif\n#endif\n"),
                         {"M1": False, "M2": False, "M3": False, "M4": True})

    def test_nested_boolean_conditions(self):
        """Negation/conjunction/disjunction nest correctly; unparsed input is unknown."""
        rv = release_value
        self.assertIs(rv("!(os(iOS) && DEBUG && canImport(Foundation))"), True)  # the reviewer's counterexample
        self.assertIs(rv("!(DEBUG && os(iOS))"), True)
        self.assertIsNone(rv("!(DEBUG || os(iOS))"))
        self.assertIs(rv("!(DEBUG || DEBUG)"), True)
        self.assertIsNone(rv("!(!DEBUG && os(iOS))"))
        self.assertIs(rv("os(iOS) && (DEBUG || DEBUG)"), False)
        self.assertIsNone(rv("os(iOS) && (DEBUG || canImport(X))"))
        self.assertIs(rv("os(iOS) || !DEBUG"), True)
        self.assertIsNone(rv("os(iOS) || DEBUG"))
        self.assertIs(rv("DEBUG && os(iOS) || DEBUG"), False)
        self.assertIsNone(rv("os(iOS) && DEBUG || canImport(Foundation)"))
        for bad in ("", "DEBUG &&", "(DEBUG", "DEBUG)", "DEBUG DEBUG", "os(iOS", "1 && DEBUG", "DEBUG & x"):
            self.assertIsNone(rv(bad), bad)

    def test_condition_parser_matches_swift_compiler(self):
        """Cross-check release_value() against swiftc for an arm64 iphoneos build without -DDEBUG."""
        import itertools, shutil, subprocess
        if not shutil.which("xcrun") or not shutil.which("swiftc"):
            self.skipTest("swiftc/xcrun unavailable")
        sdk = subprocess.run(["xcrun", "--sdk", "iphoneos", "--show-sdk-path"], capture_output=True, text=True)
        if sdk.returncode:
            self.skipTest("iphoneos SDK unavailable")
        atoms = ["DEBUG", "os(iOS)", "os(macOS)", "canImport(Foundation)"]
        conds = set()
        for a, b, c in itertools.product(atoms, repeat=3):
            for n in ("", "!"):
                for op1, op2 in itertools.product(("&&", "||"), repeat=2):
                    conds.add(f"{n}({a} {op1} {b} {op2} {c})")
                    conds.add(f"{n}({a} {op1} ({b} {op2} {c}))")
                    conds.add(f"{n}(!{a} {op1} !({b} {op2} {c}))")
                    conds.add(f"{a} {op1} {n}({b} {op2} {c})")
        conds = sorted(conds | {"!(os(iOS) && DEBUG && canImport(Foundation))"})
        src = "".join(f'#if {c}\n#error("T{i}")\n#endif\n' for i, c in enumerate(conds))
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "c.swift"
            path.write_text(src)
            res = subprocess.run(["xcrun", "--sdk", "iphoneos", "swiftc", "-typecheck", "-target",
                                  "arm64-apple-ios16.0", "-sdk", sdk.stdout.strip(), str(path)],
                                 capture_output=True, text=True)
        compiled = {int(m) for m in re.findall(r"error: T(\d+)", res.stderr)}
        self.assertTrue(compiled, res.stderr[-500:])
        definite = 0
        for i, cond in enumerate(conds):
            value = release_value(cond)
            if value is not None:
                definite += 1
                self.assertEqual(value, i in compiled, cond)
        self.assertGreater(definite, 100)

class PythonCompatibility(unittest.TestCase):
    """The documented `python3` may be Xcode's /usr/bin/python3 (3.9)."""

    SCRIPTS = ("release-marker-gate.py", "test-release-marker-gate.py", "bounded-command.py")

    def test_no_pep701_quote_reuse(self):
        """Reject f-strings whose replacement fields reuse the enclosing quote (3.12+ only)."""
        if not hasattr(tokenize, "FSTRING_START"):
            self.skipTest("this interpreter predates PEP 701; importing the gate already proved it parses")
        for script in self.SCRIPTS:
            source = (HERE / script).read_text(encoding="utf-8")
            quotes = []
            for tok in tokenize.generate_tokens(io.StringIO(source).readline):
                if tok.type == tokenize.FSTRING_START:
                    quote = tok.string.lstrip("rRfFbBuU")
                    self.assertFalse(quotes and quotes[-1] == quote,
                                     f"{script}:{tok.start[0]} nested f-string reuses {quote}")
                    quotes.append(quote)
                elif tok.type == tokenize.FSTRING_END:
                    quotes.pop()
                elif tok.type == tokenize.STRING and quotes:
                    body = tok.string.lstrip("rRbBuU")
                    for quote in quotes:
                        self.assertFalse(body.startswith(quote), f"{script}:{tok.start[0]} string reuses {quote}")

    def test_scripts_start_under_oldest_available_python3(self):
        """Parse and run --help with an interpreter older than 3.12 when one is installed."""
        candidates = [os.environ.get("RELEASE_MARKER_GATE_OLD_PYTHON"), "/usr/bin/python3",
                      shutil.which("python3.9"), shutil.which("python3.10"), shutil.which("python3.11")]
        for python in filter(None, candidates):
            try:
                version = subprocess.run([python, "-c", "import sys; print(sys.version_info[:2] < (3, 12))"],
                                         capture_output=True, text=True, timeout=30)
            except OSError:
                continue
            if version.stdout.strip() == "True":
                break
        else:
            self.skipTest("no Python < 3.12 available")
        for script in self.SCRIPTS:
            with self.subTest(python=python, script=script):
                proc = subprocess.run([python, "-B", "-c", "import ast, sys; ast.parse(open(sys.argv[1]).read())",
                                       str(HERE / script)], capture_output=True, text=True, timeout=30)
                self.assertEqual(proc.returncode, 0, proc.stderr)
        proc = subprocess.run([python, "-B", str(GATE), "--help"], capture_output=True, text=True, timeout=30)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("--build", proc.stdout)

    def test_readme_lists_the_markers(self):
        readme = (ROOT / "ios/README.md").read_text(encoding="utf-8")
        for marker, _ in gate.MARKERS:
            self.assertIn(f"`{marker}`", readme)


def strip_comment(line):
    """Drop a trailing // comment that is outside a single-line string literal."""
    in_string = escaped = False
    for i, ch in enumerate(line):
        if in_string:
            escaped = ch == "\\" and not escaped
            if ch == '"' and not escaped:
                in_string = False
        elif ch == '"':
            in_string, escaped = True, False
        elif line.startswith("//", i):
            return line[:i]
    return line


IF_RE = re.compile(r"#(if|elseif)\b(.*)$")

def release_value(condition):
    """Truth of a `#if`/`#elseif` condition in a Release (non-DEBUG) build: False, True or None.

    Only DEBUG is known (undefined in Release). Everything else (os(), canImport(),
    targetEnvironment(), custom flags) is unknown and may be true for an iOS device build.
    Conditions are parsed with Swift precedence (`!` > `&&` > `||`, parentheses) into
    three-valued logic; anything unparseable is unknown (None), never False.
    """
    tokens = _tokenize(condition)
    if tokens is None:
        return None
    try:
        value, pos = _parse_or(tokens, 0)
    except ValueError:
        return None
    return value if pos == len(tokens) else None

_TOKEN_RE = re.compile(r"\s*(&&|\|\||!|\(|\)|[A-Za-z_][A-Za-z0-9_]*)")

def _tokenize(text):
    """Tokens of a condition; a call such as os(iOS) collapses to one unknown atom."""
    tokens, pos, text = [], 0, text.strip()
    while pos < len(text):
        match = _TOKEN_RE.match(text, pos)
        if not match:
            return None
        tok, pos = match.group(1), match.end()
        if tok[0].isalpha() or tok[0] == "_":
            if text[pos:pos + 1] == "(":  # function-style feature check: skip balanced arguments
                depth = 0
                for i in range(pos, len(text)):
                    depth += {"(": 1, ")": -1}.get(text[i], 0)
                    if depth == 0:
                        break
                else:
                    return None
                pos = i + 1
                tok = "?"
            elif tok != "DEBUG":
                tok = "?"
        tokens.append(tok)
    return tokens

def _k_not(v):
    return None if v is None else not v

def _parse_or(tokens, pos):
    value, pos = _parse_and(tokens, pos)
    while pos < len(tokens) and tokens[pos] == "||":
        rhs, pos = _parse_and(tokens, pos + 1)
        value = True if (value is True or rhs is True) else (False if (value is False and rhs is False) else None)
    return value, pos

def _parse_and(tokens, pos):
    value, pos = _parse_unary(tokens, pos)
    while pos < len(tokens) and tokens[pos] == "&&":
        rhs, pos = _parse_unary(tokens, pos + 1)
        value = False if (value is False or rhs is False) else (True if (value is True and rhs is True) else None)
    return value, pos

def _parse_unary(tokens, pos):
    if pos >= len(tokens):
        raise ValueError("unexpected end")
    tok = tokens[pos]
    if tok == "!":
        value, pos = _parse_unary(tokens, pos + 1)
        return _k_not(value), pos
    if tok == "(":
        value, pos = _parse_or(tokens, pos + 1)
        if pos >= len(tokens) or tokens[pos] != ")":
            raise ValueError("missing )")
        return value, pos + 1
    if tok == "DEBUG":
        return False, pos + 1
    if tok == "?":
        return None, pos + 1
    raise ValueError("unexpected " + tok)

def debug_lines(text):
    """Yield (line, possibly_compiled_in_release) for a Swift source.

    A line counts as excluded from Release only if some enclosing branch is definitely
    inactive when DEBUG is undefined. Branches of unknown conditions (including the `#else`
    or `#elseif` after one) are conservatively treated as compiled.
    """
    # Each frame: [current branch value, some earlier branch definitely taken, all earlier definitely not taken]
    stack = []
    for raw in text.splitlines():
        line = strip_comment(raw)
        directive = line.strip()
        match = IF_RE.match(directive)
        if match and match.group(1) == "if":
            value = release_value(match.group(2))
            stack.append([value, value is True, value is False])
        elif match and stack:  # #elseif
            frame = stack[-1]
            value = False if frame[1] else release_value(match.group(2))
            if value is not False and not frame[2]:
                value = None if value is True else value  # an earlier unknown branch may have been taken
            frame[0] = value
            frame[1] = frame[1] or (value is True)
            frame[2] = frame[2] and value is False
        elif re.match(r"#else\b", directive) and stack:
            frame = stack[-1]
            frame[0] = False if frame[1] else (True if frame[2] else None)
            frame[1], frame[2] = True, False
        elif re.match(r"#endif\b", directive) and stack:
            stack.pop()
        yield line, all(frame[0] is not False for frame in stack)

if __name__ == "__main__":
    unittest.main()
