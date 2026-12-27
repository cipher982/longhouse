#!/usr/bin/env python3
"""Ship an iOS commit through TestFlight, and say how far it got.

    make ios-ship SHA=<full sha>      David's phone: the internal group, then report
    make testflight SHA=<full sha>    the public beta too; only when David asks
    make ios-status SHA=<full sha>    report only
    make mac-status                   which Macs are up, and what they are doing

TestFlight reaches the phone anywhere, so no laptop has to be awake. wisp builds,
in 4 to 5 minutes; a build waits its turn behind a test run. Only when wisp's
runner is offline does a GitHub Mac build instead: those are often not to be had
(5 of 11 builds in December 2026 waited over five minutes, two never got one).

Nothing is built for TestFlight until the iOS tests workflow (ios-tests.yml) passed on the commit. wisp runs both,
one at a time, so the wait costs little: the build would queue behind the tests anyway.

A build being published is not a build on the phone, and that difference has
fooled agents before, so each step is read from the system that knows it and none
is inferred from the one before:

  Tested     the commit's "iOS tests" run passed, or skipped the tests because the app
             did not change since a commit that passed
  Available  a finished TestFlight run whose commit contains this one
  Installed  the phone has reported this build (nothing else can see an install)
  Running    the phone's newest report to the Runtime Host contains this commit

Commits coalesce. A run that already contains the commit is followed rather than
repeated, and GitHub keeps one run going and one waiting, so a newer commit
replaces the waiting one and carries the older with it. Two runs of one commit are
harmless: the second finds the build uploaded and only publishes it.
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
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
REPO = "cipher982/longhouse"
WORKFLOW = "ios-testflight.yml"
MACHINE_DIR = Path.home() / ".longhouse" / "machine"
# Every agent shares one GitHub request budget; a build takes about ten minutes.
POLL_SECONDS = 45
DEADLINE_SECONDS = 90 * 60
MAX_DISPATCHES = 3
GITHUB_MAC, WISP = "macos-26", "wisp"
TITLES = {"TestFlight": "internal", "Public TestFlight": "public", "Dry run": "dry"}


class ShipError(RuntimeError):
    pass


def sh(*args: str) -> str:
    done = subprocess.run(args, cwd=ROOT, capture_output=True, text=True, check=False)
    if done.returncode != 0:
        raise ShipError(f"{' '.join(args[:4])} failed: {done.stderr.strip()[:400]}")
    return done.stdout.strip()


def contains(newer: str, older: str) -> bool:
    """Whether commit `newer` includes commit `older`. Another agent may have landed either since the last fetch."""

    def ask() -> int:
        return subprocess.run(["git", "merge-base", "--is-ancestor", older, newer], cwd=ROOT, capture_output=True, check=False).returncode

    if (code := ask()) > 1:
        sh("git", "fetch", "-q", "origin", "main")
        code = ask()
    return code == 0


@dataclass(frozen=True)
class Run:
    id: int
    sha: str
    status: str
    conclusion: str
    url: str
    kind: str = "internal"

    @property
    def active(self) -> bool:
        return self.status != "completed"

    @property
    def published(self) -> bool:
        return self.conclusion == "success" and self.kind != "dry"

    def serves(self, sha: str, kind: str) -> bool:
        """Whether this run's success is what a `kind` ship of `sha` wants. A public build reaches the internal group too."""
        return self.kind in {"internal": ("internal", "public")}.get(kind, (kind,)) and contains(self.sha, sha)


def parse_runs(payload: list[dict]) -> list[Run]:
    """TestFlight runs, newest first. The title says what a run publishes."""
    runs = []
    for row in payload:
        title = re.fullmatch(r"(.+) ([0-9a-f]{40})", row["displayTitle"])
        if title and title[1] in TITLES:
            runs.append(Run(row["databaseId"], title[2], row["status"], row.get("conclusion") or "", row["url"], TITLES[title[1]]))
    return runs


def testflight_runs() -> list[Run]:
    fields = "databaseId,displayTitle,status,conclusion,url"
    return parse_runs(json.loads(sh("gh", "run", "list", "-R", REPO, "-w", WORKFLOW, "--limit", "30", "--json", fields)))


def published_run(runs: list[Run], sha: str) -> Run | None:
    return next((run for run in runs if run.published and contains(run.sha, sha)), None)


def active_run(runs: list[Run], sha: str) -> Run | None:
    return next((run for run in runs if run.active and run.serves(sha, "internal")), None)


