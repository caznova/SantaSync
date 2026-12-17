"""Binary separation of a UI fixture build, and the proof the UI test runner binds before a spawn.

Shared by `check-queue-fixture.py` and `check-recovery-fixture.py`. Nothing here is launched: the
fixture, the shipping executable and the stand-ins the tests compile are only read, copied and signed.
"""
import hashlib
import json
from pathlib import Path
import plistlib
import re
import shutil
import struct
import subprocess
import uuid

HERE = Path(__file__).resolve().parent
EXECUTABLE = "Contents/MacOS/SsyncMacApp"
# The helper is a section of the fixture executable, never a file of the bundle: the app runs the
# text of its own signed image, so the code directory hash covers the helper that runs.
SEGMENT, SECTION = "__TEXT", "__ssync_helper"
SHIPPING = ("KeychainSessionStore", "SecItemAdd", "SecItemCopyMatching", "SecItemDelete", "LAContext",
            "SMAppService", "NWPathMonitor", "io.acaz.ssync.network-path", "standardUserDefaults")
# Frameworks the shipping app links, by install-name fragment. A fixture links none of them: its
# Keychain session store, its host path monitor and its login-item service are all compiled out.
FRAMEWORKS = ("Network", "Security", "LocalAuthentication", "ServiceManagement")


class Kind:
    def __init__(self, name, bundle, wiring, foreign):
        self.name = name
        self.bundle = bundle
        self.proof = f"{name}-binary-proof.json"
        self.helper = HERE / f"{name}-fixture.py"
        self.prefix = f"io.acaz.ssync.{name}-ui-fixture."
        self.wiring = wiring
        self.foreign = foreign  # The other kind's session store: a build is one fixture, never both.


QUEUE = Kind("queue", "sSync UI Fixture.app",
             ("QueueFixtureSessionStore", "queueFixtureMountPath", "SSYNC_QUEUE_ALLOW_RUN",
              "QueueFixtureLogin", "QueueFixtureWorkspace"), "RecoveryFixtureSessionStore")
RECOVERY = Kind("recovery", "sSync Recovery Fixture.app",
                ("RecoveryFixtureSessionStore", "recoveryFixtureMountPath", "RecoveryFixtureLogin",
                 "RecoveryFixtureWorkspace"), "QueueFixtureSessionStore")


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def libraries(binary):
    """Install names of the dynamic libraries `binary` loads."""
    listing = subprocess.check_output(["/usr/bin/otool", "-L", str(binary)], text=True).splitlines()[1:]
    return [line.strip().split(" (compatibility version", 1)[0] for line in listing if line.strip()]


def linked(libraries, framework):
    return any(f"/{framework}.framework/" in name for name in libraries)


def embedded_helper(image):
    """The bytes of the one `__TEXT,__ssync_helper` section of the thin 64-bit Mach-O `image`, or
    None if it has no such section. Anything else (fat, truncated, two such sections) is refused."""
    require(len(image) >= 32 and image[:4] == b"\xcf\xfa\xed\xfe", "not a thin 64-bit Mach-O executable")
    count, size = struct.unpack_from("<II", image, 16)
    require(32 + size <= len(image), "load commands exceed the image")
    found, offset = [], 32
    for _ in range(count):
        require(offset + 8 <= 32 + size, "truncated load command")
        command, length = struct.unpack_from("<II", image, offset)
        require(length >= 8 and offset + length <= 32 + size, "malformed load command")
        if command == 0x19:  # LC_SEGMENT_64
            require(length >= 72, "malformed segment")
            sections = struct.unpack_from("<I", image, offset + 64)[0]
            require(72 + 80 * sections <= length, "sections exceed their segment")
            for index in range(sections):
                at = offset + 72 + 80 * index
                section, segment = (image[at + n:at + n + 16].rstrip(b"\0").decode("latin-1") for n in (0, 16))
                if (segment, section) == (SEGMENT, SECTION):
                    length_, = struct.unpack_from("<Q", image, at + 40)
                    start, = struct.unpack_from("<I", image, at + 48)
                    require(0 < start and start + length_ <= len(image), "helper section exceeds the image")
                    found.append(image[start:start + length_])
        offset += length
    require(len(found) <= 1, "more than one embedded helper")
    return found[0] if found else None


