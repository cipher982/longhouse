#!/usr/bin/env python3
"""Decisions for the Promote Machine Release workflow (.github/workflows/promote-machine-release.yml).

Cut Release publishes every release as a GitHub *prerelease*. `releases/latest` never names a prerelease, so the
installer (pinned to latest) and every Machine Agent on the stable channel keep the previous release, while a
machine with `"channel": "candidate"` in update-control.json takes the prerelease at once (engine/src/update.rs).
After the soak this promotes it: `gh release edit vX --prerelease=false --latest`, which moves `releases/latest`.
The assets are the same bytes the candidate machines ran; nothing is rebuilt.

  promote_machine_release.py plan [--version vX.Y.Z]            what is soaking, the commit, the oldest serving server
  promote_machine_release.py promote [--version vX.Y.Z] [--soak-hours 0] [--dry-run] [--signal-override REASON]

`promote` refuses unless all of these hold for the candidate:
  - it is a prerelease newer than the newest stable release;
  - it has been installable (checksum manifest uploaded, last of its assets) for at least --soak-hours
    (default 0: as soon as it is complete);
  - a passed engine-compat receipt in the other direction (the candidate's engine and facade against the oldest
    server still serving users, `make engine-compat ARGS="--engine-tag vX --server-sha SHA"`), stamped by a run of
    this workflow, for this exact release and the oldest server serving users now;
  - a passed upgrade receipt per platform (verify-machine-upgrade.yml, started by Cut Release): the previous stable
    release, installed with the real installer, took this candidate through the engine's own self-update on a fresh
    macOS and Linux runner, restarted by its supervisor on its own, came back on the candidate's version and still
    shipped a session;
  - the candidate machines' health says no regression (machine_signal_problems): at least one is reporting, and each is
    not broken, not erroring on updates, not pinned below the candidate (a pin below the candidate is the rollback
    lever, so it holds the release), and one that applies releases is reporting and runs the candidate. A silent
    machine on a dev build is skipped: it never ran the candidate, and a closed laptop is not a regression.
The machine signal is read from the maintainer's Runtime Host (MACHINE_SUMMARY_URL, MACHINE_SUMMARY_TOKEN). Without
it the gate fails closed; `--signal-override REASON` is the recorded human decision to promote without one.

Exit 0 when promoted (or, with --dry-run, promotable), 1 on a refusal.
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
from datetime import datetime
from datetime import timezone
from pathlib import Path
from typing import Any
from typing import Callable

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ci_receipts  # noqa: E402
import release_plan as plan  # noqa: E402

REPO = plan.REPO
WORKFLOW_PATH = ".github/workflows/promote-machine-release.yml"
RECEIPT_KIND = "engine-compat-candidate"
UPGRADE_WORKFLOW_PATH = ".github/workflows/verify-machine-upgrade.yml"
UPGRADE_PLATFORMS = ("linux", "macos")
STABLE_TAG = re.compile(r"^v(\d+)\.(\d+)\.(\d+)$")
COMPLETE_MARKER = "local-runtime-checksums.txt"  # present once local-runtime-release.yml built everything
# No wait by default: the machines a soak would watch run dev builds and never install the release, so 24 h of it
# proved nothing the upgrade receipts had not, and every release reached the installer a day or more late. Raise it
# here once machines that take releases exist to learn from.
DEFAULT_SOAK_HOURS = 0.0
# A machine that has not reported for this long is not evidence of anything.
MAX_REPORT_AGE_SECONDS = 3600
RETRY_AFTER_HOURS = 6


class Refused(Exception):
    pass


def utcnow() -> datetime:
    return datetime.now(timezone.utc)


def parse_time(value: str) -> datetime:
    parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
    return parsed if parsed.tzinfo else parsed.replace(tzinfo=timezone.utc)


def version_key(tag: str) -> tuple[int, int, int]:
    match = STABLE_TAG.match(tag.strip())
    if not match:
        match = STABLE_TAG.match("v" + tag.strip().lstrip("v"))
    if not match:
        raise Refused(f"{tag!r} is not a release version (vX.Y.Z)")
    return int(match[1]), int(match[2]), int(match[3])


# --- the candidate -----------------------------------------------------------------------------------------------


def waiting_prereleases(releases: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Prereleases newer than the newest stable release, newest first. Older ones were superseded."""
    live = [r for r in releases if not r.get("isDraft") and STABLE_TAG.match(r.get("tagName") or "")]
    newest_stable = max((version_key(r["tagName"]) for r in live if not r.get("isPrerelease")), default=(0, 0, 0))
    pre = [r for r in live if r.get("isPrerelease") and version_key(r["tagName"]) > newest_stable]
    return sorted(pre, key=lambda r: version_key(r["tagName"]), reverse=True)


