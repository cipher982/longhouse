#!/usr/bin/env python3
from __future__ import annotations

import argparse
import collections
import zipfile
from pathlib import Path

FORBIDDEN_PREFIXES = (
    "control_plane/",
    "control-plane/",
    "longhouse_shared/",
    # The provider factory's test machinery — the universal agent harness,
    # per-provider adapters, release canaries, qualification profiles. Repo
    # and CI only; no Longhouse user ever runs it, and the hosted Runtime Host
    # builds from server/ source rather than this wheel. Excluded in
    # pyproject; asserted here so a new zerg/qa module that a shipped module
    # happens to import cannot quietly put ~940 KB of it back on PyPI.
    "zerg/qa/",
)

# Files a shipped module must be able to import at runtime.
REQUIRED_MEMBERS = (
    # The live shape canary reads these; without them it reports "unavailable".
    "zerg/_config/transcript_census.py",
    "zerg/_config/transcript_shapes/claude.json",
)


# PyPI page facts a fresh visitor reads (METADATA headers and body).
REQUIRED_METADATA_HEADERS = ("License-Expression", "Project-URL", "Classifier")
REQUIRED_LICENSE_FILES = ("LICENSE", "NOTICE")
STALE_DESCRIPTION_MARKERS = ("# Longhouse Backend", "FastAPI backend and CLI package")


def _metadata_problems(names: list[str], read) -> list[str]:
    metadata_names = [name for name in names if name.endswith(".dist-info/METADATA")]
    if len(metadata_names) != 1:
        return [f"expected one .dist-info/METADATA, found {len(metadata_names)}"]
    text = read(metadata_names[0]).decode("utf-8")
    header, _, body = text.partition("\n\n")
    keys = {line.split(":", 1)[0] for line in header.splitlines() if ":" in line and not line.startswith(" ")}
    problems = [f"METADATA has no {key} header" for key in REQUIRED_METADATA_HEADERS if key not in keys]
    license_lines = {line.split(":", 1)[1].strip() for line in header.splitlines() if line.startswith("License-File:")}
    dist_info = metadata_names[0].rsplit("/", 1)[0]
    for license_file in REQUIRED_LICENSE_FILES:
        if license_file not in license_lines:
            problems.append(f"METADATA lists no License-File: {license_file}")
        if f"{dist_info}/licenses/{license_file}" not in names:
            problems.append(f"wheel lacks {dist_info}/licenses/{license_file}")
    if not body.lstrip().startswith("# Longhouse"):
        problems.append("long description is not the repository README")
    problems += [f"long description still says {marker!r}" for marker in STALE_DESCRIPTION_MARKERS if marker in body]
    if "](web/" in body or "](ARCHITECTURE.md" in body:
        problems.append("long description keeps relative links, which break on PyPI")
    return problems


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Validate built Longhouse wheel archives.")
    parser.add_argument("wheel", type=Path, nargs="+", help="Wheel archive(s) to validate")
    return parser.parse_args()


def validate_wheel(path: Path) -> None:
    if not path.exists():
        raise SystemExit(f"wheel not found: {path}")

    with zipfile.ZipFile(path) as archive:
        names = archive.namelist()
        counts = collections.Counter(names)
        metadata_problems = _metadata_problems(names, archive.read)

    duplicates = sorted(name for name, count in counts.items() if count > 1)
    if duplicates:
        joined = "\n".join(f"  - {name}" for name in duplicates)
        raise SystemExit(f"{path} contains duplicate ZIP entries:\n{joined}")

    forbidden = sorted(name for name in names if name.startswith(FORBIDDEN_PREFIXES))
    if forbidden:
        joined = "\n".join(f"  - {name}" for name in forbidden)
        raise SystemExit(f"{path} contains hosted/control-plane-only files:\n{joined}")

    if metadata_problems:
        joined = "\n".join(f"  - {problem}" for problem in metadata_problems)
        raise SystemExit(f"{path} has PyPI metadata problems:\n{joined}")

    present = set(names)
    missing = sorted(member for member in REQUIRED_MEMBERS if member not in present)
    if missing:
        joined = "\n".join(f"  - {name}" for name in missing)
        raise SystemExit(f"{path} is missing files a shipped module imports at runtime:\n{joined}")


def main() -> int:
    args = parse_args()
    for wheel in args.wheel:
        validate_wheel(wheel)
        print(f"OK {wheel}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
