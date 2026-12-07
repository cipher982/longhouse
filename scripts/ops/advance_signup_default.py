#!/usr/bin/env python3
"""Keep the production control plane's new-signup default image from lagging (advance-signup-default.yml).

New tenants start on the control plane's default image. Only Promote User Tenants moved it, by hand, so it fell
weeks behind and a stranger's fresh workspace rejected the current engine's uploads. This runs on a schedule and
moves the pointer, with the same POST /api/deployments pointer-only promotion Promote User Tenants ends with, to
the newest commit that is safe for a new user:

  - green CI on that commit or a later one (a push supersedes the CI run of the commit before it);
  - a passed canary deploy and smoke receipt from a Release run;
  - a Hosted Live QA verdict and an engine-compat receipt are not required (Release records them only when a range
    needs them) but when one exists it must have passed;
  - a successful dogfood deployment at least --soak-hours old, with dogfood still serving it or a descendant.

It looks at commits newer than the one the pointer holds and takes the newest that passes. Nothing newer passing is
the normal case and exits 0. It never restarts a tenant. Exit 1 on a refusal from the control plane.

  advance_signup_default.py [--soak-hours 24] [--max-candidates 60] [--dry-run]
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
from datetime import datetime
from pathlib import Path
from typing import Any
from typing import Callable

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ci_receipts  # noqa: E402
import promote_user_tenants as promote  # noqa: E402
import release_plan as plan  # noqa: E402


def green_here_or_later(ci_state: Callable[[str], str]) -> Callable[[str], str]:
    """CI state that counts a green run on a later commit. Called newest commit first, it remembers a success and
    then reports success for every older commit: CI runs for a commit a newer push superseded are dropped, and a
    green main at or after the commit says the commit's content passed."""
    seen_green = False

    def state(sha: str) -> str:
        nonlocal seen_green
        result = ci_state(sha)
        seen_green = seen_green or result == "success"
        return "success" if seen_green else result

    return state


def optional_receipt_problem(kind: str, passed_key: str, passed_value: str, sha: str, *, store: Any, github: Callable[..., Any]) -> str | None:
    receipt = promote.receipt_from_release(kind, sha, store=store, github=github)  # may raise ReceiptUnreadable
    if receipt is not None and (receipt["body"] or {}).get(passed_key) != passed_value:
        return f"the {kind} receipt for {sha[:12]} says {(receipt['body'] or {}).get(passed_key)}"
    return None


def candidate_problems(
    sha: str,
    *,
    soak_hours: float,
    now: datetime,
    store: Any,
    github: Callable[..., Any],
    deployments: list[dict[str, Any]],
    served: str | None,
    is_ancestor: Callable[[str, str], bool],
    ci_state: Callable[[str], str],
) -> list[str]:
    problems: list[str] = []
    if ci_state(sha) != "success":
        problems.append(f"no green CI on {sha[:12]} or any later commit")
    # An incomplete or legacy receipt (ReceiptUnreadable) fails this commit only; a store that is down still raises.
    try:
        canary = promote.receipt_from_release("canary", sha, store=store, github=github)
        if not canary or (canary["body"] or {}).get("verdict") != "passed":
            problems.append(f"no passed canary deploy and smoke receipt for {sha[:12]}")
    except ci_receipts.ReceiptUnreadable as exc:
        problems.append(f"unreadable canary receipt for {sha[:12]}: {exc}")
    for kind, key, value in (("hosted-qa", "verdict", "passed"), ("engine-compat", "result", "passed")):
        try:
            problem = optional_receipt_problem(kind, key, value, sha, store=store, github=github)
        except ci_receipts.ReceiptUnreadable as exc:
            problem = f"unreadable {kind} receipt for {sha[:12]}: {exc}"
        if problem:
            problems.append(problem)
    first, hours = promote.soak_evidence(deployments, sha, now)
    if first is None:
        problems.append(f"dogfood has no successful deployment of {sha[:12]}")
    elif hours < soak_hours:
        problems.append(f"{sha[:12]} has run on dogfood for {hours:.1f} h of {soak_hours:g}")
    if served is None:
        problems.append("cannot read the commit dogfood serves")
    elif served != sha and not is_ancestor(sha, served):
        problems.append(f"dogfood serves {served[:12]}, which does not contain {sha[:12]}")
    return problems


