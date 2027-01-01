#!/usr/bin/env python3
"""Write one release version into every manifest that carries Longhouse's own version.

The engine's Cargo.toml is not one of them: it stays at 0.0.0, and the engine reads its version from the build
identity (engine/build.rs). Cargo hashes a package's version into its crates, so a bump there threw away the
compiler's incremental state and recompiled the whole engine after every release.

The release tag is the version's authority. Main's manifests are not bumped before a release
(that bump commit had to pass CI again and raced every other push to main), so a release build
stamps the tag's version into its own checkout right before it builds:

    python3 scripts/build/stamp_release_version.py v0.1.90

`local-runtime-release.yml` runs it after `generate_build_identity.py`, so the
identity stays clean (the stamped files are the build's, not the commit's). After a release has
shipped, the Cut Release workflow runs it on a fresh main and pushes the result as
"Record released version X", so development builds, the hosted runtime and the iOS app report
the latest released version, as they did when the bump came first.

`--check VERSION` exits 1 unless every manifest already declares VERSION.
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
VERSION_RE = re.compile(r"^\d+\.\d+\.\d+([-+][0-9A-Za-z.-]+)?$")

# file -> the project's own version field (first match only; dependency pins never match).
OWN_VERSION = {
    "server/pyproject.toml": re.compile(r'(?m)^(version = ")([^"\n]*)(")'),
    "server/uv.lock": re.compile(r'(?m)^(name = "longhouse"\nversion = ")([^"\n]*)(")'),
    "ios/XcodeHarness/Configs/Version.xcconfig": re.compile(r"(?m)^(MARKETING_VERSION = )(\S+)()"),
}


def normalize(version: str) -> str:
    bare = version.strip()
    bare = bare[1:] if bare.startswith("v") else bare
    if not VERSION_RE.match(bare):
        raise ValueError(f"not a release version: {version!r} (expected vX.Y.Z)")
    return bare


def current_versions(root: Path) -> dict[str, str]:
    out = {}
    for name, pattern in OWN_VERSION.items():
        match = pattern.search((root / name).read_text(encoding="utf-8"))
        if match is None:
            raise RuntimeError(f"{name} has no version field this script recognizes")
        out[name] = match.group(2)
    return out


def stamp(root: Path, version: str) -> list[str]:
    """Write `version` into every manifest; return the files that changed."""
    version = normalize(version)
    current_versions(root)  # every file must parse before any is written
    changed = []
    for name, pattern in OWN_VERSION.items():
        path = root / name
        text = path.read_text(encoding="utf-8")
        new = pattern.sub(lambda m: m.group(1) + version + m.group(3), text, count=1)
        if new != text:
            path.write_text(new, encoding="utf-8")
            changed.append(name)
    return changed


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("version", help="vX.Y.Z or X.Y.Z")
    parser.add_argument("--root", type=Path, default=REPO_ROOT)
    parser.add_argument("--check", action="store_true", help="only check that every manifest declares VERSION")
    args = parser.parse_args(argv)
    try:
        version = normalize(args.version)
        if args.check:
            wrong = {name: v for name, v in current_versions(args.root).items() if v != version}
            for name, found in wrong.items():
                print(f"{name}: {found} (expected {version})", file=sys.stderr)
            return 1 if wrong else 0
        for name in stamp(args.root, version):
            print(f"{name} -> {version}")
    except (ValueError, RuntimeError, OSError) as error:
        print(f"stamp_release_version: {error}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
