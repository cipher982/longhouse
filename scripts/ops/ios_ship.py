#!/usr/bin/env python3
"""Ship an iOS commit to David's phone, and say how far it got.

    make ios-ship SHA=<full sha>      publish to the internal TestFlight group, then report
    make ios-status SHA=<full sha>    report only

TestFlight is the delivery: it reaches the phone anywhere, so no laptop has to be
awake. A GitHub Mac builds it, or wisp when GitHub has had none free for five
minutes. A build being published is not a build
on the phone, and that difference has fooled agents before, so each step is read
from the system that knows it and none is inferred from the one before:

  Tested     the commit's "iOS tests" job in CI
  Available  a finished TestFlight run whose commit contains this one
  Installed  the phone has reported this build (nothing else can see an install)
  Running    the phone's newest report to the Runtime Host contains this commit

Commits coalesce. A run that already contains the commit is followed rather than
repeated, and GitHub keeps one run going and one waiting, so a newer commit
replaces the waiting one and carries the older with it.
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
import time
import urllib.error
import urllib.request
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
REPO = "cipher982/longhouse"
WORKFLOW = "ios-testflight.yml"
MACHINE_DIR = Path.home() / ".longhouse" / "machine"
# Every agent shares one GitHub request budget; a build takes about ten minutes.
POLL_SECONDS = 45
DEADLINE_SECONDS = 90 * 60
GITHUB_MAC, WISP = "macos-26", "wisp"
# A free GitHub Mac takes the job within seconds. With none, GitHub fails the run after 15 minutes.
MAC_WAIT_SECONDS = 5 * 60


class ShipError(RuntimeError):
    pass


def sh(*args: str) -> str:
    done = subprocess.run(args, cwd=ROOT, capture_output=True, text=True, check=False)
    if done.returncode != 0:
        raise ShipError(f"{' '.join(args[:4])} failed: {done.stderr.strip()[:400]}")
    return done.stdout.strip()


def contains(newer: str, older: str) -> bool:
    """Whether commit `newer` includes commit `older`."""
    done = subprocess.run(["git", "merge-base", "--is-ancestor", older, newer], cwd=ROOT, capture_output=True, check=False)
    return done.returncode == 0


@dataclass(frozen=True)
class Run:
    id: int
    sha: str
    status: str
    conclusion: str
    url: str
    public: bool = False

    @property
    def active(self) -> bool:
        return self.status != "completed"

    @property
    def published(self) -> bool:
        return self.conclusion == "success"


def parse_runs(payload: list[dict]) -> list[Run]:
    """TestFlight runs, newest first. A dry run publishes nothing, and its title says so."""
    runs = []
    for row in payload:
        title = re.fullmatch(r"(Public )?TestFlight ([0-9a-f]{40})", row["displayTitle"])
        if title:
            runs.append(Run(row["databaseId"], title[2], row["status"], row.get("conclusion") or "", row["url"], bool(title[1])))
    return runs


def testflight_runs() -> list[Run]:
    fields = "databaseId,displayTitle,status,conclusion,url"
    return parse_runs(json.loads(sh("gh", "run", "list", "-R", REPO, "-w", WORKFLOW, "--limit", "30", "--json", fields)))


def published_run(runs: list[Run], sha: str) -> Run | None:
    return next((run for run in runs if run.published and contains(run.sha, sha)), None)


def active_run(runs: list[Run], sha: str) -> Run | None:
    return next((run for run in runs if run.active and contains(run.sha, sha)), None)


def tested(sha: str) -> tuple[bool | None, str]:
    rows = json.loads(
        sh("gh", "api", f"repos/{REPO}/commits/{sha}/check-runs?per_page=100", "--jq", '[.check_runs[]|select(.name|startswith("iOS tests"))|{status,conclusion,html_url}]')
    )
    rows = [row for row in rows if row["conclusion"] != "skipped"]
    if not rows:
        return None, "no iOS test result for this commit"
    row = rows[0]
    if row["status"] != "completed":
        return None, f"still running: {row['html_url']}"
    return row["conclusion"] == "success", f"{row['conclusion']}: {row['html_url']}"


def phone_reports() -> list[dict]:
    """What the owner's phones last said they run, from this machine's Runtime Host."""
    try:
        url = json.loads((MACHINE_DIR / "state.json").read_text())["runtime_url"].rstrip("/")
        token = (MACHINE_DIR / "device-token").read_text().strip()
    except (OSError, KeyError, ValueError) as exc:
        raise ShipError(f"this machine is not connected to a Runtime Host ({exc})") from exc
    request = urllib.request.Request(
        f"{url}/api/agents/app-installs", headers={"X-Agents-Token": token, "User-Agent": "longhouse-ios-ship/1"}
    )
    try:
        with urllib.request.urlopen(request, timeout=20) as response:
            return json.load(response)["installs"]
    except (urllib.error.URLError, TimeoutError, ValueError, KeyError) as exc:
        raise ShipError(f"could not ask the Runtime Host: {exc}") from exc


def build_commit(app_build_id: str | None) -> str | None:
    """The commit in `0.1.117 (9e4dd3fa)` or `0.1.117-dev+9e4dd3fa`; None for a build with local edits."""
    match = re.search(r"[(+]([0-9a-f]{7,40})\)?$", app_build_id or "")
    return match[1] if match else None


def phone_state(reports: list[dict], sha: str) -> tuple[bool | None, bool | None, str, str]:
    """(installed, running, installed note, running note)."""
    has = [r for r in reports if (commit := build_commit(r["app_build_id"])) and contains(commit, sha)]
    if not reports:
        return None, None, "no phone has reported", "no phone has reported"
    newest = reports[0]
    said = f"the phone last reported {newest['app_build_id']} ({newest['delivery']}) at {newest['last_seen_at']}"
    if has:
        return True, newest in has, "the phone reported it", said
    if not any(r["delivery"] == "testflight" for r in reports):
        note = "no TestFlight build has ever run on the phone: its TestFlight invitation has to be accepted there once"
    else:
        note = "not reported yet; TestFlight updates the app by itself"
    return None, False, note, said


def report(sha: str) -> None:
    print(f"\niOS {sha[:10]}  {sh('git', 'log', '-1', '--format=%s', sha)}")

    def line(name: str, state: bool | None, note: str) -> None:
        print(f"  {name:<10} {'yes' if state else 'NO' if state is False else 'unknown':<8} {note}")

    line("Tested", *tested(sha))
    runs = testflight_runs()
    done, going = published_run(runs, sha), active_run(runs, sha)
    if done:
        line("Available", True, f"TestFlight, built from {done.sha[:10]}: {done.url}")
    else:
        line("Available", False, f"building: {going.url}" if going else "no TestFlight build contains it")
    try:
        installed, running, installed_note, running_note = phone_state(phone_reports(), sha)
    except ShipError as exc:
        installed, running, installed_note, running_note = None, None, str(exc), str(exc)
    line("Installed", installed, installed_note)
    line("Running", running, running_note)


def github_mac_wait(run: Run) -> float:
    """Seconds this run has waited for a Mac that GitHub has not supplied; 0 when it waits for anything else."""
    if run.status != "queued":
        return 0
    for job in json.loads(sh("gh", "api", f"repos/{REPO}/actions/runs/{run.id}/jobs", "--jq", ".jobs")):
        if job["status"] == "queued" and GITHUB_MAC in job["labels"]:
            return time.time() - datetime.fromisoformat(job["created_at"]).timestamp()
    return 0


def wisp_runner() -> str:
    """`online`, `offline`, or why that could not be read. Asked of GitHub, which hands out the job."""
    try:
        return sh("gh", "api", "--paginate", f"repos/{REPO}/actions/runners", "--jq", f'.runners[]|select(.name=="{WISP}")|.status') or "not registered"
    except ShipError as exc:
        return f"unreadable ({exc})"


def move_to_wisp(runs: list[Run], going: Run) -> str | None:
    """When GitHub has no Mac for the run that holds the queue, let wisp build instead. Returns what to say."""
    # GitHub runs one TestFlight job at a time, so at most one run waits for a Mac; the others are `pending`.
    stuck = next((run for run in runs if run.status == "queued"), None)
    waited = github_mac_wait(stuck) if stuck else 0
    if waited < MAC_WAIT_SECONDS:
        return None
    said = f"GitHub has had no Mac free for {MAC_WAIT_SECONDS // 60} minutes"
    if stuck.public:
        return f"{said}, for a public beta build; leaving that one to whoever started it"
    if (state := wisp_runner()) != "online":
        return f"{said}, and the wisp runner is {state}; still waiting for GitHub"
    if not contains(going.sha, stuck.sha):
        return f"{said}, for another commit's build: {stuck.url}"
    try:
        sh("gh", "run", "cancel", str(stuck.id), "-R", REPO)
    except ShipError:
        return None  # it got a Mac or ended meanwhile; the next listing says which
    if stuck.id != going.id:
        return f"{said}; cancelled {stuck.url}, because the run behind it contains it"
    dispatch(stuck.sha, WISP)
    return f"{said}; building on wisp instead"


def dispatch(sha: str, mac: str = GITHUB_MAC) -> None:
    before = {run.id for run in testflight_runs()}
    sh("gh", "workflow", "run", WORKFLOW, "-R", REPO, "--ref", "main", "-f", f"source_sha={sha}", "-f", "internal_only=true", "-f", f"mac={mac}")
    for _ in range(12):
        time.sleep(10)
        if any(run.id not in before and contains(run.sha, sha) for run in testflight_runs()):
            return
    raise ShipError("dispatched, but no run appeared within two minutes")


def ship(sha: str) -> None:
    """Return once a published TestFlight build contains `sha`."""
    runs = testflight_runs()
    if published_run(runs, sha):
        print("ios-ship: a published TestFlight build already contains this commit")
        return
    if not active_run(runs, sha):
        dispatch(sha)
    followed: Run | None = None
    said: str | None = None
    handed_over = False
    deadline = time.monotonic() + DEADLINE_SECONDS
    while time.monotonic() < deadline:
        runs = testflight_runs()
        if published_run(runs, sha):
            return
        going = active_run(runs, sha)
        if going is None:
            # A replaced run ends "cancelled" with the newer one already listed
            # above; nothing active and nothing published means it failed.
            last = next((run for run in runs if contains(run.sha, sha)), None)
            # Another agent moving it to wisp cancels first and dispatches seconds later.
            if last and last.conclusion == "cancelled" and not handed_over:
                handed_over = True
                time.sleep(POLL_SECONDS)
                continue
            raise ShipError(f"the TestFlight run ended {last.conclusion}: {last.url}" if last else "the TestFlight run is gone")
        if followed is None or followed.id != going.id:
            print(f"ios-ship: following {going.url}", flush=True)
            followed = going
        if (note := move_to_wisp(runs, going)) and note != said:
            print(f"ios-ship: {note}", flush=True)
            said = note
        time.sleep(POLL_SECONDS)
    raise ShipError(f"no build after {DEADLINE_SECONDS // 60} minutes")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("command", choices=("ship", "status"))
    parser.add_argument("sha", nargs="?", default="origin/main")
    args = parser.parse_args(argv)
    try:
        sh("git", "fetch", "-q", "origin", "main")
        sha = sh("git", "rev-parse", "--verify", f"{args.sha}^{{commit}}")
        if args.command == "ship":
            if not contains("origin/main", sha):
                raise ShipError(f"{sha} is not on main; land it first")
            ship(sha)
        report(sha)
    except ShipError as exc:
        print(f"ios-ship: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
