#!/usr/bin/env python3
"""What proves a published CLI and Machine Agent release, read by Cut Release's checks and the launch gate table.

Cut Release makes a release the latest as soon as it is built, signed and verified, then runs these against it:
  - verify-machine-upgrade.yml: the previous stable release, installed with the real installer, takes this one through
    the engine's own self-update on a fresh macOS and Linux runner. Its receipts (machine-upgrade-<platform>) are read
    here by upgrade_problems, for launch_gates.py.
  - verify-engine-compat.yml: this release's engine and facade against the oldest server still serving users, which
    `oldest-server` names.

  machine_release_proof.py oldest-server        print its commit (exit 1 when it cannot be told)
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
import urllib.request
from pathlib import Path
from typing import Any
from typing import Callable

sys.path.insert(0, str(Path(__file__).resolve().parent))
import release_plan as plan  # noqa: E402

REPO = plan.REPO
UPGRADE_WORKFLOW_PATH = ".github/workflows/verify-machine-upgrade.yml"
UPGRADE_PLATFORMS = ("linux", "macos")
STABLE_TAG = re.compile(r"^v(\d+)\.(\d+)\.(\d+)$")
CHECKSUMS = "local-runtime-checksums.txt"


class Refused(Exception):
    pass


def version_key(tag: str) -> tuple[int, int, int]:
    match = STABLE_TAG.match(tag.strip())
    if not match:
        match = STABLE_TAG.match("v" + tag.strip().lstrip("v"))
    if not match:
        raise Refused(f"{tag!r} is not a release version (vX.Y.Z)")
    return int(match[1]), int(match[2]), int(match[3])


# --- the oldest server ------------------------------------------------------------------------------------------


def oldest_server(shas: list[str], is_ancestor: Callable[[str, str], bool]) -> str | None:
    """The commit every other serving commit contains. None when there is none (commits on divergent lines): the
    check never quietly falls back to the newest server, which would turn it into the other direction."""
    unique = list(dict.fromkeys(shas))
    for candidate in unique:
        if all(other == candidate or is_ancestor(candidate, other) for other in unique):
            return candidate
    return None


def serving_shas(environ: dict[str, str], served: Callable[[str], str | None], get: Callable[[str], Any]) -> list[str]:
    """What the servers users depend on run now: dogfood, and the servers holding the other active tenants when the
    production control plane is configured. A server that cannot be read refuses (Refused) rather than dropping out: the
    oldest one could be the one that did not answer."""
    dogfood = served(plan.HEALTH_URL)
    if not dogfood:
        raise Refused(f"cannot read the commit {plan.DOGFOOD} serves")
    shas = [dogfood]
    if environ.get("PRODUCTION_CONTROL_PLANE_ADMIN_TOKEN"):
        # One tenant answers for its whole server: they share a process.
        by_server = {inst["server"]: inst for inst in get("/api/instances").get("instances", [])
                     if inst.get("status") == "active" and inst["subdomain"].lower() != plan.DOGFOOD.lower()}
        for server, inst in sorted(by_server.items()):
            sha = served(inst["url"].rstrip("/") + "/api/health")
            if not sha:
                raise Refused(f"cannot read the commit server {server} runs")
            shas.append(sha)
    return shas


def resolve_server(environ: dict[str, str]) -> tuple[str | None, str]:
    """(the oldest serving server's commit, why there is none)."""
    try:
        shas = serving_shas(environ, plan.served_commit, production_get)
    except Refused as refused:
        return None, str(refused)
    found = oldest_server(shas, plan.is_ancestor)
    return found, "" if found else "the serving commits are not on one line of history (" + ", ".join(s[:12] for s in shas) + ")"


# --- the upgrade receipts ----------------------------------------------------------------------------------------


def candidate_receipt(sha: str, *, store: Any, github: Callable[..., Any], kind: str,
                      workflow_path: str, branches: tuple[str, ...] = ("main",),
                      accept: Callable[[dict[str, Any]], bool] | None = None) -> dict[str, Any] | None:
    """The newest receipt of `kind` for `sha` whose stamping run is a run of `workflow_path` on one of `branches` in
    this repository (the object store cannot vouch for who wrote an object, ci_receipts.py). With `accept`, the
    newest authentic receipt it accepts wins over a newer one it does not, so a later failed or diagnostic run does not
    hide an earlier pass; with none accepted the newest authentic one is returned, to say why."""
    newest = None
    for receipt in store.instances(kind, sha):  # newest first
        run = github("api", f"repos/{REPO}/actions/runs/{receipt.run_id}")
        if ((run or {}).get("path") == workflow_path and (run or {}).get("head_branch") in branches
                and ((run or {}).get("repository") or {}).get("full_name") == REPO):
            body = receipt.json("receipt.json")
            if accept is None or accept(body):
                return body
            newest = newest or body
    return newest


def upgrade_receipts(version: str, sha: str, *, store: Any, github: Callable[..., Any]) -> dict[str, dict[str, Any] | None]:
    """The newest upgrade receipt per platform."""
    return {platform: candidate_receipt(sha, store=store, github=github, kind=f"machine-upgrade-{platform}",
                                        workflow_path=UPGRADE_WORKFLOW_PATH, branches=("main", version),
                                        accept=lambda r, p=platform: r.get("result") == "passed" and
                                        (p != "linux" or r.get("onboarding") == "success"))
            for platform in UPGRADE_PLATFORMS}


def upgrade_problems(receipts: dict[str, dict[str, Any] | None] | None, version: str, sha: str,
                     checksums: str | None) -> list[str]:
    """Reasons the self-update proof does not hold. Every platform needs a passed receipt for this release at this
    commit that started from an older stable release and restarted under its supervisor without help, and the release
    must still hold the bytes it installed."""
    hint = f"`gh workflow run verify-machine-upgrade.yml -f to_tag={version}` records them"
    problems: list[str] = []
    for platform in UPGRADE_PLATFORMS:
        receipt = (receipts or {}).get(platform)
        if receipt is None:
            problems.append(f"no upgrade receipt of {version} on {platform}: {hint}")
            continue
        if receipt.get("result") != "passed":
            problems.append(f"the {platform} upgrade check said {receipt.get('result')} ({receipt.get('reason', 'see the run')})")
            continue
        own: list[str] = []
        if platform == "linux" and receipt.get("onboarding") != "success":
            own.append(f"Linux onboarding has no successful result: {hint}")
        if receipt.get("kind") != "machine-upgrade" or receipt.get("platform") != platform:
            own.append(f"the {platform} upgrade receipt is for another check or platform")
        if receipt.get("to_tag") != version or receipt.get("source_sha") != sha:
            own.append(f"the {platform} upgrade receipt is not for {version} at {sha[:12]}")
        try:
            older = version_key(receipt.get("from_tag") or "") < version_key(version)
        except Refused:
            older = False
        if not older:
            own.append(f"the {platform} upgrade receipt did not start from an older stable release")
        if receipt.get("restart_mode") != "automatic":
            own.append(f"the {platform} upgrade needed a hand restart ({receipt.get('restart_mode')}): the stable release "
                       f"{receipt.get('from_tag')} cannot restart itself, so machines on it would not take {version} unattended")
        if not own:
            own = [f"{platform} upgrade: {p}" for p in bytes_problems(receipt, checksums)]
        problems += own
    return problems


def bytes_problems(receipt: dict[str, Any] | None, checksums: str | None) -> list[str]:
    """The receipt proved the engine and facade it downloaded; the release must still hold those exact bytes
    (`gh release upload --clobber` can replace an asset after the check ran)."""
    if checksums is None:
        return ["cannot read the release's local-runtime-checksums.txt to confirm the tested bytes"]
    manifest = {}
    for line in checksums.splitlines():
        parts = line.split()
        if len(parts) == 2:
            manifest[parts[1].lstrip("*")] = parts[0]
    engine = (receipt or {}).get("engine") or {}
    pairs = [(engine.get("asset"), engine.get("engine_sha256"))]
    if engine.get("asset") and (receipt or {}).get("facade_sha256"):
        pairs.append((engine["asset"].replace("longhouse-engine-", "longhouse-", 1), receipt["facade_sha256"]))
    problems = []
    for asset, digest in pairs:
        if not asset or not digest:
            problems.append("the receipt does not say which bytes it tested")
        elif manifest.get(asset) != digest:
            problems.append(f"{asset} in the release is not the build the compatibility check ran")
    return problems


def release_checksums(tag: str) -> str | None:
    with tempfile.TemporaryDirectory(prefix="release-proof-") as scratch:
        done = subprocess.run(["gh", "release", "download", tag, "-R", REPO, "--pattern", CHECKSUMS, "--dir", scratch],
                              capture_output=True, text=True)
        path = Path(scratch) / CHECKSUMS
        return path.read_text(encoding="utf-8") if done.returncode == 0 and path.exists() else None


def production_get(path: str) -> Any:
    request = urllib.request.Request(
        os.environ.get("PRODUCTION_CONTROL_PLANE_URL", "https://control.longhouse.ai").rstrip("/") + path,
        headers={"X-Admin-Token": os.environ["PRODUCTION_CONTROL_PLANE_ADMIN_TOKEN"], "User-Agent": "longhouse-release/1"},
    )
    with urllib.request.urlopen(request, timeout=60) as response:  # noqa: S310 - fixed control plane URL
        return json.load(response)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_subparsers(dest="command", required=True).add_parser("oldest-server")
    parser.parse_args(argv)
    server, why = resolve_server(dict(os.environ))
    if server is None:
        print(f"cannot tell which server is the oldest one serving users: {why}", file=sys.stderr)
        return 1
    print(server)
    return 0


if __name__ == "__main__":
    sys.exit(main())