def choose(
    shas_newest_first: list[str],
    *,
    current_sha: str | None,
    is_ancestor: Callable[[str, str], bool],
    check: Callable[[str], list[str]],
) -> tuple[str | None, list[str]]:
    """(the newest commit newer than the pointer's that passes, one line per candidate that did not)."""
    notes: list[str] = []
    for sha in shas_newest_first:
        if current_sha and (sha == current_sha or is_ancestor(sha, current_sha)):
            break  # everything from here down is at or before what the pointer already holds
        problems = check(sha)
        if not problems:
            return sha, notes
        notes.append(f"{sha[:12]}: {'; '.join(problems)}")
    return None, notes


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--soak-hours", type=float, default=promote.DEFAULT_SOAK_HOURS)
    parser.add_argument("--max-candidates", type=int, default=60)
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args(argv)
    os.environ.setdefault("CONTROL_PLANE_URL", os.environ.get("PRODUCTION_CONTROL_PLANE_URL", "https://control.longhouse.ai"))
    os.environ.setdefault("CONTROL_PLANE_ADMIN_TOKEN", os.environ.get("PRODUCTION_CONTROL_PLANE_ADMIN_TOKEN", ""))
    now = promote.utcnow()
    try:
        state = promote.control_plane_get("/api/deployments/new-tenant-default")
        deployments = promote.control_plane_get("/api/deployments?limit=200").get("deployments", [])
        out = subprocess.run(
            ["git", "-C", str(plan.ROOT), "rev-list", "--first-parent", f"-n{args.max_candidates}", "origin/main"],
            capture_output=True, text=True, check=True,
        )
        shas = out.stdout.split()
        store = ci_receipts.store_from_environment()
        served = plan.served_commit()
        ci_state = green_here_or_later(plan.ci_state)
        chosen, notes = choose(
            shas,
            current_sha=state.get("source_sha"),
            is_ancestor=plan.is_ancestor,
            check=lambda sha: candidate_problems(
                sha, soak_hours=args.soak_hours, now=now, store=store, github=plan.gh_json,
                deployments=deployments, served=served, is_ancestor=plan.is_ancestor, ci_state=ci_state,
            ),
        )
        print(f"advance-default: the new-signup default is {state.get('image')} (commit {state.get('source_sha')}); "
              f"admission says {state.get('refused_reason') or 'ok'}")
        for note in notes:
            flag = "::warning::" if "unreadable" in note else ""  # a broken receipt is worth a look, unlike plain "not soaked yet"
            print(f"{flag}advance-default: not eligible {note}")
        if chosen is None:
            print("advance-default: no newer commit is ready; nothing to move")
            return 0
        if args.dry_run:
            print(f"advance-default: would move the default to {chosen}")
            return 0
        run_id = os.environ.get("GITHUB_RUN_ID", "local")
        image = promote.move_default_pointer(
            chosen,
            post=promote.control_plane_post,
            resolve=promote.image_digest,
            run_id=run_id,
            attempt=os.environ.get("GITHUB_RUN_ATTEMPT", "1"),
            run_number=int(os.environ.get("GITHUB_RUN_NUMBER", "1")),
        )
        print(f"advance-default: new signups now start on {image} ({chosen})")
        return 0
    except (promote.Refused, ci_receipts.ReceiptError, RuntimeError, OSError, KeyError, subprocess.CalledProcessError) as exc:
        print(f"advance-default: {type(exc).__name__}: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
