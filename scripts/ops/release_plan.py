#!/usr/bin/env python3
"""Decisions for the Release workflow (.github/workflows/release.yml).

  release_plan.py plan --sha SHA [--dogfood] [--rollback] [--schema-now --schema-now-confirm YYYY-MM-DD] [--wait-ci SECONDS] [--settle SECONDS]
  release_plan.py window-dispatch
  release_plan.py terminal-truth --commit COMMIT [--wait SECONDS]

`plan` decides, for one exact commit, whether a release has anything to do and which gates apply. It reads
what dogfood serves right now (and, for a gated range, whether CI is green for SHA), writes `key=value` lines to
$GITHUB_OUTPUT and prints JSON including runtime_inputs (the matched paths, when compared):

  deploy      true when the runtime image must be built and deployed; false when there is nothing to do
  reason      one line saying why
  gated       true when dogfood waits for green CI, the canary, Hosted Live QA (when sensitive) and Terminal Truth:
              served..SHA changes what dogfood's database holds (dogfood-sensitive-paths.toml schema_paths, or a
              catalogd `*_GENERATION` marker), or this is a rollback. False: dogfood deploys at once, and CI, the
              canary, QA and Terminal Truth qualify the commit beside it, gating nothing.
  hold        true when a schema range is green but waits for the quiet window (below): the canary and QA still run, the
              schema lane does not, and the run summary says so
  window      the quiet window in force, for the summary
  schema      why the range is gated by schema (semicolon-separated), empty otherwise
  sensitive   true when served..SHA touches a path in dogfood-sensitive-paths.toml: Hosted Live QA runs (it gates
              dogfood only in a gated range)
  tt_commit   the newest served..SHA commit that touches a live-preview path; its Terminal Truth verdict gates a
              gated range's dogfood (empty: none required)
  served      the commit dogfood serves

Without --dogfood the release is canary-only and needs green CI: deploy is true, no gate applies.
--wait-ci waits up to SECONDS for CI on SHA to go green when the range is gated (a push-triggered release); a
failed CI run ends the wait at once.

--settle (push-triggered releases only) holds a release that would deploy for up to SECONDS and ends it as
"superseded" the moment a newer main commit has a Release run of its own: that run diffs from what dogfood serves,
so it carries this commit, and a burst of pushes becomes one deploy and one restart. Manual dispatch and rollback
never settle. If the lookup fails the release goes ahead.

Exit 0 on a decision (including "nothing to do"), 1 when it could not decide (dogfood unreadable, a lookup failed):
a red run is worth a look, a skipped deploy is not.

`terminal-truth` is the dogfood gate. Exit 0: COMMIT has a passing `longhouse/terminal-truth` status posted by
GitHub Actions, or a later main commit that contains it has one (terminal_truth_cover.py). Exit 4: still missing
or pending after --wait. Exit 5: failed, errored, or not posted by Actions; a failed verdict is never overridden.
Terminal Truth runs beside CI and takes about as long, so the release waits here instead of being re-triggered.

Quiet window. A schema deploy stops david010 for as long as the recovery point and migration take, so it never starts
by itself during working hours: a push-triggered or by-hand release of a schema range outside the window
(DOGFOOD_SCHEMA_WINDOW, default "02:00-06:00 America/Chicago"; "always" turns the rule off) sets hold=true and the
schema lane stays out of it. The `window-dispatch` command, run on a schedule by schema-window.yml, dispatches the
release for main's head once the window is open (and at least an hour of it is left). `--schema-now` (the
`schema_now` workflow input) is the explicit manual override, used only on David's request: it also needs
`--schema-now-confirm` (the `schema_now_confirm` input) equal to today's UTC date, or Plan fails; rollback ignores the window. Fast-lane ranges never wait.

Dogfood holds irreplaceable history, so these gates are the contract the deploy keeps:
  - never move dogfood sideways or backwards (rollback is explicit: --rollback, which always takes the gated lane
    and also allows redeploying the served commit);
  - a range that changes what dogfood's database holds waits for green CI and the canary (and QA and Terminal
    Truth where they apply): swapping the image back does not undo a migration;
  - every other range deploys at once. The control plane rolls back an image that fails readiness, and the
    image swap undoes everything else.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import time
import urllib.request
from datetime import datetime, timedelta, timezone
from pathlib import Path
from zoneinfo import ZoneInfo

sys.path.insert(0, str(Path(__file__).resolve().parent))
import dogfood_sensitive_paths as paths  # noqa: E402
import normalizer_closure  # noqa: E402
from release_inputs import web_input  # noqa: E402
import terminal_truth_cover as cover  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
REPO = os.environ.get("GITHUB_REPOSITORY", "cipher982/longhouse")
DOGFOOD = os.environ.get("SUBDOMAIN") or os.environ.get("LONGHOUSE_DEFAULT_SUBDOMAIN") or "david010"
HEALTH_URL = os.environ.get("DOGFOOD_HEALTH_URL") or f"https://{DOGFOOD}.longhouse.ai/api/health"
CI_WORKFLOW = "contract-first-ci.yml"
FILTERS = ROOT / ".github" / "path-filters.yml"
SHA_RE = re.compile(r"^[0-9a-f]{40}$")
CONTEXT = cover.CONTEXT
WAITING, REFUSED = 4, 5


SCHEMA_WINDOW_DEFAULT = "02:00-06:00 America/Chicago"
WINDOW_RE = re.compile(r"^\s*(\d{1,2}):(\d{2})\s*-\s*(\d{1,2}):(\d{2})\s+(\S+)\s*$")


def parse_window(spec: str | None) -> tuple[int, int, ZoneInfo] | None:
    """(start minute, end minute, zone) of "HH:MM-HH:MM Zone"; None for "always". A window may wrap midnight."""
    spec = (spec or "").strip() or SCHEMA_WINDOW_DEFAULT
    if spec.lower() in {"always", "off", "none"}:
        return None
    match = WINDOW_RE.match(spec)
    if not match:
        raise ValueError(f"DOGFOOD_SCHEMA_WINDOW must look like '02:00-06:00 America/Chicago' or 'always', got {spec!r}")
    h1, m1, h2, m2, zone = match.groups()
    start, end = int(h1) * 60 + int(m1), int(h2) * 60 + int(m2)
    if not (0 <= start < 1440 and 0 <= end < 1440) or start == end:
        raise ValueError(f"DOGFOOD_SCHEMA_WINDOW has an empty or invalid range: {spec!r}")
    return start, end, ZoneInfo(zone)


def window_open(spec: str | None = None, now: datetime | None = None, margin_minutes: int = 0) -> bool:
    """True when `now` is inside the window with at least `margin_minutes` of it left."""
    window = parse_window(os.environ.get("DOGFOOD_SCHEMA_WINDOW") if spec is None else spec)
    if window is None:
        return True
    start, end, zone = window
    local = (now or datetime.now(timezone.utc)).astimezone(zone)
    minute = local.hour * 60 + local.minute
    left = (end - minute) % 1440
    inside = (minute - start) % 1440 < (end - start) % 1440
    return inside and left >= margin_minutes


def window_text(spec: str | None = None) -> str:
    spec = os.environ.get("DOGFOOD_SCHEMA_WINDOW") if spec is None else spec
    return (spec or "").strip() or SCHEMA_WINDOW_DEFAULT


def log(message: str) -> None:
    print(f"release-plan: {message}", file=sys.stderr, flush=True)


# Every gh_json call is a read. A dropped connection or a GitHub 5xx is retried; Release 47988024270 failed Plan on
# one "error connecting to api.github.com" while a schema range waited for CI.
_GH_TRANSIENT = re.compile(r"error connecting|connection (reset|refused)|timed? ?out|timeout|EOF|HTTP 5\d\d|TLS handshake", re.I)
GH_RETRY_DELAYS = (5, 15, 30, 60)


def gh_json(*args: str):
    for delay in (*GH_RETRY_DELAYS, None):
        proc = subprocess.run(["gh", *args], capture_output=True, text=True)
        if proc.returncode == 0:
            return json.loads(proc.stdout or "null")
        if delay is None or not _GH_TRANSIENT.search(proc.stderr or ""):
            raise RuntimeError(f"gh {' '.join(args[:2])}: {proc.stderr.strip()[:300]}")
        log(f"gh {' '.join(args[:2])}: transient failure ({proc.stderr.strip()[:120]}); retrying in {delay}s")
        time.sleep(delay)


def is_ancestor(older: str, newer: str) -> bool:
    return subprocess.run(["git", "-C", str(ROOT), "merge-base", "--is-ancestor", older, newer], capture_output=True).returncode == 0


def served_commit(url: str = HEALTH_URL) -> str | None:
    try:
        request = urllib.request.Request(url, headers={"User-Agent": "longhouse-release/1"})
        with urllib.request.urlopen(request, timeout=15) as resp:  # noqa: S310 - fixed dogfood health URL
            body = json.load(resp)
    except (OSError, ValueError) as exc:
        log(f"cannot read {url}: {exc}")
        return None
    sha = str(((body or {}).get("build") or {}).get("commit") or "")
    return sha if SHA_RE.match(sha) else None


def runtime_image_globs(filters: Path = FILTERS) -> list[str]:
    """The `runtime_image` list of .github/path-filters.yml: the inputs of the runtime image."""
    globs: list[str] = []
    inside = False
    for line in filters.read_text(encoding="utf-8").splitlines():
        if re.match(r"^runtime_image:\s*$", line):
            inside = True
        elif inside and re.match(r"^\S", line):
            break
        elif inside:
            match = re.match(r"^\s+-\s+['\"]?([^'\"#]+?)['\"]?\s*(?:#.*)?$", line)
            if match:
                globs.append(match.group(1))
    if not globs:
        raise ValueError(f"{filters} has no runtime_image filter")
    return globs


def normalizer_inputs(base: str, head: str) -> set[str] | None:
    """Engine paths that can change the image's normalizer at base or head (normalizer_closure.py), or None when
    they cannot be told: then every engine path counts."""
    try:
        return normalizer_closure.closure(ROOT, base) | normalizer_closure.closure(ROOT, head)
    except normalizer_closure.Unresolvable as exc:
        log(f"cannot read the normalizer's inputs ({exc}); engine changes restart dogfood")
        return None


def runtime_inputs(base: str, head: str) -> list[str]:
    """Files in the whole unserved range that can change the hosted image."""
    patterns = [paths.compile_glob(g) for g in runtime_image_globs()]
    # These server trees are excluded by .dockerignore even though COPY takes server/.
    excluded = ("server/tests/", "server/tests_lite/", "server/zerg/qa/", "server/apscheduler/")
    changed = [
        name for name in paths.changed_paths(ROOT, base, head)
        if any(p.fullmatch(name) for p in patterns)
        and not name.startswith(excluded)
        and (not name.startswith("web/") or web_input(name))
    ]
    if any(name.startswith("engine/") for name in changed):
        inputs = normalizer_inputs(base, head)
        if inputs is not None:
            changed = [name for name in changed if not name.startswith("engine/") or name in inputs]
    return changed


def runtime_changed(base: str, head: str) -> bool:
    return bool(runtime_inputs(base, head))


def newer_release_commit(sha: str) -> str | None:
    """A main commit after `sha` that has a Release run of its own (a bot commit pushed with GITHUB_TOKEN starts none)."""
    subprocess.run(["git", "-C", str(ROOT), "fetch", "--quiet", "origin", "main"], capture_output=True)
    newer = paths.git(ROOT, "rev-list", "--reverse", f"{sha}..origin/main", check=False).split()
    for commit in newer[:50]:
        runs = (gh_json("api", f"repos/{REPO}/actions/workflows/release.yml/runs?head_sha={commit}&event=push&per_page=5")
                or {}).get("workflow_runs") or []
        if any(run.get("conclusion") != "cancelled" for run in runs):
            return commit
    return None


def settle_superseded(sha: str, seconds: int) -> str | None:
    """Wait up to `seconds` for a newer main commit with its own Release run; return it, or None when none came."""
    deadline = time.monotonic() + seconds
    while True:
        try:
            newer = newer_release_commit(sha)
        except RuntimeError as exc:
            log(f"cannot look for a newer push ({exc}); releasing {sha[:12]}")
            return None
        if newer:
            return newer
        if time.monotonic() >= deadline:
            return None
        time.sleep(30)


def ci_green(sha: str) -> bool:
    runs = gh_json("api", f"repos/{REPO}/actions/workflows/{CI_WORKFLOW}/runs?head_sha={sha}&status=success&per_page=5")
    return bool((runs or {}).get("workflow_runs"))


def ci_state(sha: str) -> str:
    """'success' when a CI run on `sha` succeeded, 'failure' when every run on it finished and none succeeded,
    'pending' otherwise (none yet, or still running)."""
    runs = (gh_json("api", f"repos/{REPO}/actions/workflows/{CI_WORKFLOW}/runs?head_sha={sha}&per_page=10")
            or {}).get("workflow_runs") or []
    if any(run.get("conclusion") == "success" for run in runs):
        return "success"
    if runs and all(run.get("status") == "completed" for run in runs):
        return "failure"
    return "pending"


def wait_ci_green(sha: str, wait: int) -> bool:
    deadline = time.monotonic() + wait
    while True:
        state = ci_state(sha)
        if state != "pending":
            return state == "success"
        if time.monotonic() >= deadline:
            return False
        log(f"CI on {sha[:12]} is pending; a gated range waits for it")
        time.sleep(60)


def require_schema_now_confirmation(schema_now: bool, confirm: str, today: str | None = None) -> None:
    """schema_now stops david010 outside the quiet window, so it takes a second input: today's UTC date, typed by hand."""
    if not schema_now:
        return
    today = today or datetime.now(timezone.utc).strftime("%Y-%m-%d")
    if (confirm or "").strip() != today:
        raise ValueError(
            f"schema_now=true needs schema_now_confirm set to today's UTC date ({today}); got {confirm!r}. "
            "schema_now is dispatched only on David's request: it stops david010 outside the quiet window."
        )


