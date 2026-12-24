#!/usr/bin/env python3
"""Move the customers' server to the newest commit that is safe for them (.github/workflows/deploy-customers.yml).

  deploy_customers.py [--sha SHA] [--dry-run]

Release moves the canary and dogfood on every push and never the customers. This runs nightly and takes the newest
commit of main, newer than the one the customers run, that has all of:

  - a deployment to dogfood that succeeded at least a day ago, with dogfood still on it or on a later commit
    (the control plane refuses anything less by itself);
  - green CI on it or on a later commit (a push drops the CI run of the commit before it);
  - a passed canary deploy and smoke;
  - no failed Hosted Live QA or engine compatibility since the commit the customers run. Release runs those two only
    when a push touches what they cover, so the last result before the commit is the one that speaks for it.

Nothing ready is the normal case and exits 0. With --sha only that commit is considered, and not ready exits 1.
A bad image is undone by the control plane; to put an older one back by hand use server_deploy.py --rollback.
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from pathlib import Path
from typing import Any
from typing import Callable

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ci_receipts  # noqa: E402
import control_plane_api as control_plane  # noqa: E402
import release_plan as plan  # noqa: E402
import server_deploy  # noqa: E402

RELEASE_WORKFLOW_PATH = ".github/workflows/release.yml"
SOAK = timedelta(hours=24)
MAX_COMMITS = 200


def running_sha(server: dict[str, Any], deployments: list[dict[str, Any]]) -> str | None:
    """The commit a server's image was built from (deployments newest first), None when no deployment says."""
    return next((d["source_sha"] for d in deployments if d["image"] == server["image"] and d["source_sha"]), None)


def verdict(kind: str, sha: str, *, store: Any, github: Callable[..., Any]) -> str | None:
    """What the newest `kind` receipt of `sha` says. Only one stamped by a Release run of this repository counts: the
    object store cannot vouch for who wrote an object (ci_receipts.py)."""
    for receipt in store.instances(kind, sha):  # newest first
        run = github("api", f"repos/{plan.REPO}/actions/runs/{receipt.run_id}") or {}
        if run.get("path") == RELEASE_WORKFLOW_PATH and (run.get("repository") or {}).get("full_name") == plan.REPO:
            body = receipt.json("receipt.json")
            return body.get("verdict") or body.get("result")
    return None


class Evidence:
    """Everything the choice reads, so a test can stand in for all of it."""

    def __init__(self, *, commits: list[str], dogfood: list[dict[str, Any]], dogfood_sha: str | None, now: datetime,
                 verdict: Callable[[str, str], str | None], ci_state: Callable[[str], str],
                 is_ancestor: Callable[[str, str], bool]) -> None:
        self.commits = commits  # newest first, down to but without the commit the customers run
        self.dogfood = dogfood
        self.dogfood_sha = dogfood_sha
        self.now = now
        self.verdict = verdict
        self.is_ancestor = is_ancestor
        self._ci_state = ci_state
        self._green_from: int | None = None

    def ci_green(self, index: int) -> bool:
        if self._green_from is None:
            self._green_from = next((i for i, sha in enumerate(self.commits) if self._ci_state(sha) == "success"), len(self.commits))
        return self._green_from <= index

    def soaked(self, sha: str) -> dict[str, Any] | None:
        """The dogfood deployment that put `sha` there a day or more ago."""
        for deployment in self.dogfood:
            if deployment["source_sha"] == sha and deployment["status"] == "succeeded":
                finished = datetime.fromisoformat(deployment["finished_at"].replace("Z", "+00:00"))
                if self.now - (finished if finished.tzinfo else finished.replace(tzinfo=timezone.utc)) >= SOAK:
                    return deployment
        return None

    def why_not(self, index: int) -> str | None:
        """The first reason the commit may not go to customers, cheapest question first."""
        sha = self.commits[index]
        if self.soaked(sha) is None:
            return "it has not run on dogfood for a day"
        if self.dogfood_sha is None or (sha != self.dogfood_sha and not self.is_ancestor(sha, self.dogfood_sha)):
            return "dogfood no longer runs it or a later commit"
        if not self.ci_green(index):
            return "no green CI on it or a later commit"
        if (canary := self.verdict("canary", sha)) != "passed":
            return f"its canary deploy and smoke: {canary or 'no receipt'}"
        for kind in ("hosted-qa", "engine-compat"):
            results = (self.verdict(kind, older) for older in self.commits[index:])
            # A superseded or skipped run says nothing either way.
            if next((result for result in results if result in ("passed", "failed")), None) == "failed":
                return f"the last {kind} result up to it failed"
        return None


def choose(evidence: Evidence, only: str | None = None) -> tuple[str | None, list[str]]:
    """(the commit to deploy, why each newer one was passed over)."""
    notes = []
    for index, sha in enumerate(evidence.commits):
        if only and sha != only:
            continue
        reason = evidence.why_not(index)
        if reason is None:
            return sha, notes
        notes.append(f"{sha[:12]}: {reason}")
    return None, notes


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--sha")
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args(argv)
    only = plan.paths.resolve(plan.ROOT, args.sha) if args.sha else None
    customers = control_plane.get("/api/servers/customers")
    current = running_sha(customers, control_plane.get("/api/servers/customers/deployments?limit=200"))
    dogfood = control_plane.get("/api/servers/dogfood/deployments?limit=200")
    revisions = f"{current}..origin/main" if current else "origin/main"
    commits = subprocess.run(
        ["git", "-C", str(plan.ROOT), "rev-list", "--first-parent", f"-n{MAX_COMMITS}", revisions],
        capture_output=True, text=True, check=True,
    ).stdout.split()
    store = ci_receipts.store_from_environment()
    evidence = Evidence(
        commits=commits, dogfood=dogfood, dogfood_sha=running_sha(control_plane.get("/api/servers/dogfood"), dogfood),
        now=datetime.now(timezone.utc), verdict=lambda kind, sha: verdict(kind, sha, store=store, github=plan.gh_json),
        ci_state=plan.ci_state, is_ancestor=plan.is_ancestor,
    )
    sha, notes = choose(evidence, only)
    print(f"customers run {current or 'an image no deployment names'}")
    for note in notes:
        print(f"  passed over {note}")
    if sha is None:
        print(f"{only} is not ready, or not newer than what customers run" if only else "no newer commit is ready")
        return 1 if only else 0
    # Unknown is treated as changed: copying the databases first costs a moment, not copying them can cost the data.
    schema = plan.paths.schema_changes(plan.ROOT, current, sha) if current else ["the running commit is unknown"]
    print(f"{'would move' if args.dry_run else 'moving'} customers to {sha}" + (f"; copies databases first ({'; '.join(schema)})" if schema else ""), flush=True)
    if not args.dry_run:
        server_deploy.deploy("customers", image=evidence.soaked(sha)["image"], sha=sha, schema_affecting=bool(schema),
                             reason=f"customers move to {sha[:12]} (run {os.environ.get('GITHUB_RUN_ID', 'by hand')})")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (control_plane.ControlPlaneError, ci_receipts.ReceiptError, RuntimeError, OSError, subprocess.CalledProcessError) as exc:
        print(f"deploy_customers: {type(exc).__name__}: {exc}", file=sys.stderr)
        sys.exit(1)