def pick_candidate(
    releases: list[dict[str, Any]], version: str = "", *, now: datetime | None = None, soak_hours: float | None = None
) -> tuple[dict[str, Any] | None, str]:
    """(the release to promote, why there is none), among the waiting prereleases.

    A named version is that one. Otherwise it is the newest that has soaked (when `now` and `soak_hours` are given),
    else the newest. Taking only the newest starved promotion: Cut Release runs nightly, so the newest prerelease was
    always under a day old, and releases/latest stayed on v0.1.95 while v0.1.97 to v0.1.100 waited (2026-12-10).
    Every other gate still applies to the one picked."""
    pre = waiting_prereleases(releases)
    if version:
        wanted = "v%d.%d.%d" % version_key(version)
        pre = [r for r in pre if r["tagName"] == wanted]
        if not pre:
            return None, f"{version} is not a prerelease newer than the newest stable release"
    if not pre:
        return None, "no prerelease is waiting"
    if now is not None and soak_hours is not None:
        for candidate in pre:
            if not soak_problems(candidate, now, soak_hours):
                return candidate, ""
    return pre[0], ""


def complete_since(release: dict[str, Any]) -> str | None:
    """When the release became installable, so the soak starts here; None while it is still being built.

    Cut Release publishes a release only once it is complete (a draft until then), so that is its publication time.
    Releases cut before that were published first and built for hours after (macOS notarization); for those it is
    the checksum manifest, which was uploaded last. The later of the two covers both."""
    if release.get("isDraft"):
        return None
    for asset in release.get("assets") or []:
        if asset.get("name") == COMPLETE_MARKER:
            # updatedAt: a rebuilt manifest uploaded with --clobber restarts the soak.
            built = asset.get("updatedAt") or asset.get("createdAt")
            published = release.get("publishedAt")
            if built and published and parse_time(published) > parse_time(built):
                return published
            return built
    return None


def soak_problems(release: dict[str, Any], now: datetime, soak_hours: float) -> list[str]:
    since = complete_since(release)
    if since is None:
        return [f"{release['tagName']} is still being built (no {COMPLETE_MARKER} yet)"]
    hours = (now - parse_time(since)).total_seconds() / 3600
    if hours < soak_hours:
        return [f"installable for {hours:.1f} h; the soak is {soak_hours:g} h"]
    return []


# --- the machines' signal ----------------------------------------------------------------------------------------


def machine_signal_problems(
    summary: dict[str, Any] | None, version: str, candidate_machines: set[str], now: datetime
) -> list[str]:
    """Reasons the candidate machines' health says "hold". `summary` is the Runtime Host's machines summary
    (MachinesSummaryResponse). `candidate_machines` are the machine names that follow the candidate channel.

    Silence is evidence only from a machine that applies releases: going dark after taking the candidate is what a bad
    self-update looks like. A dev build never takes a release, so a silent one says its computer is asleep."""
    if summary is None:
        return ["no machine signal: MACHINE_SUMMARY_URL and MACHINE_SUMMARY_TOKEN are not set or the host did not answer"]
    if not candidate_machines:
        return ["no candidate machines are named (repository variable CANDIDATE_MACHINES)"]
    bare = version.lstrip("v")
    by_name = {}
    for entry in summary.get("machines") or []:
        directory = entry.get("machine") or {}
        for key in ("machine_name", "device_id"):
            if directory.get(key):
                by_name[str(directory[key]).lower()] = entry
    problems: list[str] = []
    asleep: list[str] = []
    for name in sorted(candidate_machines):
        entry = by_name.get(name.lower())
        if entry is None:
            problems.append(f"{name}: not in the machines list")
            continue
        sync = entry.get("sync")
        if not sync:
            problems.append(f"{name}: no shipping heartbeat on record")
            continue
        update = sync.get("update")
        # An up-to-date dev build reports no blocked_reason, so its version ("0.1.109-dev+<commit>") is the tell.
        dev_build = "-dev" in str(sync.get("engine_version") or "") or (
            (update or {}).get("blocked_reason") == "non_release_build"
        )
        silent = bool(sync.get("stale")) or (sync.get("report_age_seconds") or 0) > MAX_REPORT_AGE_SECONDS
        if silent and dev_build:
            asleep.append(f"{name}: last heartbeat is {sync.get('report_age_seconds')} s old")
        else:
            if silent:
                problems.append(f"{name}: last heartbeat is {sync.get('report_age_seconds')} s old")
            if sync.get("status") in ("broken", "offline", "unknown"):
                problems.append(f"{name}: machine health is {sync.get('status')} ({sync.get('status_reason')})")
        if update is None:
            problems.append(f"{name}: reports no update state")
            continue
        if update.get("last_error"):
            problems.append(f"{name}: update error: {update['last_error']}")
        pinned = update.get("pinned_version")
        if pinned and version_key(pinned) < version_key(bare):
            problems.append(f"{name}: pinned to {pinned}, below the candidate (a rollback in force)")
        # A dev build follows main and never applies a release: its health above is the signal. Any machine that
        # does apply releases must have taken the candidate and still be running it.
        if not dev_build:
            installed = update.get("installed_version")
            if not installed or version_key(installed) < version_key(bare):
                reason = update.get("blocked_reason")
                problems.append(f"{name}: runs {installed}, has not taken {version}" + (f" ({reason})" if reason else ""))
    if len(asleep) == len(candidate_machines):
        problems += [f"{line} (no candidate machine is reporting)" for line in asleep]
    return problems