def plan(sha: str, dogfood: bool, rollback: bool, wait_ci: int = 0, settle: int = 0, schema_now: bool = False,
         schema_now_confirm: str = "") -> dict:
    require_schema_now_confirmation(schema_now, schema_now_confirm)
    sha = paths.resolve(ROOT, sha)
    result = {"sha": sha, "deploy": "true", "gated": "false", "hold": "false", "schema": "", "sensitive": "false",
              "tt_commit": "", "served": "", "window": window_text()}
    if not dogfood or rollback:
        # By hand: a canary-only release or a rollback takes only green commits.
        if not ci_green(sha):
            return {"sha": sha, "deploy": "false", "reason": f"no green CI run for {sha[:12]}: a release by hand takes only green commits"}
    if not dogfood:
        return {**result, "reason": "canary-only release"}
    served = served_commit()
    if served is None:
        raise RuntimeError(f"cannot read what {DOGFOOD} serves from {HEALTH_URL}; refusing to decide blind")
    result["served"] = served
    if not paths.git(ROOT, "cat-file", "-t", served, check=False).strip():
        subprocess.run(["git", "-C", str(ROOT), "fetch", "--quiet", "origin"], capture_output=True)
    if rollback:  # the explicit operator override: any commit, the served one included (a redeploy); always gated
        return {**result, "gated": "true", "sensitive": "true",
                "reason": f"rollback of {DOGFOOD} from {served[:12]} to {sha[:12]} (canary and QA gated)"}
    if served == sha:
        return {**result, "deploy": "false", "reason": f"{DOGFOOD} already serves {sha[:12]}"}
    if not is_ancestor(served, sha):
        return {**result, "deploy": "false",
                "reason": f"{sha[:12]} does not contain {served[:12]}, which {DOGFOOD} serves; never moves dogfood backwards or sideways"}
    inputs = runtime_inputs(served, sha)
    # The workflow prints the JSON plan. Keep filenames out of GITHUB_OUTPUT.
    result["runtime_inputs"] = inputs
    if not inputs:
        return {**result, "deploy": "false", "no_runtime_change": "true", "reason": f"no runtime input changed in {served[:12]}..{sha[:12]}"}
    if settle:
        newer = settle_superseded(sha, settle)
        if newer:
            return {**result, "deploy": "false",
                    "reason": f"superseded: main has moved to {newer[:12]}, whose release carries {sha[:12]}"}
    sensitive = paths.has_sensitive_paths(ROOT, served, sha)
    tt = paths.newest_live_preview_commit(ROOT, served, sha) or ""
    schema = paths.schema_changes(ROOT, served, sha)
    result.update(sensitive=str(sensitive).lower(), tt_commit=tt)
    if not schema:
        return {**result, "reason": f"{served[:12]}..{sha[:12]} changes the runtime. Dogfood can queue immediately. CI, the "
                                    "canary" + (", Hosted Live QA" if sensitive else "") + " and Terminal Truth run in parallel."}
    result.update(gated="true", schema="; ".join(schema))
    if not wait_ci_green(sha, wait_ci):
        return {**result, "deploy": "false",
                "reason": f"{served[:12]}..{sha[:12]} changes what {DOGFOOD}'s database holds ({result['schema']}) and CI on "
                          f"{sha[:12]} is not green; a schema range deploys only green commits"}
    if not schema_now and not window_open():
        return {**result, "hold": "true",
                "reason": f"{served[:12]}..{sha[:12]} changes what {DOGFOOD}'s database holds ({result['schema']}) and CI is "
                          f"green, but the schema deploy stops {DOGFOOD} and waits for the quiet window "
                          f"({result['window']}); the canary runs now. {paths.schema_pause_note(DOGFOOD)} To deploy it "
                          f"now: release.yml -f sha={sha} -f dogfood=true -f schema_now=true"}
    return {**result, "reason": f"{served[:12]}..{sha[:12]} changes what {DOGFOOD}'s database holds ({result['schema']}): "
                                "dogfood waits for the canary" + (" and Hosted Live QA" if sensitive else "")
                                + f". {paths.schema_pause_note(DOGFOOD)}"}


