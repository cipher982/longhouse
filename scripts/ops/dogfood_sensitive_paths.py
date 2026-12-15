#!/usr/bin/env python3
"""Classify the dogfood range for the Release workflow.

A matching path means the range is qualified by Hosted Live QA before dogfood is deployed.
Used by release_plan.py, and (`live-preview`) to find the commit
whose `longhouse/terminal-truth` status the dogfood deploy requires.
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
import tomllib
from pathlib import Path

POLICY = Path(__file__).with_name("dogfood-sensitive-paths.toml")
# Pushed by Cut Release with the workflow's token, which starts no workflow, so Terminal Truth never runs on one;
# they change only version strings (cut_release.py RECORD_SUBJECT).
RECORD_SUBJECT = "Record released version "


def git(repo: str | Path, *args: str, check: bool = True) -> str:
    proc = subprocess.run(["git", "-C", str(repo), *args], capture_output=True, text=True, errors="replace")
    if check and proc.returncode:
        raise RuntimeError(f"git {' '.join(args[:3])} failed: {proc.stderr.strip()[:300]}")
    return proc.stdout


def resolve(repo: str | Path, rev: str) -> str:
    resolved = git(repo, "rev-parse", "--verify", "--quiet", f"{rev}^{{commit}}", check=False).strip()
    if not resolved:
        raise ValueError(f"{rev} is not a commit in this checkout")
    return resolved


def compile_glob(pattern: str) -> re.Pattern[str]:
    """Match the repo-relative glob subset used by the previous sensitive-path policy."""
    out, i = ["^"], 0
    while i < len(pattern):
        if pattern.startswith("**/", i):
            out.append("(?:.*/)?")
            i += 3
        elif pattern.startswith("**", i):
            out.append(".*")
            i += 2
        elif pattern[i] == "*":
            out.append("[^/]*")
            i += 1
        elif pattern[i] == "?":
            out.append("[^/]")
            i += 1
        else:
            out.append(re.escape(pattern[i]))
            i += 1
    out.append("$")
    return re.compile("".join(out))


def _string_list(data: dict, key: str, policy: str | Path) -> list[str]:
    value = data.get(key)
    if not isinstance(value, list) or not value or not all(isinstance(path, str) and path for path in value):
        raise ValueError(f"{policy} must contain a non-empty {key} list")
    return value


def load_live_preview_paths(policy: str | Path = POLICY) -> list[str]:
    """The live-preview paths: the commits whose terminal-truth status a promotion needs. Not lane-sensitive."""
    return _string_list(tomllib.loads(Path(policy).read_text(encoding="utf-8")), "live_preview_paths", policy)


def load_patterns(policy: str | Path = POLICY) -> tuple[list[str], list[re.Pattern[str]]]:
    """Every sensitive path: those that need the canary-qualified lane."""
    data = tomllib.loads(Path(policy).read_text(encoding="utf-8"))
    paths = _string_list(data, "paths", policy)
    return paths, [compile_glob(path) for path in paths]


def changed_paths(repo: str | Path, base: str, head: str) -> list[str]:
    """Paths changed by any commit in base..head, including merge-only resolutions.

    Inspecting each commit rather than the final tree diff keeps a sensitive edit
    out of the fast lane even if a later commit reverts it before the target SHA.
    """
    base_sha, head_sha = resolve(repo, base), resolve(repo, head)
    ancestry = subprocess.run(["git", "-C", str(repo), "merge-base", "--is-ancestor", base_sha, head_sha],
                              capture_output=True)
    if ancestry.returncode == 1:
        raise ValueError(f"{base_sha[:12]} is not an ancestor of {head_sha[:12]}")
    if ancestry.returncode:
        raise RuntimeError(f"git merge-base failed: {ancestry.stderr.decode(errors='replace').strip()[:300]}")

    out = git(repo, "log", "--diff-merges=off", "--reverse", "--no-renames", "--name-only",
              "--format=%x01%H%x02%P", f"{base_sha}..{head_sha}")
    paths: set[str] = set()
    for chunk in out.split("\x01")[1:]:
        if not chunk:
            continue
        header, _, names = chunk.partition("\n")
        sha, parents = header.split("\x02", 1)
        if len(parents.split()) > 1:
            if len(parents.split()) > 2:
                raise ValueError(f"{sha[:12]} is an octopus merge; its own changes cannot be measured")
            merge_names = git(repo, "show", "--remerge-diff", "--no-renames", "--name-only", "--format=", sha)
            paths.update(name for name in merge_names.splitlines() if name)
        else:
            paths.update(name for name in names.splitlines() if name)
    return sorted(paths)


def matching_sensitive_paths(repo: str | Path, base: str, head: str,
                             policy: str | Path = POLICY) -> list[str]:
    _, patterns = load_patterns(policy)
    return [path for path in changed_paths(repo, base, head)
            if any(pattern.fullmatch(path) for pattern in patterns)]


def newest_live_preview_commit(repo: str | Path, base: str, head: str, policy: str | Path = POLICY) -> str | None:
    """The newest commit in base..head that changes a live-preview path, or None.

    A passing terminal-truth run on that commit tested the tree that contains every earlier live-preview change
    in the range, so it is the one commit whose status the promotion needs. Merge commits count by their own
    changes (``--remerge-diff``), as in changed_paths. "Record released version" commits never count: no verdict
    can exist for one, and they change no live-preview behavior.
    """
    base_sha, head_sha = resolve(repo, base), resolve(repo, head)
    patterns = [compile_glob(path) for path in load_live_preview_paths(policy)]
    out = git(repo, "log", "--diff-merges=off", "--no-renames", "--name-only", "--format=%x01%H%x02%P%x02%s",
              f"{base_sha}..{head_sha}")
    for chunk in out.split("\x01")[1:]:  # newest first
        header, _, names = chunk.partition("\n")
        sha, parents, subject = header.split("\x02", 2)
        if subject.startswith(RECORD_SUBJECT):
            continue
        if len(parents.split()) > 1:
            if len(parents.split()) > 2:
                raise ValueError(f"{sha[:12]} is an octopus merge; its own changes cannot be measured")
            names = git(repo, "show", "--remerge-diff", "--no-renames", "--name-only", "--format=", sha)
        if any(pattern.fullmatch(name) for name in names.splitlines() for pattern in patterns):
            return sha
    return None


# A one-shot catalog pass is gated on a `*_GENERATION` marker in catalog_meta; adding or changing one rewrites
# data at startup even when no schema path changed (catalogd stores these in catalog_meta).
GENERATION_MARKER = r"[A-Z0-9_]+_GENERATION\b"
GENERATION_SCOPE = "runtime-host/crates/longhouse-catalogd/"
CORE_LIB = "runtime-host/crates/longhouse-catalog-core/src/lib.rs"
READER = GENERATION_SCOPE + "src/dispatch_writer.rs"


def _only_module_exports(repo: str | Path, span: str) -> bool:
    # Inspect every patch. A version bump followed by a revert must still gate.
    patch = git(repo, "log", "--full-history", "--diff-merges=first-parent", "-p", "--no-renames",
                "--format=", "--unified=0", span, "--", CORE_LIB)
    edits = [line for line in patch.splitlines() if line.startswith(("+", "-"))
             and not line.startswith(("+++ ", "--- "))]
    return bool(edits) and all(re.fullmatch(r"[+-]pub mod [a-zA-Z_0-9]+;", line) for line in edits)


def load_schema_patterns(policy: str | Path = POLICY) -> list[re.Pattern[str]]:
    return [compile_glob(path) for path in _string_list(tomllib.loads(Path(policy).read_text(encoding="utf-8")),
                                                        "schema_paths", policy)]


def schema_changes(repo: str | Path, base: str, head: str, policy: str | Path = POLICY) -> list[str]:
    """Why base..head changes what dogfood's database holds: the schema paths it touches, and the catalogd files
    whose added or removed lines name a `*_GENERATION` marker. Empty: the range is not schema-affecting."""
    patterns = load_schema_patterns(policy)
    found = [path for path in changed_paths(repo, base, head) if any(p.fullmatch(path) for p in patterns)]
    base_sha, head_sha = resolve(repo, base), resolve(repo, head)
    span = f"{base_sha}..{head_sha}"
    if CORE_LIB in found and _only_module_exports(repo, span):
        found.remove(CORE_LIB)
    diff = git(repo, "log", "--full-history", "--diff-merges=first-parent", "-p", "--format=",
               "--no-renames", "--unified=0", span, "--", GENERATION_SCOPE)
    current = ""
    marker = re.compile(GENERATION_MARKER)
    for line in diff.splitlines():
        if line.startswith("diff --git a/"):
            current = line.removeprefix("diff --git a/").partition(" b/")[0]
        elif current and line[:1] in "+-" and not line.startswith(("+++ ", "--- ")):
            if marker.search(line):
                label = f"{current} (*_GENERATION marker)"
            elif current == READER and re.search(r"reader_schema_version|CATALOG_SCHEMA_VERSION", line):
                label = f"{current} (reader bounds)"
            else:
                continue
            if label not in found:
                found.append(label)
    return found


# How long a schema deploy stops dogfood: david010's last ten schema deploys (2026-12-04 to 12-09, control-plane
# deployment phases, drain start to reopen end) closed writes 60, 67, 70, 72, 72, 74, 74, 151, 167, 585 and 773 s.
# The recovery point and migration scale with the tenant's data; a warm (non-schema) deploy closes them for 3-10 s.
SCHEMA_PAUSE_TYPICAL_S = 75
SCHEMA_PAUSE_RANGE = "60-170 s, twice 10-13 min"


def schema_pause_note(dogfood: str = "david010") -> str:
    """One sentence an agent can repeat to David before a schema range deploys."""
    return (f"A schema deploy stops {dogfood} and pauses writes for about {SCHEMA_PAUSE_TYPICAL_S} s "
            f"(recent ones: {SCHEMA_PAUSE_RANGE}).")


def has_sensitive_paths(repo: str | Path, base: str, head: str,
                        policy: str | Path = POLICY) -> bool:
    return bool(matching_sensitive_paths(repo, base, head, policy))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--repo", default=".", help="repository (default: cwd)")
    sub = parser.add_subparsers(dest="command", required=True)
    check = sub.add_parser("check", help="check whether base..head touches a sensitive path")
    check.add_argument("--base", required=True)
    check.add_argument("--head", required=True)
    schema = sub.add_parser("schema", help="warn (never fail) when base..head changes what dogfood's database holds")
    schema.add_argument("--base", required=True)
    schema.add_argument("--head", required=True)
    preview = sub.add_parser("live-preview", help="print the newest commit in base..head that touches a live-preview path (nothing if none)")
    preview.add_argument("--base", required=True)
    preview.add_argument("--head", required=True)
    args = parser.parse_args(argv)
    if args.command == "schema":
        try:
            found = schema_changes(args.repo, args.base, args.head)
        except (OSError, ValueError, RuntimeError, tomllib.TOMLDecodeError) as exc:
            print(f"dogfood-sensitive-paths: could not tell whether this changes the schema: {exc}", file=sys.stderr)
            return 0
        if found:
            print("", file=sys.stderr)
            print("SCHEMA CHANGE: this push changes what dogfood's database holds:", file=sys.stderr)
            for path in found:
                print(f"  {path}", file=sys.stderr)
            print(f"{schema_pause_note()} Release holds it for green CI and the canary and deploys it in the quiet "
                  "window (02:00-06:00 America/Chicago) unless David asks for schema_now. Tell David before it "
                  "deploys.", file=sys.stderr)
            print("", file=sys.stderr)
        return 0
    if args.command == "live-preview":
        try:
            commit = newest_live_preview_commit(args.repo, args.base, args.head)
        except (OSError, ValueError, RuntimeError, tomllib.TOMLDecodeError) as exc:
            print(f"dogfood-sensitive-paths: could not decide: {type(exc).__name__}: {exc}", file=sys.stderr)
            return 2
        if commit:
            print(commit)
        return 0
    try:
        matches = matching_sensitive_paths(args.repo, args.base, args.head)
    except (OSError, ValueError, RuntimeError, tomllib.TOMLDecodeError) as exc:
        print(f"dogfood-sensitive-paths: could not decide: {type(exc).__name__}: {exc}", file=sys.stderr)
        return 2
    if matches:
        print("dogfood-sensitive-paths: sensitive paths require the canary-qualified path:", file=sys.stderr)
        for path in matches:
            print(f"  {path}", file=sys.stderr)
        return 1
    print("dogfood-sensitive-paths: range contains no sensitive paths.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