def fetch_machine_summary(environ: dict[str, str]) -> dict[str, Any] | None:
    url, token = environ.get("MACHINE_SUMMARY_URL"), environ.get("MACHINE_SUMMARY_TOKEN")
    if not url or not token:
        return None
    request = urllib.request.Request(url, headers={"X-Agents-Token": token, "User-Agent": "longhouse-release/1"})
    try:
        with urllib.request.urlopen(request, timeout=30) as response:  # noqa: S310 - fixed Runtime Host URL
            return json.load(response)
    except (OSError, ValueError) as exc:
        print(f"promote-machine: cannot read the machines summary: {exc}", file=sys.stderr)
        return None


# --- the other-direction compatibility receipt -------------------------------------------------------------------


def oldest_server(shas: list[str], is_ancestor: Callable[[str, str], bool]) -> str | None:
    """The commit every other serving commit contains. None when there is none (commits on divergent lines): the
    check never quietly falls back to the newest server, which would turn it into the other direction."""
    unique = list(dict.fromkeys(shas))
    for candidate in unique:
        if all(other == candidate or is_ancestor(candidate, other) for other in unique):
            return candidate
    return None


def serving_shas(environ: dict[str, str], served: Callable[[str], str | None], get: Callable[[str], Any]) -> list[str]:
    """What the servers users depend on run now: dogfood, and every active user tenant when the production control
    plane is configured. A server that cannot be read refuses (Refused) rather than dropping out: the oldest one
    could be the one that did not answer."""
    shas = []
    dogfood = served(plan.HEALTH_URL)
    if not dogfood:
        raise Refused(f"cannot read the commit {plan.DOGFOOD} serves")
    shas.append(dogfood)
    if environ.get("PRODUCTION_CONTROL_PLANE_ADMIN_TOKEN"):
        for inst in get("/api/instances").get("instances", []):
            if inst.get("status") == "active" and inst.get("runtime_mode") != "demo" and inst["subdomain"].lower() != plan.DOGFOOD.lower():
                url = inst["url"].rstrip("/") if inst.get("url") else f"https://{inst['subdomain']}.longhouse.ai"
                sha = served(url + "/api/health")
                if not sha:
                    raise Refused(f"cannot read the commit tenant {inst['subdomain']} serves")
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


def compat_problems(receipt: dict[str, Any] | None, version: str, sha: str, server_sha: str | None,
                    server_why: str = "") -> list[str]:
    if server_sha is None:
        return ["cannot tell which server is the oldest one serving users" + (f": {server_why}" if server_why else "")]
    hint = f"`gh workflow run promote-machine-release.yml -f version={version}` records it"
    if receipt is None:
        return [f"no engine-compat receipt of {version} against the server at {server_sha[:12]}: {hint}"]
    problems = []
    if receipt.get("result") != "passed":
        problems.append(f"the candidate-engine compatibility check said {receipt.get('result')} ({receipt.get('reason', 'see the run')})")
    if receipt.get("direction") != "new-engine-old-server":
        problems.append("the receipt is for the other direction")
    if receipt.get("engine_release_tag") != version or receipt.get("source_sha") != sha:
        problems.append(f"the receipt is not for {version} at {sha[:12]}")
    if receipt.get("server_sha") != server_sha:
        problems.append(f"the receipt ran against server {str(receipt.get('server_sha'))[:12]}, the oldest serving now is {server_sha[:12]}")
    return problems


