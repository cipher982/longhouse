#!/usr/bin/env python3
"""Which engine source files can change what the hosted image's `longhouse-normalizer` does.

The hosted runtime image runs one engine binary, `longhouse-normalizer` (engine/src/normalizer.rs), as the
server's normalize-worker child. That root declares only the engine modules the render path reaches, and the
compiler proves the list is sufficient: a module the normalizer needs but the list lacks fails the build, so
a file outside the list cannot change the binary's behaviour. A Machine Agent change (daemon, CLI commands,
launchers, watcher) must not restart the hosted server; a change to anything in the list must.

closure() returns that list as repo paths (an inline `mod state { pub mod file_identity; }` contributes just the files it names): normalizer.rs, the files of each module it declares, files those
modules name by #[path] or include!/include_str!, and the build inputs (Cargo.toml, Cargo.lock, build.rs).
Anything it cannot follow (an include with a computed path, a module file it cannot read) raises Unresolvable
and the caller restarts. Unsure means restart.

  normalizer_closure.py [REV]     print the closure for REV (default HEAD)
"""

from __future__ import annotations

import re
import subprocess
import sys
from pathlib import PurePosixPath

SRC = "engine/src"
ROOT_FILE = f"{SRC}/normalizer.rs"
# Always inputs: the manifests that pick dependency versions and features, and the build script.
ALWAYS = ["engine/Cargo.toml", "engine/Cargo.lock", "engine/build.rs"]


class Unresolvable(Exception):
    pass


def _git(repo, *args: str) -> str:
    proc = subprocess.run(["git", "-C", str(repo), *args], capture_output=True, text=True)
    if proc.returncode != 0:
        raise Unresolvable(f"git {' '.join(args)}: {proc.stderr.strip()[:200]}")
    return proc.stdout


def _tree(repo, rev: str) -> set[str]:
    return set(_git(repo, "ls-tree", "-r", "--name-only", rev, "--", "engine/").splitlines())


def _skip_literal(text: str, i: int) -> int:
    """Index after the string, raw string, char literal or comment starting at text[i], or i if none starts there."""
    if text.startswith("//", i):
        j = text.find("\n", i)
        return len(text) if j < 0 else j
    if text.startswith("/*", i):
        depth, j = 1, i + 2
        while j < len(text) and depth:
            if text.startswith("/*", j):
                depth, j = depth + 1, j + 2
            elif text.startswith("*/", j):
                depth, j = depth - 1, j + 2
            else:
                j += 1
        return j
    m = re.compile(r'b?r(#*)"').match(text, i)
    if m:
        end = text.find('"' + m.group(1), m.end())
        return len(text) if end < 0 else end + 1 + len(m.group(1))
    if text.startswith('"', i) or text.startswith('b"', i):
        j = i + (2 if text[i] == "b" else 1)
        while j < len(text) and text[j] != '"':
            j += 2 if text[j] == "\\" else 1
        return j + 1
    m = re.compile(r"b?'(?:\\.[^']*|[^\\'])'").match(text, i)  # a char literal, not a lifetime
    if m:
        return m.end()
    return i


def _strip_comments(text: str, drop_tests: bool = True) -> str:
    """Source with comments blanked and `#[cfg(test)]` items removed (test code is not in the binary)."""
    out, i = [], 0
    while i < len(text):
        j = _skip_literal(text, i)
        if j != i:
            out.append(" " if text.startswith(("//", "/*"), i) else text[i:j])
            i = j
            continue
        m = re.compile(r"#\[cfg\(test\)\]\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?(?:mod\s+\w+\s*|fn\s+\w+[^{;]*|use\s[^;]*;|impl[^{;]*|const\s[^;]*;|static\s[^;]*;)").match(text, i) if drop_tests and text.startswith("#[cfg(test)]", i) else None
        if m:
            k = m.end()
            if text[k - 1] == ";":
                i = k
                continue
            while k < len(text) and text[k] != "{":
                k += 1
            depth = 0
            while k < len(text):
                if text[k] == "{":
                    depth += 1
                elif text[k] == "}":
                    depth -= 1
                    if depth == 0:
                        k += 1
                        break
                else:
                    n = _skip_literal(text, k)
                    if n != k:
                        k = n
                        continue
                k += 1
            i = k
            continue
        out.append(text[i])
        i += 1
    return "".join(out)


