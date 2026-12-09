#!/usr/bin/env python3
"""Shrink-only ratchet for the basedpyright baseline file.

`make validate-python-types` proves `basedpyright --baselinemode=discard` passes
against `server/.basedpyright/baseline.json`, inside an isolated container with no
git history. Without a baseline-size ratchet, someone could regenerate the baseline
with `--writebaseline` to silence newly introduced type errors.

This script validates `server/.basedpyright/baseline.json` and, when `--base REV`
is passed, fails if the total diagnostic count exceeds `REV`.

Usage:
  check_pyright_baseline.py [check] [--root DIR] [--rev REV] [--base REV]
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from pathlib import Path
from typing import Mapping

REPO_ROOT = Path(__file__).resolve().parents[2]
BASELINE_PATH = "server/.basedpyright/baseline.json"
MAX_FILE_DELTAS = 10


def parse_baseline(text: str, label: str = BASELINE_PATH) -> dict[str, int]:
    """Parse a basedpyright baseline JSON document into `{file_path: diagnostic_count}`."""
    try:
        data = json.loads(text)
    except json.JSONDecodeError as exc:
        raise ValueError(f"{label}: invalid JSON: {exc}") from exc

    if not isinstance(data, dict):
        raise ValueError(f"{label}: expected top-level JSON object")

    files = data.get("files")
    if not isinstance(files, dict):
        raise ValueError(f"{label}: expected `files` object")

    counts: dict[str, int] = {}
    for file_path, diagnostics in files.items():
        if not isinstance(file_path, str):
            raise ValueError(f"{label}: `files` keys must be strings")
        if not isinstance(diagnostics, list) or not all(isinstance(item, dict) for item in diagnostics):
            raise ValueError(f"{label}: `files[{file_path!r}]` must be a list of diagnostic objects")
        counts[file_path] = len(diagnostics)
    return counts


def total_diagnostics(counts: Mapping[str, int]) -> int:
    return sum(counts.values())


def evaluate_baseline(
    current: Mapping[str, int],
    base: Mapping[str, int] | None = None,
    base_label: str = "base",
) -> list[str]:
    if base is None:
        return []

    cur_total = total_diagnostics(current)
    base_total = total_diagnostics(base)
    if cur_total <= base_total:
        return []

    delta = cur_total - base_total
    increased = sorted(
        (
            (current.get(path, 0) - base.get(path, 0), path, base.get(path, 0), current.get(path, 0))
            for path in set(current) | set(base)
            if current.get(path, 0) > base.get(path, 0)
        ),
        key=lambda item: (-item[0], item[1]),
    )
    lines = [f"{BASELINE_PATH} grew: {cur_total} diagnostics vs {base_total} in {base_label} (+{delta})"]
    for diff, path, prev, now in increased[:MAX_FILE_DELTAS]:
        lines.append(f"  +{diff} {path} ({prev} -> {now})")
    if len(increased) > MAX_FILE_DELTAS:
        lines.append(f"  ... and {len(increased) - MAX_FILE_DELTAS} more file(s)")
    lines.append(
        f"Fix the new type errors instead of growing {BASELINE_PATH}; the baseline only shrinks "
        "(if you did not add them, your branch is behind the base: rebase first)."
    )
    return ["\n".join(lines)]


def _read_git_baseline(root: Path, rev: str, flag: str) -> str | None:
    done = subprocess.run(
        ["git", "-C", str(root), "show", f"{rev}:{BASELINE_PATH}"],
        capture_output=True,
        text=True,
    )
    if done.returncode:
        if subprocess.run(["git", "-C", str(root), "cat-file", "-e", f"{rev}^{{commit}}"], capture_output=True).returncode:
            raise SystemExit(f"{flag} {rev}: not a commit in this checkout")
        return None
    return done.stdout


def cmd_check(args: argparse.Namespace) -> int:
    root = Path(args.root)

    if args.rev:
        raw_current = _read_git_baseline(root, args.rev, "--rev")
        if raw_current is None:
            print(f"pyright baseline: {args.rev} has no {BASELINE_PATH}", file=sys.stderr)
            return 1
        current_label = f"{args.rev}:{BASELINE_PATH}"
    else:
        baseline_file = root / BASELINE_PATH
        if not baseline_file.is_file():
            print(f"pyright baseline: missing {BASELINE_PATH}", file=sys.stderr)
            return 1
        raw_current = baseline_file.read_text(encoding="utf-8")
        current_label = BASELINE_PATH

    try:
        current_counts = parse_baseline(raw_current, label=current_label)
    except ValueError as exc:
        print(f"pyright baseline: {exc}", file=sys.stderr)
        return 1

    base_counts: dict[str, int] | None = None
    if args.base:
        raw_base = _read_git_baseline(root, args.base, "--base")
        if raw_base is None:
            print(f"pyright baseline: {args.base} has no {BASELINE_PATH}; skipping the only-shrinks comparison")
        else:
            try:
                base_counts = parse_baseline(raw_base, label=f"{args.base}:{BASELINE_PATH}")
            except ValueError as exc:
                raise SystemExit(f"--base {args.base}: its baseline does not parse: {exc}") from exc

    problems = evaluate_baseline(current_counts, base_counts, base_label=args.base or "base")
    for problem in problems:
        print(problem, file=sys.stderr)
    if problems:
        return 1

    cur_total = total_diagnostics(current_counts)
    if base_counts is not None:
        base_total = total_diagnostics(base_counts)
        delta = cur_total - base_total
        print(f"pyright baseline: OK ({cur_total} diagnostics vs {base_total} in {args.base}; delta {delta:+d})")
    else:
        print(f"pyright baseline: OK ({cur_total} diagnostics across {len(current_counts)} files)")
    return 0


def main(argv: list[str] | None = None) -> int:
    argv = list(sys.argv[1:] if argv is None else argv)
    if not argv or argv[0].startswith("-"):
        argv.insert(0, "check")
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = parser.add_subparsers(dest="command", required=True)
    check = sub.add_parser("check", help="fail if basedpyright baseline is malformed or grew relative to --base")
    check.add_argument("--root", default=str(REPO_ROOT), help="checkout to read (default: this one)")
    check.add_argument("--rev", help="check the baseline at this commit instead of the working tree")
    check.add_argument("--base", help="git revision whose baseline diagnostic count must not be exceeded")
    args = parser.parse_args(argv)
    return {"check": cmd_check}[args.command](args)


if __name__ == "__main__":
    raise SystemExit(main())
