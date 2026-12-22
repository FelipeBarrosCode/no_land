"""Generate the runtime-only soname allowlist from Ubuntu's Noble amd64 index.

Usage: python3 scripts/runtime/generate-prerequisites.py Contents-amd64.gz
Index: https://archive.ubuntu.com/ubuntu/dists/noble/Contents-amd64.gz
Verify new pins against the Ubuntu archive keyring and signed Noble InRelease.
"""
import gzip
import hashlib
import json
from pathlib import Path
import re
import sys

PIN = "c8718dbbacd1ab72675513cf0674ff9921fcf781d9f49c4c0eaf68a49c18adc1"
ROOT = Path(__file__).resolve().parents[2] / "runtime-images/ubuntu24"
index = Path(sys.argv[1])
if hashlib.sha256(index.read_bytes()).hexdigest() != PIN:
    raise SystemExit("Unexpected Ubuntu Contents index")

# Only regular, versioned runtime libraries with one unambiguous provider.
# Exclude drivers, toolchains, development packages and private plugin paths.
libraries = {}
pattern = re.compile(
    rb"(?:usr/)?lib/(?:x86_64-linux-gnu/)?(lib[\w+.-]+\.so\.[\w+.-]+)"
    rb"\s+(?:universe/)?libs/(lib[a-z0-9+.-]+)\s*"
)
with gzip.open(index) as contents:
    for line in contents:
        match = pattern.fullmatch(line)
        if not match:
            continue
        name, package = (part.decode("ascii") for part in match.groups())
        if ("nvidia" in package or package.endswith(("-dev", "-dbg", "-doc"))
                or "-cross" in package or "linux-modules" in package):
            continue
        libraries.setdefault(name, set()).add(package)

resolved = {name: next(iter(packages)) for name, packages in libraries.items() if len(packages) == 1}
resolved.update(json.loads((ROOT / "prerequisite-overrides.json").read_text())["libraries"])
catalog = {"schema": 1, "libraries": dict(sorted(resolved.items()))}
(ROOT / "prerequisites.json").write_text(json.dumps(catalog, indent=2) + "\n")
print(f"Indexed {len(resolved)} library names")