def tested(sha: str) -> tuple[str, str]:
    """What the iOS tests workflow says about the app in `sha`: "passed", "failed", "running", or "untested" while no run is testing it.

    Its newest run of the commit answers: a cancelled or failed run before it says nothing any more. A main run skips
    the tests when nothing it covers changed since the newest green main commit (scripts/ci/last_green_main.py), so
    skipped means this same app already passed, but only if the job that compares the paths finished.
    """
    rows = json.loads(
        sh("gh", "api", f"repos/{REPO}/commits/{sha}/check-runs?per_page=100", "--jq", '[.check_runs[]|select(.name|startswith("iOS tests") or . == "iOS changed paths")|{name,status,conclusion,html_url,suite:.check_suite.id}]')
    )
    newest = max((row["suite"] for row in rows), default=None)
    rows = [row for row in rows if row["suite"] == newest]
    paths = next((row for row in rows if row["name"] == "iOS changed paths"), None)
    rows = [row for row in rows if row is not paths]
    if paths and paths["status"] != "completed":
        return "running", paths["html_url"]
    if paths and paths["conclusion"] != "success":
        return ("untested" if paths["conclusion"] == "cancelled" else "failed"), f"iOS changed paths {paths['conclusion']}: {paths['html_url']}"
    if not rows:
        return "untested", "CI has not reached this commit's iOS tests"
    if unfinished := next((row for row in rows if row["status"] != "completed"), None):
        return "running", unfinished["html_url"]
    if bad := next((row for row in rows if row["conclusion"] not in ("success", "skipped")), None):
        # A cancelled run says nothing about the app.
        return ("untested" if bad["conclusion"] == "cancelled" else "failed"), f"{bad['conclusion']}: {bad['html_url']}"
    if ran := next((row for row in rows if row["conclusion"] == "success"), None):
        return "passed", ran["html_url"]
    return "passed", "nothing in the app changed since the last commit that passed"


def wait_for_tests(sha: str) -> str:
    """The commit to ship once CI proved its app: `sha`, or a newer one on main when CI dropped `sha` for it.

    TestFlight reaches people, so an unproven commit does not go there. CI tests only the newest of the commits that
    wait for it, and that one contains the others.
    """
    said, deadline = "", time.monotonic() + DEADLINE_SECONDS
    while time.monotonic() < deadline:
        state, note = tested(sha)
        if state == "passed":
            print(f"ios-ship: iOS tests passed: {note}", flush=True)
            return sha
        if state == "failed":
            raise ShipError(f"not shipping {sha[:10]}, its iOS tests failed: {note}")
        if state == "untested":
            sh("git", "fetch", "-q", "origin", "main")
            newest = sh("git", "rev-parse", "origin/main")
            if newest != sha and contains(newest, sha):
                print(f"ios-ship: {sha[:10]} is untested ({note}); main moved on, so this ships {newest[:10]}, which contains it", flush=True)
                sha = newest
                continue
        # The tests run nowhere but wisp, so its state is the other half of the answer.
        note = f"{state}: {note}; wisp's runner is {wisp_runner()}"
        if note != said:
            print(f"ios-ship: waiting for the iOS tests: {note}", flush=True)
            said = note
        time.sleep(POLL_SECONDS)
    raise ShipError(f"no iOS test result after {DEADLINE_SECONDS // 60} minutes ({said})")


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

    state, note = tested(sha)
    line("Tested", {"passed": True, "failed": False}.get(state), note if state == "passed" else f"{state}: {note}")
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


def jobs_of(run_id: int) -> list[dict]:
    return json.loads(sh("gh", "api", f"repos/{REPO}/actions/runs/{run_id}/jobs?per_page=100", "--jq", ".jobs"))


def wisp_runner() -> str:
    """`idle`, `busy`, `offline`, or why that could not be read. GitHub hands out the jobs, so GitHub is asked."""
    jq = f'.runners[]|select(.name=="{WISP}")|if .status!="online" then "offline" elif .busy then "busy" else "idle" end'
    try:
        return sh("gh", "api", "--paginate", f"repos/{REPO}/actions/runners?per_page=100", "--jq", jq) or "offline"
    except ShipError as exc:
        return f"unreadable ({exc})"


def dispatch(sha: str, kind: str = "internal", whats_new: str = "") -> str:
    """Start a run and return the Mac it asks for."""
    mac = GITHUB_MAC if wisp_runner() == "offline" else WISP
    before = {run.id for run in testflight_runs()}
    inputs = {"source_sha": sha, "mac": mac, "whats_new": whats_new}
    inputs |= {"internal_only": str(kind != "public").lower(), "dry_run": str(kind == "dry").lower()}
    sh("gh", "workflow", "run", WORKFLOW, "-R", REPO, "--ref", "main", *(arg for key, value in inputs.items() for arg in ("-f", f"{key}={value}")))
    for _ in range(12):
        time.sleep(10)
        if any(run.id not in before and run.serves(sha, kind) for run in testflight_runs()):
            return mac
    raise ShipError("dispatched, but no run appeared within two minutes")


