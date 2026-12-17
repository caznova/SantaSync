#!/usr/bin/env python3
"""arm64 Device Release 12-marker `strings`/`nm` gate (PHASE3_PLAN P3-I1 / P3-Q1).

The plan requires an arm64 device Release build whose `strings` and `nm` counts are `0/0`
for 12 markers, but did not name them. This file is the checked-in definition: each
marker is a test/demo-only identifier that the app compiles only under `#if DEBUG` (or
excludes from Release via `EXCLUDED_SOURCE_FILE_NAMES`). Its presence in a shipping
binary would mean that the RAM fake, PhotoKit seeding/deletion, demo credentials or test
launch switches had shipped.

A 0/0 count is only evidence if the scanner could have seen the marker. Optimized Swift
stores string literals of at most 15 UTF-8 bytes as immediates, invisible to `strings`
(observed for `-uiTestDemo` and `-uiTestReadOnly`). Literal markers are therefore longer
than 15 bytes, and `--build` also builds a detection control: the same optimized Release
configuration with `DEBUG` defined and no excluded sources. Every marker must be found in
that control, and absent (0/0) from the shipping product built from the same tree.

Modes:
  --build            fresh shipping + control Release iphoneos builds (unsigned), then scan both.
  --app PATH         scan an existing shipping SsyncIOS.app (must be under Release-iphoneos).
  --app PATH --expect present   scan a control product: every marker must be found.

Only --build is a qualification ("result": "PASS", "qualification": "paired"). A standalone
--app scan is artifact-only: on success it reports "result": "ARTIFACT_SCAN_PASS",
"qualified": false, because it does not show that the scanner could detect the markers in a
control built from the same tree.

Fat containers (FAT_MAGIC and FAT_MAGIC_64, either byte order) are scanned through their
arm64 slice extracted with `lipo -thin`; they must still contain exactly arm64.

The scan fails closed: a scanner error, empty `strings`/`nm` output, a non-arm64 or
non-iOS-device Mach-O, or a missing shipping anchor fails the gate.
"""
import argparse
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

# The canonical 12 markers: (marker, kind). `literal` markers are string literals
# (> 15 UTF-8 bytes, detected by `strings`); `symbol` markers are Swift type names
# (detected by `nm`). Keep ios/README.md in sync.
MARKERS = (
    ("-uiTestMaintenance", "literal"),             # fake maintenance/GC launch switch
    ("-uiTestPendingErase", "literal"),            # forced pending-erase launch route
    ("-uiTestPrivacyShield", "literal"),           # forced privacy shield
    ("-uiTestSearchQuery", "literal"),             # pre-seeded search field
    ("-uiTestSeedPhotos", "literal"),              # PhotoKit asset creation
    ("-uiTestCleanupPhotos", "literal"),           # PhotoKit asset deletion
    ("io.acaz.ssync.uiTestDemo", "literal"),       # demo-mode defaults suite (-uiTestDemo container)
    ("ssync-demo-pass-1234", "literal"),           # fixed demo vault password
    ("debug.firstSyncCheckpointTrust", "literal"), # hidden fake-state accessibility probe
    ("FakeVaultClient", "symbol"),                 # RAM-only fake client type
    ("PhotoKitTest", "symbol"),                    # DEBUG PhotoKit mutation helper type
    ("VaultScreenDemoState", "symbol"),            # demo launch state type (-demoState)
)
SMALL_STRING_MAX = 15

# Shipping anchors prove that the scan actually read the app's code and strings.
ANCHORS = {"nm": "RealVaultClient", "strings": "Wi-Fi or LAN Only Transfers"}


class GateError(Exception):
    pass


def validate_markers():
    names = [m for m, _ in MARKERS]
    if len(names) != 12 or len(set(names)) != 12:
        raise GateError("the gate must define exactly 12 distinct markers")
    for marker, kind in MARKERS:
        if kind not in ("literal", "symbol"):
            raise GateError(f"{marker}: unknown kind {kind}")
        if kind == "literal" and len(marker.encode()) <= SMALL_STRING_MAX:
            raise GateError(f"{marker}: literal of <= {SMALL_STRING_MAX} bytes is invisible to strings when optimized")
    if len(ANCHORS["strings"].encode()) <= SMALL_STRING_MAX:
        raise GateError("strings anchor is too short to be visible")


