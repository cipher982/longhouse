#!/usr/bin/env python3
"""Print the commit a development machine should run, given the one its Runtime Host serves.

  dogfood_target.py --served SHA [--current SHA]

Release restarts the host only when its image changes, so an engine-only commit never becomes the served one. The
answer is therefore the newest main commit that passed CI and builds the same host image as the served commit
(release_plan.runtime_inputs, the test Release itself applies). Engine and server then still come from the same
source: a commit that changes the server is followed only once the host serves it.

--current is what an earlier look chose for the same served commit. The answer never goes behind it, so a CI rerun or
a failed lookup cannot downgrade a machine. Without a CI answer it prints --current, or else the served commit.
"""

from __future__ import annotations

import argparse
import sys
from bisect import bisect_left
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import cut_release  # noqa: E402
import release_plan  # noqa: E402

TIP = "origin/main"


def green_commits() -> set[str]:
    """Main's most recent commits with a passing CI run: one request, whatever the number of commits."""
    runs = release_plan.gh_json(
        "api", f"repos/{release_plan.REPO}/actions/workflows/{release_plan.CI_WORKFLOW}/runs?branch=main&status=success&per_page=100")
    return {run["head_sha"] for run in (runs or {}).get("workflow_runs") or []}


def target(served: str, current: str = "") -> str:
    floor = current or served
    # Nothing a machine installs changed since: no reason to ask GitHub.
    if not any(map(cut_release.is_refresh_input, cut_release.shipped_changes(floor, TIP, release_plan.ROOT))):
        return floor
    newer = release_plan.paths.git(release_plan.ROOT, "rev-list", "--reverse", f"{floor}..{TIP}").split()
    green = green_commits()
    candidates = [sha for sha in newer if sha in green]
    # runtime_changed reads every commit of its range, so once true it stays true for later commits.
    same_host = bisect_left(candidates, True, key=lambda sha: release_plan.runtime_changed(served, sha))
    return candidates[same_host - 1] if same_host else floor


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--served", required=True)
    parser.add_argument("--current", default="")
    args = parser.parse_args(argv)
    try:
        answer = target(args.served, args.current)
    except Exception as exc:  # noqa: BLE001 - a machine keeps following the host whatever breaks here
        answer = args.current or args.served
        print(f"cannot look for a newer tested commit ({exc}); staying on {answer[:10]}", file=sys.stderr)
    print(answer)
    return 0


if __name__ == "__main__":
    sys.exit(main())
