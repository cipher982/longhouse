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

missing_modules() is the cheap half of the compiler's proof: a `crate::<module>` path in a closure file that names
no module the root declares is a build the image will fail (2026-12-07, `crate::media_upload` reached from the
normalizer's closure broke Release's image build). It reads source only, so the ship precheck and CI run it in
milliseconds, before any image is built.

  normalizer_closure.py [REV]           print the closure for REV (default HEAD)
  normalizer_closure.py --check [REV]   exit 1 naming each crate path the normalizer root does not declare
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
    # Workspace member crates linked into longhouse-normalizer.
    files.update(
        f
        for f in tree
        if f.startswith("engine/crates/longhouse-core/")
        and (f.endswith(".rs") or f.endswith("/Cargo.toml"))
    )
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


_ROOT_ITEM = re.compile(
    r"^(?:pub(?:\([^)]*\))?\s+)?(?:(?:async|unsafe|const)\s+)*(?:fn|struct|enum|trait|type|const|static|mod|macro_rules!)\s+(\w+)",
    re.M,
)


def _crate_paths(text: str) -> set[tuple[str, ...]]:
    """The first two segments of every `crate::` path, including each branch of `use crate::{a, b::c}`."""
    out: set[tuple[str, ...]] = set()
    for m in re.finditer(r"\bcrate::", text):
        i = m.end()
        if text.startswith("{", i):
            depth, j, start, items = 1, i + 1, i + 1, []
            while j < len(text) and depth:
                if text[j] == "{":
                    depth += 1
                elif text[j] == "}":
                    depth -= 1
                    if depth == 0:
                        items.append(text[start:j])
                elif text[j] == "," and depth == 1:
                    items.append(text[start:j])
                    start = j + 1
                j += 1
            for item in items:
                segs = re.findall(r"\w+", item.split("{", 1)[0])
                if segs and segs[0] not in ("self", "super", "as"):
                    out.add(tuple(segs[:2]))
            continue
        segs = re.match(r"(\w+)(?:::(\w+))?", text[i:])
        if segs:
            out.add(tuple(x for x in segs.groups() if x))
    return out


def missing_modules(repo, rev: str = "HEAD") -> list[str]:
    """`file: crate::path` for each crate path in the closure that the normalizer root does not declare."""
    root = _strip_comments(_git(repo, "show", f"{rev}:{ROOT_FILE}"))
    known = set(_ROOT_ITEM.findall(root))
    known |= {alias for alias in re.findall(r"^\s*(?:pub\s+)?use\s[^;]*\bas\s+(\w+)\s*;", root, flags=re.M)}
    inline = {parent: set(re.findall(r"\bmod\s+(\w+)\s*;", inner)) for parent, inner in re.findall(r"^\s*(?:pub\s+)?mod\s+(\w+)\s*\{([^{}]*)\}", root, flags=re.M)}
    problems = []
    for f in sorted(closure(repo, rev)):
        if not f.endswith(".rs") or f == ROOT_FILE or not f.startswith(f"{SRC}/"):
            continue
        for path in sorted(_crate_paths(_strip_comments(_git(repo, "show", f"{rev}:{f}")))):
            head = path[0]
            if head not in known:
                problems.append(f"{f}: crate::{head}")
            elif head in inline and len(path) > 1 and path[1] not in inline[head]:
                problems.append(f"{f}: crate::{head}::{path[1]}")
    return list(dict.fromkeys(problems))


def main() -> int:
    args = sys.argv[1:]
    check = bool(args) and args[0] == "--check"
    if check:
        args = args[1:]
    rev = args[0] if args else "HEAD"
    repo = subprocess.run(["git", "rev-parse", "--show-toplevel"], capture_output=True, text=True).stdout.strip()
    try:
        if check:
            problems = missing_modules(repo, rev)
            for problem in problems:
                print(f"{problem}: not declared in {ROOT_FILE}; the runtime image build will fail", file=sys.stderr)
            return 1 if problems else 0
        files = closure(repo, rev)
    except Unresolvable as exc:
        print(f"unresolvable: {exc}", file=sys.stderr)
        return 1
    print("\n".join(sorted(files)))
    return 0


if __name__ == "__main__":
    sys.exit(main())