def _includes(path: str, text: str) -> set[str]:
    out: set[str] = set()
    for m in re.finditer(r"\binclude(?:_str|_bytes)?!\s*\(\s*(\"[^\"]*\")?", text):
        if m.group(1) is None:
            raise Unresolvable(f"{path}: include with a computed path")
        parts = list(PurePosixPath(path).parent.parts)
        for seg in m.group(1)[1:-1].split("/"):
            if seg == "..":
                parts.pop()
            elif seg not in ("", "."):
                parts.append(seg)
        out.add("/".join(parts))
    return out


def closure(repo, rev: str = "HEAD") -> set[str]:
    """Every path whose change can change the normalizer, at `rev`."""
    tree = _tree(repo, rev)
    if ROOT_FILE not in tree:
        raise Unresolvable(f"{ROOT_FILE} not found at {rev}")
    root = _strip_comments(_git(repo, "show", f"{rev}:{ROOT_FILE}"))
    declared = re.findall(r"^(?:pub\s+)?mod\s+(\w+)\s*;", root, flags=re.M)
    if not declared or re.search(r"#\[path", root):
        raise Unresolvable("normalizer.rs declares no modules, or uses #[path]")
    files: set[str] = {ROOT_FILE, *(f for f in ALWAYS if f in tree)}
    for name in declared:
        own = [f for f in tree if f == f"{SRC}/{name}.rs" or (f.startswith(f"{SRC}/{name}/") and f.endswith(".rs"))]
        if not own:
            raise Unresolvable(f"module {name} has no file")
        files.update(own)
    # `mod state { pub mod file_identity; }`: an inline parent that names only some of its directory's files.
    for parent, inner in re.findall(r"^\s*(?:pub\s+)?mod\s+(\w+)\s*\{([^{}]*)\}", root, flags=re.M):
        for name in re.findall(r"\bmod\s+(\w+)\s*;", inner):
            base = f"{SRC}/{parent}/{name}"
            own = [f for f in tree if f == f"{base}.rs" or (f.startswith(f"{base}/") and f.endswith(".rs"))]
            if not own:
                raise Unresolvable(f"module {parent}::{name} has no file")
            files.update(own)
    for f in list(files):
        if not f.endswith(".rs"):
            continue
        text = _strip_comments(_git(repo, "show", f"{rev}:{f}"))
        if re.search(r"#\[macro_export\]|#\[macro_use\]", text):
            raise Unresolvable(f"{f}: exported macro")
        paths = re.findall(r"#\[path\s*=\s*\"([^\"/]+)\"\]", text)
        if len(paths) != len(re.findall(r"#\[path\b", text)):
            raise Unresolvable(f"{f}: #[path] it cannot follow")
        for sibling in paths:
            target = str(PurePosixPath(f).parent / sibling)
            if target not in tree:
                raise Unresolvable(f"{f}: #[path] to missing {target}")
            files.add(target)
        files |= _includes(f, text)
    return files


def main() -> int:
    rev = sys.argv[1] if len(sys.argv) > 1 else "HEAD"
    repo = subprocess.run(["git", "rev-parse", "--show-toplevel"], capture_output=True, text=True).stdout.strip()
    try:
        files = closure(repo, rev)
    except Unresolvable as exc:
        print(f"unresolvable: {exc}", file=sys.stderr)
        return 1
    print("\n".join(sorted(files)))
    return 0


if __name__ == "__main__":
    sys.exit(main())