def prepare_image(sha: str) -> bool:
    """Warm only the newest waiting tip. Release still plans again under its lock."""
    if sha != main_head():
        return False
    served = served_commit()
    return bool(served and served != sha and is_ancestor(served, sha) and runtime_changed(served, sha))


def main_head() -> str:
    subprocess.run(["git", "-C", str(ROOT), "fetch", "--quiet", "origin", "main"], capture_output=True)
    return paths.git(ROOT, "rev-parse", "origin/main").strip()


def window_dispatch() -> dict:
    """Inside the quiet window: dispatch the release of main's head when dogfood is waiting on a schema range."""
    if not window_open(margin_minutes=60):
        return {"dispatched": "false", "reason": f"outside the quiet window ({window_text()}), or under an hour of it left"}
    head = main_head()
    served = served_commit()
    if served is None:
        raise RuntimeError(f"cannot read what {DOGFOOD} serves from {HEALTH_URL}; not dispatching blind")
    if served == head or not is_ancestor(served, head):
        return {"dispatched": "false", "reason": f"{DOGFOOD} serves {served[:12]}; nothing waiting at {head[:12]}"}
    if not runtime_changed(served, head) or not paths.schema_changes(ROOT, served, head):
        return {"dispatched": "false", "reason": "no schema range is waiting (a fast range deploys by itself)"}
    if not ci_green(head):
        return {"dispatched": "false", "reason": f"CI on {head[:12]} is not green"}
    busy = [run for status in ("in_progress", "queued")
            for run in (gh_json("api", f"repos/{REPO}/actions/workflows/release.yml/runs?status={status}&per_page=20")
                        or {}).get("workflow_runs") or []]
    if any(run.get("head_sha") == head or (run.get("display_title") or "").endswith(head) for run in busy):
        return {"dispatched": "false", "reason": f"a Release run for {head[:12]} is already running or queued"}
    proc = subprocess.run(["gh", "workflow", "run", "release.yml", "--repo", REPO, "-f", f"sha={head}", "-f", "dogfood=true"],
                          capture_output=True, text=True)
    if proc.returncode != 0:
        raise RuntimeError(f"gh workflow run release.yml: {proc.stderr.strip()[:300]}")
    return {"dispatched": "true", "reason": f"dispatched the release of {head[:12]} in the quiet window ({window_text()})"}