def run(cmd):
    try:
        proc = subprocess.run(cmd, capture_output=True, check=False)
    except OSError as error:
        raise GateError(f"{cmd[0]}: {error}") from error
    if proc.returncode != 0:
        raise GateError(f"{' '.join(cmd[:3])}: exit {proc.returncode}: {proc.stderr.decode(errors='replace')[:400]}")
    return proc.stdout


# Thin Mach-O (64/32-bit, both byte orders) and fat containers (FAT_MAGIC/FAT_CIGAM and
# FAT_MAGIC_64/FAT_CIGAM_64). `lipo -create -fat64` emits `ca fe ba bf`; missing it would
# silently drop an embedded binary from the scan.
THIN_MAGIC = {b"\xcf\xfa\xed\xfe", b"\xfe\xed\xfa\xcf", b"\xce\xfa\xed\xfe", b"\xfe\xed\xfa\xce"}
FAT_MAGIC = {b"\xca\xfe\xba\xbe", b"\xbe\xba\xfe\xca", b"\xca\xfe\xba\xbf", b"\xbf\xba\xfe\xca"}
MACHO_MAGIC = THIN_MAGIC | FAT_MAGIC

def magic(path: Path) -> bytes:
    try:
        with path.open("rb") as f:
            return f.read(4)
    except OSError as error:
        raise GateError(f"{path}: {error}") from error

def is_macho(path: Path) -> bool:
    return magic(path) in MACHO_MAGIC

def binaries(app: Path):
    found = sorted(p for p in app.rglob("*") if p.is_file() and not p.is_symlink() and is_macho(p))
    executable = app / app.stem
    if executable not in found:
        raise GateError(f"main executable {executable} missing or not Mach-O")
    return found

def thin_slice(binary: Path, scratch: Path) -> Path:
    """Return a thin arm64 Mach-O to inspect: the binary itself, or its extracted arm64 slice.

    `vtool` cannot read fat64 containers, and per-slice tools must see the same bytes, so
    every fat container (after the exactly-arm64 check) is thinned with `lipo -thin arm64`.
    """
    if magic(binary) not in FAT_MAGIC:
        return binary
    out = scratch / f"{len(list(scratch.iterdir()))}-{binary.name}.arm64"
    run(["xcrun", "lipo", str(binary), "-thin", "arm64", "-output", str(out)])
    if not out.is_file() or magic(out) not in THIN_MAGIC:
        raise GateError(f"{binary.name}: lipo -thin arm64 did not produce a thin Mach-O")
    return out

def check_archs(binary: Path):
    archs = run(["xcrun", "lipo", "-archs", str(binary)]).decode().split()
    if archs != ["arm64"]:
        raise GateError(f"{binary.name}: architectures {archs}, expected exactly arm64")

def check_platform(binary: Path, name: str):
    build = run(["xcrun", "vtool", "-show-build", str(binary)]).decode()
    platforms = [line.split()[1] for line in build.splitlines() if line.strip().startswith("platform ")]
    if not platforms or set(platforms) != {"IOS"}:
        raise GateError(f"{name}: LC_BUILD_VERSION platforms {platforms}, expected IOS (device)")


def scan(app: Path):
    app = app.resolve()
    if not app.is_dir() or app.suffix != ".app":
        raise GateError(f"{app}: not an .app bundle")
    if app.parent.name != "Release-iphoneos":
        raise GateError(f"{app}: product is not under Release-iphoneos")
    report = {"app": str(app), "binaries": [], "fat_containers": [], "markers": {m: {"kind": k, "strings": 0, "nm": 0} for m, k in MARKERS}}
    anchors = {k: 0 for k in ANCHORS}
    with tempfile.TemporaryDirectory(prefix="ssync-release-markers-thin.") as scratch:
        for binary in binaries(app):
            name = str(binary.relative_to(app.parent))
            check_archs(binary)
            target = thin_slice(binary, Path(scratch))
            check_platform(target, name)
            outputs = {"strings": run(["strings", "-a", str(target)]),
                       "nm": run(["xcrun", "nm", "-a", str(target)])}
            for tool, out in outputs.items():
                if not out.strip():
                    raise GateError(f"{name}: empty {tool} output")
                for marker, _ in MARKERS:
                    report["markers"][marker][tool] += out.count(marker.encode())
                anchors[tool] += out.count(ANCHORS[tool].encode())
            report["binaries"].append(name)
            if target != binary:
                report["fat_containers"].append(name)
    report["anchors"] = {f"{tool}:{ANCHORS[tool]}": n for tool, n in anchors.items()}
    if not all(anchors.values()):
        raise GateError(f"shipping anchors not found {report['anchors']}: the scan read no app code")
    return report


