import argparse
import hashlib
from pathlib import Path
import shutil
import textwrap


HERE = Path(__file__).resolve().parent
APP = HERE.parents[1] / "SsyncIOSApp" / "SsyncIOS"


def excerpt(name, first, last, digest):
    source = (APP / name).read_text()
    block = "".join(source.splitlines(keepends=True)[first - 1:last])
    if hashlib.sha256(block.encode()).hexdigest() != digest:
        raise SystemExit(f"Review changed source before running the mock: {name}:{first}-{last}")
    return textwrap.dedent(block)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("package", type=Path)
    output = parser.parse_args().package.resolve()
    cleanup = excerpt("AppContainer.swift", 292, 310,
                      "ef1427ee7806d7e9bd996db036c415f4452e37142b84a195806e070423673cb4")
    picker = excerpt("ImportSession.swift", 240, 252,
                     "07088d5504a63ad14ec95ba5d1cba7ee94068be9a985ab029e60be358545b7a1")
    if not cleanup.endswith("    guard seed else { return }\n") or not picker.endswith(
        "try await enqueue(files, parent: parent, lease: lease, in: container)\n"
    ):
        raise SystemExit("Unexpected extraction boundary")
    tests = output / "Tests" / "PhotoLogicTests"
    output.mkdir()
    tests.mkdir(parents=True)
    (output / "Package.swift").write_text("""// swift-tools-version: 6.0
import PackageDescription
let package = Package(name: "PhotoLogic", platforms: [.iOS(.v17)],
                      targets: [.testTarget(name: "PhotoLogicTests", swiftSettings: [.swiftLanguageMode(.v5)])])
""")
    shutil.copyfile(HERE / "PhotoLogicTests.swift", tests / "PhotoLogicTests.swift")
    (tests / "ExtractedLogic.swift").write_text(
        "import Foundation\n\nenum CleanupLogic {\n"
        + textwrap.indent(cleanup, "    ") + "    }\n}\n\n"
        + "func enqueuePicked(_ photos: [MockPickerItem], budget: MockBudget, "
          "enqueue: ([SelectedFile]) -> Void) async throws {\n    var files: [SelectedFile] = []\n"
        + textwrap.indent(picker.rsplit("\n", 2)[0], "    ") + "\n    enqueue(files)\n}\n"
    )
    print("Pinned source: AppContainer.swift:292-310 (cleanup, before seeding)")
    print("Pinned source: ImportSession.swift:240-251 (picker loop, enqueue replaced by test sink)")


if __name__ == "__main__":
    main()