def terminal_truth_state(commit: str) -> tuple[int, str]:
    """(exit code, message) for one look at the verdict of `commit`.

    Reads the per-status listing, not GitHub's combined-status endpoint: the combined one omits who posted each status, so
    every real status would have read as posted by nobody and been refused (a test fixture's fake `gh` once hid this).
    """
    statuses = gh_json("api", f"repos/{REPO}/commits/{commit}/statuses?per_page=100")
    rows = [s for s in statuses or [] if s.get("context") == CONTEXT]
    row = rows[0] if rows else None  # newest first
    state = (row or {}).get("state", "")
    url = (row or {}).get("target_url") or ""
    if state == "success":
        creator = ((row or {}).get("creator") or {}).get("login") or ""
        if creator != "github-actions[bot]":
            return REFUSED, f"the terminal-truth status on {commit[:12]} was posted by '{creator}', not GitHub Actions"
        return 0, f"terminal-truth: {commit[:12]} passed ({url})"
    if state in ("failure", "error"):
        return REFUSED, f"the terminal-truth status on {commit[:12]} is {state} ({url}): live text regressed on a live-preview change"
    # No status or pending: a later main commit that contains it and passed covers it.
    try:
        runs = gh_json("api", f"repos/{REPO}/actions/workflows/{cover.WORKFLOW}/runs?branch=main&status=success&per_page=30")
        found = cover.covering(str(ROOT), "origin/main", commit, (runs or {}).get("workflow_runs") or [],
                               lambda sha: gh_json("api", f"repos/{REPO}/commits/{sha}/statuses?per_page=30"))
    except (RuntimeError, ValueError) as exc:
        log(f"cover lookup failed: {exc}")
        found = None
    if found:
        return 0, f"terminal-truth: {commit[:12]} has no verdict of its own; {found[0][:12]}, a later main commit that contains it, passed ({found[1]})"
    return WAITING, f"the terminal-truth status on {commit[:12]} is {state or 'missing'}"


