#!/usr/bin/env python3
"""Check the locked format runtime graph, independent of workspace/dev feature unification."""
import json
import subprocess
import sys
from pathlib import Path


def cargo(*args):
    return subprocess.check_output(
        ["cargo", *args, "--locked"], cwd=Path(__file__).resolve().parent, text=True
    )


# Metadata tells us which versions *offer* zeroize. Its resolved features can
# include those enabled only by other workspace packages, so use tree for those.
available = {
    (p["name"], "v" + p["version"])
    for p in json.loads(cargo("metadata", "--format-version", "1"))["packages"]
    if "zeroize" in p["features"]
}
host = subprocess.check_output(["rustc", "--print", "host-tuple"], text=True).strip()
missing = set()
for target in (host, "aarch64-linux-android", "x86_64-linux-android"):
    # --target all would unify feature edges that can never coexist in a build.
    tree = cargo("tree", "-p", "ssync-format", "-e", "normal", "--target", target,
                 "--prefix", "none", "-f", "{p}\t{f}")
    for line in tree.splitlines():
        package, features = line.removesuffix(" (*)").split("\t")
        name, version = package.split()[:2]
        if (name, version) in available and "zeroize" not in features.split(","):
            missing.add(f"{target}: {package}")
if missing:
    sys.exit("missing zeroize: " + ", ".join(sorted(missing)))
print("all ssync-format runtime dependencies offering zeroize enable it")