def why_queued(run: Run) -> str:
    """What a queued run waits for. One stranded on a wisp that went offline is cancelled, and ship() starts another."""
    asked = {label for job in jobs_of(run.id) if job["status"] == "queued" for label in job["labels"]}
    if GITHUB_MAC in asked:
        return "waiting for a GitHub Mac, because wisp's runner was offline"
    if WISP not in asked:
        return "starting"
    if (state := wisp_runner()) != "offline":
        return f"waiting for its turn on wisp, whose runner is {state}"
    try:
        sh("gh", "run", "cancel", str(run.id), "-R", REPO)
    except ShipError:
        pass  # it started or ended meanwhile; the next listing says which
    return "wisp's runner went offline; moving to a GitHub Mac"


def why_failed(run: Run) -> str:
    if any(job["conclusion"] in ("cancelled", "failure") and not job["runner_name"] for job in jobs_of(run.id)):
        return f"GitHub had no Mac free, and wisp's runner was offline: {run.url}"
    return f"the TestFlight run ended {run.conclusion}: {run.url}"


def ship(sha: str, kind: str = "internal", whats_new: str = "") -> None:
    """Return once a finished run serves `sha`."""
    runs = testflight_runs()
    # A run that failed before now says nothing about this ship. A dry run or a tester note asks for a run of its own.
    newest = max((run.id for run in runs), default=0)
    own = kind == "dry" or bool(whats_new)
    said, dispatched = "", 0
    deadline = time.monotonic() + DEADLINE_SECONDS
    while time.monotonic() < deadline:
        serving = [run for run in runs if run.serves(sha, kind) and (run.id > newest or not own)]
        if done := next((run for run in serving if run.conclusion == "success"), None):
            print(f"ios-ship: done: {done.url}")
            return
        going = next((run for run in serving if run.active), None)
        if going:
            note = f"following {going.url}"
            if going.status == "queued":
                note += f", {why_queued(going)}"
            if note != said:
                print(f"ios-ship: {note}", flush=True)
                said = note
            time.sleep(POLL_SECONDS)
        else:
            # A run that was cancelled was moved off a Mac that went away, or replaced by a commit without this one.
            ended = next((run for run in serving if run.id > newest and run.conclusion != "cancelled"), None)
            if ended:
                raise ShipError(why_failed(ended))
            if dispatched == MAX_DISPATCHES:
                raise ShipError(f"{dispatched} runs were cancelled; see https://github.com/{REPO}/actions/workflows/{WORKFLOW}")
            mac = dispatch(sha, kind, whats_new)
            dispatched += 1
            print(f"ios-ship: building on {mac}", flush=True)
        runs = testflight_runs()
    raise ShipError(f"no build after {DEADLINE_SECONDS // 60} minutes")


def mac_status() -> None:
    """What each Mac is doing now, so nobody has to guess."""
    probe = "uptime; lockf -kst 0 /tmp/longhouse-bench.lock true && echo 'bench lock free' || echo 'bench lock held: a test or build is running'"
    seen = subprocess.run(["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=8", WISP, probe], capture_output=True, text=True, check=False)
    said = " | ".join(line.strip() for line in seen.stdout.splitlines()) or f"no answer over ssh: {seen.stderr.strip()[:200]}"
    print(f"wisp     runner {wisp_runner()}\n         {said}")
    waiting = []
    for status in ("queued", "in_progress"):
        for run_id in json.loads(sh("gh", "run", "list", "-R", REPO, "--status", status, "--limit", "20", "--json", "databaseId", "--jq", "[.[].databaseId]")):
            waiting += [job for job in jobs_of(run_id) if job["status"] == "queued" and any(label.startswith("macos-") for label in job["labels"])]
    print(f"GitHub   {len(waiting)} job(s) waiting for a Mac" + "".join(f"\n         {job['name']}, since {job['created_at']}: {job['html_url']}" for job in waiting))
    print("cinder   David's laptop, never part of shipping")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("command", choices=("ship", "status", "macs"))
    parser.add_argument("sha", nargs="?", default="origin/main")
    what = parser.add_mutually_exclusive_group()
    what.add_argument("--public", dest="kind", action="store_const", const="public", default="internal", help="the public beta too, with Apple's review")
    what.add_argument("--dry-run", dest="kind", action="store_const", const="dry", help="archive and sign only; upload nothing")
    parser.add_argument("--whats-new", default="", help="note for testers (default: the commit subject)")
    args = parser.parse_args(argv)
    try:
        if args.command == "macs":
            mac_status()
            return 0
        sh("git", "fetch", "-q", "origin", "main")
        sha = sh("git", "rev-parse", "--verify", f"{args.sha}^{{commit}}")
        if args.command == "ship":
            if not contains("origin/main", sha):
                raise ShipError(f"{sha} is not on main; land it first")
            if args.kind != "dry":
                sha = wait_for_tests(sha)
            ship(sha, args.kind, args.whats_new)
        report(sha)
    except ShipError as exc:
        print(f"ios-ship: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
