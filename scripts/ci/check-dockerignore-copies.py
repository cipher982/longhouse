#!/usr/bin/env python3
"""Every build-context COPY source in docker/runtime.dockerfile survives .dockerignore,
and is a runtime input in .github/path-filters.yml.

.dockerignore here starts with `*` and re-includes what the image needs, so a new
COPY source that nobody allowlisted only fails when Release builds the image
(it did: config/speed-slos.toml). This reads both files and fails first.

Matching follows Docker's rules closely enough for this file: patterns apply in
order, the last match wins, `!` re-includes, `*` and `?` stay inside one path
segment, `**` crosses segments, and a pattern that matches a parent directory
matches everything under it.
"""

from __future__ import annotations

import re
import shlex
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "ops"))
import dogfood_sensitive_paths as paths  # noqa: E402
from release_plan import runtime_image_globs  # noqa: E402

DOCKERFILE = ROOT / "docker" / "runtime.dockerfile"
DOCKERIGNORE = ROOT / ".dockerignore"


def _pattern_regex(pattern: str) -> re.Pattern[str]:
    out = []
    i = 0
    while i < len(pattern):
        if pattern.startswith("**", i):
            out.append(".*")
            i += 2
            if i < len(pattern) and pattern[i] == "/":
                i += 1
        elif pattern[i] == "*":
            out.append("[^/]*")
            i += 1
        elif pattern[i] == "?":
            out.append("[^/]")
            i += 1
        else:
            out.append(re.escape(pattern[i]))
            i += 1
    return re.compile("".join(out))


def load_rules(text: str) -> list[tuple[bool, re.Pattern[str]]]:
    rules = []
    for raw in text.splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        negated = line.startswith("!")
        pattern = line[1:] if negated else line
        pattern = pattern.strip().strip("/")
        if pattern:
            rules.append((negated, _pattern_regex(pattern)))
    return rules


def is_included(path: str, rules: list[tuple[bool, re.Pattern[str]]]) -> bool:
    path = path.strip("/")
    parts = path.split("/")
    prefixes = ["/".join(parts[: n + 1]) for n in range(len(parts))]
    excluded = False
    for negated, regex in rules:
        if any(regex.fullmatch(prefix) for prefix in prefixes):
            excluded = not negated
    return not excluded


def copy_sources(text: str) -> list[str]:
    sources = []
    for line in text.replace("\\\n", " ").splitlines():
        stripped = line.strip()
        if not re.match(r"^(COPY|ADD)\s", stripped):
            continue
        args = shlex.split(stripped)[1:]
        if any(arg.startswith("--from") for arg in args):
            continue
        paths = [arg for arg in args if not arg.startswith("--")]
        sources.extend(paths[:-1])
    return sources


def is_runtime_input(source: str, globs: list[str]) -> bool:
    """True when a change to `source` (a file, or anything under a directory) counts as a runtime change."""
    path = source.strip("/")
    patterns = [paths.compile_glob(glob) for glob in globs]
    # A directory source is covered when a file inside it matches (`server/**` covers `server/`).
    return any(pattern.fullmatch(name) for name in (path, f"{path}/x") for pattern in patterns)


def main() -> int:
    rules = load_rules(DOCKERIGNORE.read_text(encoding="utf-8"))
    sources = copy_sources(DOCKERFILE.read_text(encoding="utf-8"))
    failed = False
    missing = [src for src in sources if not is_included(src, rules)]
    if missing:
        print("docker/runtime.dockerfile copies paths .dockerignore excludes from the build context:", file=sys.stderr)
        for src in missing:
            print(f"  {src}", file=sys.stderr)
        print("Add a `!<path>` line to .dockerignore for each.", file=sys.stderr)
        failed = True
    # Release deploys only when a commit range touches a `runtime_image` path
    # (scripts/ops/release_plan.py), so a COPY source outside that list ships
    # nothing when it alone changes (.cargo/config.toml was; 77c7ec089 fixed
    # transcript_census.py the same way).
    globs = runtime_image_globs()
    untracked = [src for src in sources if not is_runtime_input(src, globs)]
    if untracked:
        print("docker/runtime.dockerfile copies paths the runtime_image filter does not list:", file=sys.stderr)
        for src in untracked:
            print(f"  {src}", file=sys.stderr)
        print("Add each to `runtime_image` in .github/path-filters.yml, or a change to it never deploys.", file=sys.stderr)
        failed = True
    if failed:
        return 1
    print(f"dockerignore copies: OK ({len(sources)} COPY sources in the build context, all runtime inputs)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