def evaluate(report, expect):
    counts = report["markers"]
    if expect == "present":
        # A marker counts as detectable only through the tool its kind relies on.
        return [m for m, c in counts.items() if c["strings" if c["kind"] == "literal" else "nm"] == 0]
    return [m for m, c in counts.items() if c["strings"] or c["nm"]]


def build(derived: Path, project: Path, control: bool) -> Path:
    if derived.exists():
        raise GateError(f"{derived}: DerivedData must be fresh")
    cmd = [sys.executable, str(Path(__file__).with_name("bounded-command.py")), "1800",
           "xcodebuild", "build", "-project", str(project), "-scheme", "SsyncIOS",
           "-configuration", "Release", "-sdk", "iphoneos", "-destination", "generic/platform=iOS",
           "-derivedDataPath", str(derived), "ENABLE_TESTABILITY=NO", "CODE_SIGNING_ALLOWED=NO"]
    if control:
        cmd += ["SWIFT_ACTIVE_COMPILATION_CONDITIONS=DEBUG", "EXCLUDED_SOURCE_FILE_NAMES="]
    env = {k: v for k, v in os.environ.items() if k != "SDKROOT"}
    if subprocess.run(cmd, env=env, check=False).returncode != 0:
        raise GateError(f"Release iphoneos {'control' if control else 'shipping'} build failed")
    return derived / "Build/Products/Release-iphoneos/SsyncIOS.app"


def print_report(label, report):
    print(f"== {label}: {report['app']}")
    for marker, c in report["markers"].items():
        print(f"  {marker:32} {c['kind']:7} strings={c['strings']} nm={c['nm']}")
    print(f"  anchors {report['anchors']}")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--build", action="store_true")
    source.add_argument("--app", type=Path)
    parser.add_argument("--expect", choices=("absent", "present"), default="absent")
    parser.add_argument("--work-dir", type=Path, help="fresh directory for --build DerivedData")
    parser.add_argument("--report", type=Path, help="write the JSON report here")
    args = parser.parse_args(argv)
    if args.build and args.expect != "absent":
        parser.error("--build always checks shipping=absent and control=present")
    results, failed = {}, False
    try:
        validate_markers()
        if args.build:
            root = Path(__file__).resolve().parents[2]
            work = args.work_dir or Path(tempfile.mkdtemp(prefix="ssync-release-markers."))
            project = root / "ios/SsyncIOSApp/SsyncIOS.xcodeproj"
            plan = [("shipping", build(work / "shipping", project, False), "absent"),
                    ("control", build(work / "control", project, True), "present")]
        else:
            plan = [("shipping" if args.expect == "absent" else "control", args.app, args.expect)]
        for label, app, expect in plan:
            report = scan(app)
            bad = evaluate(report, expect)
            report.update(expect=expect, result="FAIL" if bad else "PASS", failures=bad)
            results[label] = report
            print_report(label, report)
            if bad:
                failed = True
                print(f"release-marker-gate: {label} FAIL (expected {expect}): {bad}", file=sys.stderr)
    except GateError as error:
        print(f"release-marker-gate: FAIL: {error}", file=sys.stderr)
        failed = True
    # Only --build qualifies the gate: it pairs the shipping scan with a detection control
    # built from the same tree. A standalone --app scan proves only that one artifact matched
    # its expectation, so it never reports the bare "PASS" of a paired qualification.
    qualification = "paired" if args.build else "artifact-only"
    if failed:
        result = "FAIL"
    elif qualification == "paired":
        result = "PASS"
    else:
        result = "ARTIFACT_SCAN_PASS"
    if args.report:
        document = {"result": result, "qualification": qualification,
                    "qualified": result == "PASS"}
        document.update(results)
        args.report.write_text(json.dumps(document, indent=2) + "\n", encoding="utf-8")
    if failed:
        return 1
    # Python 3.9 compatible (no quote reuse inside f-string replacement fields).
    summary = ", ".join("{}={}".format(label, report["expect"]) for label, report in results.items())
    if qualification == "paired":
        print("release-marker-gate: PASS (paired qualification: {})".format(summary))
    else:
        print("release-marker-gate: ARTIFACT SCAN PASS ({}; artifact-only, not a paired qualification)"
              .format(summary))
    return 0

if __name__ == "__main__":
    sys.exit(main())