def inspect(binary, kind):
    """A fixture executable of `kind` carries that fixture's wiring, exactly the committed helper as
    its embedded section, and nothing of the shipping app or the other fixture. The shipping
    executable (`kind` None) is the reverse, in its tokens as in its framework linkage. Returns the
    embedded helper's bytes (None for shipping)."""
    image = binary.read_bytes()
    print(f"{binary}: sha256={hashlib.sha256(image).hexdigest()}")
    expectations = [(token, kind is None) for token in SHIPPING]
    for other in (QUEUE, RECOVERY):
        expectations += [(token, other is kind) for token in other.wiring]
    for token, expected in expectations:
        found = token.encode() in image
        require(found == expected, f"{binary}: {token} present={found}, expected={expected}")
        print(f"  {token}: {'present' if found else 'absent'}")
    names = libraries(binary)
    for framework in FRAMEWORKS:
        found = linked(names, framework)
        require(found == (kind is None),
                f"{binary}: {framework}.framework linkage present={found}, expected={kind is None}")
        print(f"  direct {framework}.framework linkage: {'present' if found else 'absent'}")
    helper = embedded_helper(image)
    if kind is None:
        require(helper is None, f"{binary}: shipping executable embeds a fixture helper")
        print(f"  {SEGMENT},{SECTION}: absent")
    else:
        require(helper is not None, f"{binary}: no embedded helper")
        require(helper == kind.helper.read_bytes(), f"{binary}: embedded helper differs from {kind.helper.name}")
        print(f"  {SEGMENT},{SECTION}: {kind.helper.name} sha256={hashlib.sha256(helper).hexdigest()}")
    return helper


def cdhash(app):
    """The code directory hash of the signed bundle, as `codesign` reports it."""
    display = subprocess.run(["/usr/bin/codesign", "--display", "--verbose=4", str(app)],
                             check=True, capture_output=True, text=True).stderr
    found = re.search(r"^CDHash=([0-9a-fA-F]{40})$", display, re.M)
    require(found, f"{app}: no code directory hash")
    return found.group(1).lower()


def prove(kind, root, shipping):
    """Inspects both builds and records what the runner binds before it spawns the fixture: the bundle's
    identifier, the code directory hash of its strict signature, and the digests of the executable,
    its Info.plist and the helper embedded in the executable."""
    app = root / kind.bundle
    binary = app / EXECUTABLE
    plist = app / "Contents/Info.plist"
    subprocess.run(["/usr/bin/codesign", "--verify", "--strict", "--verbose=2", str(app)], check=True)
    require(not (app / "Contents/Resources").exists() and not (app / "Contents/Resources").is_symlink(),
            f"{app}: a fixture bundle has no Resources; its helper is embedded in the executable")
    identifier = plistlib.loads(plist.read_bytes())["CFBundleIdentifier"]
    require(re.fullmatch(re.escape(kind.prefix) + r"[0-9A-F]{8}(-[0-9A-F]{4}){3}-[0-9A-F]{12}", identifier),
            f"{app}: unexpected bundle identifier {identifier}")
    inspect(shipping, None)
    helper = inspect(binary, kind)
    digests = {p.name: hashlib.sha256(p.read_bytes()).hexdigest() for p in (binary, plist)}
    digests[kind.helper.name] = hashlib.sha256(helper).hexdigest()
    record = {"bundleIdentifier": identifier, "cdhash": cdhash(app), "sha256": digests}
    with (root / kind.proof).open("x") as proof:
        json.dump(record, proof, indent=2, sort_keys=True)
        proof.write("\n")
    print(f"proof: {json.dumps(record, sort_keys=True)}")


STANDIN = """#include <stddef.h>
/* The tokens `inspect` looks for. */
const char tokens[] = TOKENS;
int main(void) { return tokens[0]; }
"""


def build(directory, name, tokens, frameworks=(), helper=None):
    """A stand-in executable carrying exactly `tokens`, linking `frameworks` and embedding the file
    `helper`. Never run."""
    source, binary = directory / f"{name}.c", directory / name
    source.write_text(STANDIN.replace("TOKENS", json.dumps(" ".join(tokens))))
    command = ["/usr/bin/cc", "-o", str(binary), str(source)]
    for framework in frameworks:
        command += ["-framework", framework]
    if helper is not None:
        for argument in ("-sectcreate", SEGMENT, SECTION, str(helper)):
            command += ["-Xlinker", argument]
    built = subprocess.run(command, capture_output=True, text=True)
    require(built.returncode == 0, f"{' '.join(command)}: {built.stderr.strip()}")
    return binary


