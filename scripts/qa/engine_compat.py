#!/usr/bin/env python3
"""`make engine-compat`: a released engine and facade against a server, in both directions.

Default (old engine, new server): the previous released engine against this checkout's server. Downloads the newest
stable release that is not the candidate's own (the host has the network; the test guest does not), runs
scripts/qa/engine-compat-suite.sh in the isolated test container with those binaries
(test-isolation.py --target test-engine-compat --previous-release DIR), and writes .build/engine-compat/receipt.json
from what came back (engine_compat_receipt.py). Release records it per commit.

`--engine-tag vX.Y.Z --server-sha SHA` (new engine, old server): the other direction, for a Machine Agent release that
is still a prerelease. It downloads exactly that release (prerelease or not), checks out SHA, the oldest server still
serving users, into .build/engine-compat/server, and runs that checkout's own suite against the candidate's binaries.
The receipt's source_sha is the release's commit. Promote Machine Release records it and refuses to promote without it.
A server older than the suite has nothing to run: the receipt says `skipped`, which promotes nothing.

Coverage: shipping for every launch-tier provider in managed_providers.yml (a server test fails when a provider is
promoted to launch tier without a fixture), Helm launch/send/interrupt/terminate for Claude, Codex, OpenCode and
Cursor, and a Console turn for Claude and Codex. Not covered: the fault matrix (it tests the facade against a
misbehaving host, not version skew), Console turns for other providers, anything needing a real provider CLI. Only the
previous release is proven, not an engine two releases behind. It gates no Release deploy; it gates user-tenant
promotion (and, in the other direction, machine release promotion).

Exit 0 when the receipt says passed, or skipped because nothing exists to test; 1 otherwise.
"""

from __future__ import annotations

import argparse
import platform
import re
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
OUT = ROOT / ".build" / "engine-compat"
RECEIPT_LINE = re.compile(r"\[test-isolation\] receipt: (\S+)")
SUITE = "scripts/qa/engine-compat-suite.sh"


def receipt_args(*extra: str) -> list[str]:
    return [sys.executable, str(ROOT / "scripts/qa/engine_compat_receipt.py"), "--metadata", str(OUT / "previous.json"),
            "--output", str(OUT / "receipt.json"), *extra]


def git(*args: str, cwd: Path = ROOT) -> str:
    return subprocess.run(["git", *args], cwd=cwd, capture_output=True, text=True, check=True).stdout.strip()


def checkout_server(sha: str) -> Path | None:
    """The oldest serving server's tree, or None when it predates the suite (nothing to run)."""
    tree = OUT / "server"
    subprocess.run(["git", "fetch", "--quiet", "origin", sha], cwd=ROOT, check=False)
    git("worktree", "add", "--quiet", "--detach", str(tree), sha)
    if not (tree / SUITE).exists():
        return None
    return tree


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--engine-tag", help="Test this release's engine (new engine, old server); needs --server-sha.")
    parser.add_argument("--server-sha", help="The server to test it against: a full commit SHA.")
    args = parser.parse_args(argv)
    if bool(args.engine_tag) != bool(args.server_sha):
        parser.error("--engine-tag and --server-sha go together")
    reverse = bool(args.engine_tag)

    shutil.rmtree(OUT, ignore_errors=True)
    release = OUT / "release"
    release.mkdir(parents=True)
    server_tree = ROOT
    server_args: list[str] = []
    source_args: list[str] = []
    if reverse:
        server_args = ["--server-sha", args.server_sha]
        source_args = ["--source-sha", git("rev-parse", f"{args.engine_tag}^{{commit}}")]
    try:
        downloaded = subprocess.run([
            sys.executable, str(ROOT / "scripts/qa/download_previous_engine.py"),
            "--output", str(release / "longhouse-engine"), "--facade-output", str(release / "longhouse"),
            # The suite runs in a Linux guest of this host's architecture (a Mac runs linux-arm64).
            "--platform", "linux-arm64" if platform.machine().lower() in ("arm64", "aarch64") else "linux-x64",
            "--metadata", str(OUT / "previous.json"),
            *(["--tag", args.engine_tag] if reverse else []),
        ])
        if downloaded.returncode == 3:
            print("engine-compat: skipped, no released engine for this platform")
            return subprocess.run(receipt_args(*server_args, *source_args)).returncode
        if downloaded.returncode != 0:
            return downloaded.returncode
        if reverse:
            tree = checkout_server(args.server_sha)
            if tree is None:
                (OUT / "previous.json").write_text(
                    '{"skipped": "the server at %s predates engine-compat-suite.sh, so there is no suite to run"}\n' % args.server_sha[:12],
                    encoding="utf-8")
                print("engine-compat: skipped, the oldest serving server predates the suite")
                return subprocess.run(receipt_args(*server_args, *source_args)).returncode
            server_tree = tree
        proc = subprocess.Popen(
            [sys.executable, str(server_tree / "scripts/qa/test-isolation.py"), "--target", "test-engine-compat",
             "--previous-release", str(release), "--timeout", "1800"],
            cwd=server_tree, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )
        receipt_dir = None
        assert proc.stdout is not None
        for line in proc.stdout:
            print(line, end="", flush=True)
            found = RECEIPT_LINE.search(line)
            if found:
                receipt_dir = Path(found.group(1)).parent
        suite_status = proc.wait()
        shipping = lifecycle = None
        if receipt_dir is not None:
            for candidate in receipt_dir.glob("files/*/engine-compat"):
                shipping = (candidate / "shipping.xml") if (candidate / "shipping.xml").exists() else shipping
                lifecycle = (candidate / "lifecycle.log") if (candidate / "lifecycle.log").exists() else lifecycle
        extra = (["--junit", str(shipping)] if shipping else []) + (["--lifecycle-log", str(lifecycle)] if lifecycle else [])
        receipt_status = subprocess.run(receipt_args(*extra, *server_args, *source_args)).returncode
        if suite_status != 0:
            print(f"engine-compat: the suite exited {suite_status}", file=sys.stderr)
        return 1 if (suite_status or receipt_status) else 0
    finally:
        if reverse and (OUT / "server").exists():
            subprocess.run(["git", "worktree", "remove", "--force", str(OUT / "server")], cwd=ROOT, capture_output=True)


if __name__ == "__main__":
    sys.exit(main())