def compat_is_current(receipt: dict[str, Any] | None, sha: str, server_sha: str | None, now: datetime) -> bool:
    """True when the compatibility job need not run again: a passed receipt for this release and server, or a failed
    one recorded within RETRY_AFTER_HOURS (so a broken candidate is not retried every hour, and a flaky run is)."""
    if receipt is None or server_sha is None:
        return False
    same = receipt.get("source_sha") == sha and receipt.get("server_sha") == server_sha
    if not same:
        return False
    if receipt.get("result") == "passed":
        return True
    recorded = receipt.get("recorded_at")
    return bool(recorded) and (now - parse_time(recorded)).total_seconds() / 3600 < RETRY_AFTER_HOURS


def candidate_receipt(sha: str, *, store: Any, github: Callable[..., Any], kind: str = RECEIPT_KIND,
                      workflow_path: str = WORKFLOW_PATH, branches: tuple[str, ...] = ("main",),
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
    """The newest upgrade receipt per platform. Cut Release dispatches the workflow on the release's tag; a person
    re-running it for an old candidate dispatches it on main."""
    return {platform: candidate_receipt(sha, store=store, github=github, kind=f"machine-upgrade-{platform}",
                                        workflow_path=UPGRADE_WORKFLOW_PATH, branches=("main", version),
                                        accept=lambda r: r.get("result") == "passed")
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
    with tempfile.TemporaryDirectory(prefix="promote-machine-") as scratch:
        done = subprocess.run(["gh", "release", "download", tag, "-R", REPO, "--pattern", COMPLETE_MARKER, "--dir", scratch],
                              capture_output=True, text=True)
        path = Path(scratch) / COMPLETE_MARKER
        return path.read_text(encoding="utf-8") if done.returncode == 0 and path.exists() else None


# --- the gate ----------------------------------------------------------------------------------------------------


def gate(
    release: dict[str, Any],
    *,
    sha: str,
    now: datetime,
    soak_hours: float,
    receipt: dict[str, Any] | None,
    server_sha: str | None,
    summary: dict[str, Any] | None,
    candidate_machines: set[str],
    signal_override: str = "",
    checksums: str | None = None,
    server_why: str = "",
    upgrades: dict[str, dict[str, Any] | None] | None = None,
) -> list[str]:
    """Every reason the candidate may not be promoted (empty: it may)."""
    version = release["tagName"]
    problems = soak_problems(release, now, soak_hours)
    compat = compat_problems(receipt, version, sha, server_sha, server_why)
    problems += compat
    if not compat:
        problems += bytes_problems(receipt, checksums)
    problems += upgrade_problems(upgrades, version, sha, checksums)
    if signal_override.strip():
        print(f"promote-machine: machine signal overridden by a person: {signal_override.strip()}")
    else:
        problems += machine_signal_problems(summary, version, candidate_machines, now)
    return problems


def gh_json(*args: str) -> Any:
    return plan.gh_json(*args)


def list_releases() -> list[dict[str, Any]]:
    return gh_json("release", "list", "-R", REPO, "--exclude-drafts", "--limit", "30", "--json", "tagName,isPrerelease,isDraft,publishedAt") or []


def release_with_assets(tag: str) -> dict[str, Any]:
    return gh_json("release", "view", tag, "-R", REPO, "--json", "tagName,isPrerelease,isDraft,publishedAt,assets")


def candidate_from_github(version: str, soak_hours: float) -> tuple[dict[str, Any] | None, str]:
    # The soak reads the checksum asset, which `release list` does not return, so each waiting prerelease is read
    # in full. There are only a few: one is cut a night, and a promotion moves past all of them.
    waiting = waiting_prereleases(list_releases())
    if version:
        waiting = [r for r in waiting if version_key(r["tagName"]) == version_key(version)]
    return pick_candidate([release_with_assets(r["tagName"]) for r in waiting], version, now=utcnow(), soak_hours=soak_hours)


def production_get(path: str) -> Any:
    request = urllib.request.Request(
        os.environ.get("PRODUCTION_CONTROL_PLANE_URL", "https://control.longhouse.ai").rstrip("/") + path,
        headers={"X-Admin-Token": os.environ["PRODUCTION_CONTROL_PLANE_ADMIN_TOKEN"], "User-Agent": "longhouse-release/1"},
    )
    with urllib.request.urlopen(request, timeout=60) as response:  # noqa: S310 - fixed control plane URL
        return json.load(response)


def release_sha(tag: str) -> str:
    return subprocess.run(["git", "-C", str(plan.ROOT), "rev-parse", f"{tag}^{{commit}}"], capture_output=True, text=True, check=True).stdout.strip()


def write_outputs(values: dict[str, str]) -> None:
    path = os.environ.get("GITHUB_OUTPUT")
    for key, value in values.items():
        if path:
            with open(path, "a", encoding="utf-8") as handle:
                handle.write(f"{key}={value}\n")
        else:
            print(f"{key}={value}")


def cmd_plan(args: argparse.Namespace) -> int:
    release, why = candidate_from_github(args.version, args.soak_hours)
    if release is None:
        print(f"promote-machine: {why}")
        write_outputs({"candidate": ""})
        return 0
    tag = release["tagName"]
    sha = release_sha(tag)
    server, server_why = resolve_server(dict(os.environ))
    problems = soak_problems(release, utcnow(), args.soak_hours)
    receipt = candidate_receipt(sha, store=ci_receipts.store_from_environment(), github=gh_json)
    compat_done = compat_is_current(receipt, sha, server, utcnow())
    print(f"promote-machine: candidate {tag} at {sha[:12]}; oldest serving server "
          + (server[:12] if server else f"unknown ({server_why})") + "; "
          + ("soaked" if not problems else problems[0]) + ("; compatibility already proven" if compat_done else ""))
    write_outputs({"candidate": tag, "sha": sha, "server_sha": server or "", "soaked": "false" if problems else "true",
                   "compat_done": "true" if compat_done else "false"})
    return 0


def cmd_promote(args: argparse.Namespace) -> int:
    release, why = candidate_from_github(args.version, args.soak_hours)
    if release is None:
        print(f"promote-machine: nothing to promote: {why}")
        return 0
    tag = release["tagName"]
    sha = release_sha(tag)
    server, server_why = resolve_server(dict(os.environ))
    store = ci_receipts.store_from_environment()
    receipt = candidate_receipt(sha, store=store, github=gh_json)
    upgrades = upgrade_receipts(tag, sha, store=store, github=gh_json)
    problems = gate(
        release,
        sha=sha,
        now=utcnow(),
        soak_hours=args.soak_hours,
        receipt=receipt,
        server_sha=server,
        server_why=server_why,
        checksums=release_checksums(tag) if receipt or any(upgrades.values()) else None,
        upgrades=upgrades,
        summary=fetch_machine_summary(dict(os.environ)),
        candidate_machines={n.strip() for n in (os.environ.get("CANDIDATE_MACHINES") or "").split(",") if n.strip()},
        signal_override=args.signal_override,
    )
    if problems:
        lines = [f"promote-machine: {tag} stays a candidate:", *[f"  - {problem}" for problem in problems]]
        print("\n".join(lines), file=sys.stderr)
        if os.environ.get("GITHUB_ACTIONS"):
            print(f"::notice title={tag} stays a candidate::{problems[0]}")
        # An hourly run that is told to wait is not a failure; a person who asked to promote wants the red.
        return 1 if args.fail_on_refusal else 0
    if args.dry_run:
        print(f"promote-machine: dry run: {tag} would become the latest release")
        return 0
    subprocess.run(["gh", "release", "edit", tag, "-R", REPO, "--prerelease=false", "--latest"], check=True)
    print(f"promote-machine: {tag} is now the latest release: https://github.com/{REPO}/releases/tag/{tag}")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="command", required=True)
    p = sub.add_parser("plan")
    p.add_argument("--version", default="")
    p.add_argument("--soak-hours", type=float, default=DEFAULT_SOAK_HOURS)
    p.set_defaults(run=cmd_plan)
    p = sub.add_parser("promote")
    p.add_argument("--version", default="")
    p.add_argument("--soak-hours", type=float, default=DEFAULT_SOAK_HOURS)
    p.add_argument("--dry-run", action="store_true")
    p.add_argument("--fail-on-refusal", action="store_true", help="Exit 1 when the gates refuse (a person asked; the schedule does not).")
    p.add_argument("--signal-override", default="", help="Promote without the machine signal; the reason is recorded.")
    p.set_defaults(run=cmd_promote)
    args = parser.parse_args(argv)
    try:
        return args.run(args)
    except Refused as refused:
        print(f"promote-machine: {refused}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