def bundle(kind, root, binary):
    """A fixture bundle of `kind` with `binary` as its executable, ad-hoc signed."""
    app = root / kind.bundle
    (app / "Contents/MacOS").mkdir(parents=True)
    executable = app / EXECUTABLE
    shutil.copyfile(binary, executable)
    executable.chmod(0o755)
    info = {"CFBundleIdentifier": kind.prefix + str(uuid.uuid4()).upper(),
            "CFBundleExecutable": "SsyncMacApp", "CFBundleName": kind.bundle[:-len(".app")],
            "CFBundlePackageType": "APPL", "LSUIElement": True}
    (app / "Contents/Info.plist").write_bytes(plistlib.dumps(info))
    sign(app)
    return app


def sign(app):
    subprocess.run(["/usr/bin/codesign", "--force", "--sign", "-", str(app)], check=True, capture_output=True)


class ProofCases:
    """Negative and positive controls of `inspect` and `prove` for one fixture kind, on stand-ins.
    Mixed into a `unittest.TestCase` that sets `KIND`."""
    KIND = None

    @classmethod
    def setUpClass(cls):
        import tempfile
        cls.builds = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.builds.cleanup)
        cls.shared = Path(cls.builds.name)
        cls.other = RECOVERY if cls.KIND is QUEUE else QUEUE
        cls.isolated = build(cls.shared, "isolated", cls.KIND.wiring, helper=cls.KIND.helper)
        cls.shipping = build(cls.shared, "shipping", SHIPPING, FRAMEWORKS)

    def setUp(self):
        import tempfile
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.directory = Path(temp.name).resolve()

    def prepared(self, binary, name="prepared"):
        root = self.directory / name
        root.mkdir()
        return root, bundle(self.KIND, root, binary)

    def test_isolated_fixture_and_shipping_executable_pass(self):
        self.assertEqual(inspect(self.isolated, self.KIND), self.KIND.helper.read_bytes())
        self.assertIsNone(inspect(self.shipping, None))

    def test_fixture_wiring_does_not_excuse_a_shipping_framework(self):
        # A build with the fixture wiring that still links a framework only the shipping app imports:
        # every token is right, and it is refused for the linkage.
        for framework in FRAMEWORKS:
            binary = build(self.directory, framework.lower(), self.KIND.wiring, (framework,), self.KIND.helper)
            self.assertTrue(linked(libraries(binary), framework))
            with self.assertRaisesRegex(RuntimeError, rf"{framework}\.framework linkage present=True, expected=False"):
                inspect(binary, self.KIND)

    def test_fixture_wiring_does_not_excuse_a_shipping_or_foreign_name(self):
        # Host defaults, the login item, the Keychain, the path monitor, or the other fixture's wiring.
        for token in SHIPPING + self.other.wiring:
            with self.subTest(token=token):
                binary = build(self.directory, "named", self.KIND.wiring + (token,), helper=self.KIND.helper)
                with self.assertRaisesRegex(RuntimeError, re.escape(token) + " present=True, expected=False"):
                    inspect(binary, self.KIND)

    def test_the_other_fixture_is_not_this_fixture(self):
        binary = build(self.directory, "other", self.other.wiring, helper=self.other.helper)
        with self.assertRaisesRegex(RuntimeError, "expected="):
            inspect(binary, self.KIND)
        # Even with this kind's wiring, the other kind's helper is not the committed helper.
        binary = build(self.directory, "swapped", self.KIND.wiring, helper=self.other.helper)
        with self.assertRaisesRegex(RuntimeError, "embedded helper differs|present=True, expected=False"):
            inspect(binary, self.KIND)

    def test_fixture_must_embed_exactly_the_committed_helper(self):
        with self.assertRaisesRegex(RuntimeError, "no embedded helper"):
            inspect(build(self.directory, "bare", self.KIND.wiring), self.KIND)
        altered = self.directory / "altered.py"
        altered.write_bytes(self.KIND.helper.read_bytes() + b"\n")
        with self.assertRaisesRegex(RuntimeError, "embedded helper differs"):
            inspect(build(self.directory, "altered", self.KIND.wiring, helper=altered), self.KIND)

    def test_embedded_helper_reader_refuses_what_it_cannot_parse(self):
        image = self.isolated.read_bytes()
        self.assertEqual(embedded_helper(image), self.KIND.helper.read_bytes())
        self.assertIsNone(embedded_helper(self.shipping.read_bytes()))
        for broken in (b"", image[:31], b"\xca\xfe\xba\xbe" + image[4:], image[:20] + b"\xff\xff\xff\x7f" + image[24:],
                       image[:4096]):
            with self.subTest(length=len(broken)), self.assertRaises(RuntimeError):
                embedded_helper(broken)

    def test_shipping_executable_is_held_to_its_tokens_linkage_and_no_helper(self):
        # The shipping side is inspected as strictly: a token or a framework it lacks is noticed.
        for token in ("SMAppService", "standardUserDefaults"):
            without = build(self.directory, "without", tuple(t for t in SHIPPING if t != token), FRAMEWORKS)
            with self.assertRaisesRegex(RuntimeError, f"{token} present=False, expected=True"):
                inspect(without, None)
        without = build(self.directory, "no_security", SHIPPING, tuple(f for f in FRAMEWORKS if f != "Security"))
        with self.assertRaisesRegex(RuntimeError, r"Security\.framework linkage present=False, expected=True"):
            inspect(without, None)
        neutral = self.directory / "neutral.py"  # Names nothing `inspect` looks for.
        neutral.write_text("pass\n")
        helped = build(self.directory, "helped", SHIPPING, FRAMEWORKS, neutral)
        with self.assertRaisesRegex(RuntimeError, "shipping executable embeds a fixture helper"):
            inspect(helped, None)

    def test_proof_binds_the_identifier_the_code_directory_and_the_bytes(self):
        root, app = self.prepared(self.isolated)
        prove(self.KIND, root, self.shipping)
        record = json.loads((root / self.KIND.proof).read_text())
        self.assertEqual(set(record), {"bundleIdentifier", "cdhash", "sha256"})
        self.assertEqual(record["bundleIdentifier"],
                         plistlib.loads((app / "Contents/Info.plist").read_bytes())["CFBundleIdentifier"])
        self.assertRegex(record["cdhash"], r"^[0-9a-f]{40}$")
        self.assertEqual(record["cdhash"], cdhash(app))
        expected = {p.name: hashlib.sha256(p.read_bytes()).hexdigest()
                    for p in (app / EXECUTABLE, app / "Contents/Info.plist", self.KIND.helper)}
        self.assertEqual(record["sha256"], expected)

    def test_no_proof_is_written_for_a_fixture_that_links_a_shipping_framework(self):
        root, _ = self.prepared(build(self.directory, "wired", self.KIND.wiring, FRAMEWORKS, self.KIND.helper))
        with self.assertRaisesRegex(RuntimeError, "Network.framework linkage present=True"):
            prove(self.KIND, root, self.shipping)
        self.assertEqual([p.name for p in root.iterdir()], [self.KIND.bundle])

    def test_no_proof_is_written_for_a_bundle_with_a_helper_file(self):
        # A helper file beside the executable is not what the app runs; a bundle carrying one is refused.
        root, app = self.prepared(self.isolated)
        (app / "Contents/Resources").mkdir()
        shutil.copyfile(self.KIND.helper, app / "Contents/Resources" / self.KIND.helper.name)
        sign(app)
        with self.assertRaisesRegex(RuntimeError, "has no Resources"):
            prove(self.KIND, root, self.shipping)
        self.assertEqual([p.name for p in root.iterdir()], [self.KIND.bundle])

    def test_no_proof_is_written_for_the_other_fixtures_bundle_or_a_fixed_identifier(self):
        root = self.directory / "other"
        root.mkdir()
        app = bundle(self.other, root, self.isolated)
        app.rename(root / self.KIND.bundle)
        with self.assertRaisesRegex(RuntimeError, "unexpected bundle identifier"):
            prove(self.KIND, root, self.shipping)
        self.assertEqual([p.name for p in root.iterdir()], [self.KIND.bundle])

    def test_no_proof_is_written_for_a_bundle_altered_after_signing(self):
        root, app = self.prepared(self.isolated)
        with (app / EXECUTABLE).open("ab") as executable:
            executable.write(b"\0")
        with self.assertRaises(subprocess.CalledProcessError):
            prove(self.KIND, root, self.shipping)
        self.assertEqual([p.name for p in root.iterdir()], [self.KIND.bundle])

    def test_proof_is_never_overwritten(self):
        root, _ = self.prepared(self.isolated)
        prove(self.KIND, root, self.shipping)
        before = (root / self.KIND.proof).read_bytes()
        with self.assertRaises(FileExistsError):
            prove(self.KIND, root, self.shipping)
        self.assertEqual((root / self.KIND.proof).read_bytes(), before)
