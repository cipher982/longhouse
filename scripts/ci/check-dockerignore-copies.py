#!/usr/bin/env python3
"""Every build-context COPY source in docker/runtime.dockerfile survives .dockerignore.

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


def main() -> int:
    rules = load_rules(DOCKERIGNORE.read_text(encoding="utf-8"))
    sources = copy_sources(DOCKERFILE.read_text(encoding="utf-8"))
    missing = [src for src in sources if not is_included(src, rules)]
    if missing:
        print("docker/runtime.dockerfile copies paths .dockerignore excludes from the build context:", file=sys.stderr)
        for src in missing:
            print(f"  {src}", file=sys.stderr)
        print("Add a `!<path>` line to .dockerignore for each.", file=sys.stderr)
        return 1
    print(f"dockerignore copies: OK ({len(sources)} COPY sources in the build context)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