def wait_terminal_truth(commit: str, wait: int) -> int:
    deadline = time.monotonic() + wait
    while True:
        code, message = terminal_truth_state(commit)
        print(message, flush=True)
        if code != WAITING or time.monotonic() >= deadline:
            return code
        time.sleep(60)


def emit(result: dict) -> None:
    lines = [f"{key}={value}" for key, value in result.items() if key != "runtime_inputs"]
    target = os.environ.get("GITHUB_OUTPUT")
    if target:
        with open(target, "a", encoding="utf-8") as handle:
            handle.write("\n".join(lines) + "\n")
    print(json.dumps(result, sort_keys=True))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = parser.add_subparsers(dest="command", required=True)
    p = sub.add_parser("plan")
    p.add_argument("--sha", required=True)
    p.add_argument("--dogfood", action="store_true")
    p.add_argument("--rollback", action="store_true")
    p.add_argument("--schema-now", action="store_true", help="deploy a schema range outside the quiet window")
    p.add_argument("--schema-now-confirm", default="", help="today's UTC date, YYYY-MM-DD, required with --schema-now")
    p.add_argument("--wait-ci", type=int, default=0, help="seconds a gated range waits for green CI on SHA")
    # release.yml does not pass this today (a8ff710d66: deploy as soon as the image is built). A 5 minute window did
    # not merge pushes that land 10 to 20 minutes apart (2026-12-06: gaps of 11, 14 and 17 minutes became 4 restarts;
    # 20 minutes would have made them 1), and the wait delayed every lone push. Engine source outside the normalizer's
    # closure restarts nothing either way (normalizer_closure.py), so bursts cost restarts only for runtime inputs.
    p.add_argument("--settle", type=int, default=0, help="seconds a push-triggered release waits for a newer push")
    sub.add_parser("prepare").add_argument("--sha", required=True)
    sub.add_parser("window-dispatch")
    t = sub.add_parser("terminal-truth")
    t.add_argument("--commit", required=True)
    t.add_argument("--wait", type=int, default=0)
    args = parser.parse_args(argv)
    try:
        if args.command == "plan":
            emit(plan(args.sha, args.dogfood, args.rollback, args.wait_ci, args.settle, args.schema_now, args.schema_now_confirm))
            return 0
        if args.command == "prepare":
            emit({"build": str(prepare_image(args.sha)).lower()})
            return 0
        if args.command == "window-dispatch":
            outcome = window_dispatch()
            print(json.dumps(outcome, sort_keys=True))
            return 0
        return wait_terminal_truth(paths.resolve(ROOT, args.commit), args.wait)
    except (RuntimeError, ValueError) as exc:
        log(str(exc))
        return 1


if __name__ == "__main__":
    sys.exit(main())
