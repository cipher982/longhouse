#!/usr/bin/env python3
"""Name the first failing commit of a red main CI run and who pushed it. Runs as the last job of a failed main run.

Main CI drops queued runs for newer pushes, so the run that fails is often not the run of the commit that broke it.
This walks this workflow's main push runs back from the failed one to the newest green one, takes the oldest red run
in that streak as the first failing SHA, and lists every commit from the green SHA to it (the suspects) with the
author and the Longhouse session that shipped it (`make ship` registers refs/ship/<sha>/<session>/...). Output goes
to the job summary and stdout; the SHA is also written to $GITHUB_OUTPUT as `first_failing_sha`. The Sauron ship
watch and the CI fixer read the run itself; this is the line a human or fixer reads first. Never fails the step.
"""

from __future__ import annotations

import json
import os
import sys
import urllib.request
from collections.abc import Callable

Fetch = Callable[[str], dict]


def _get(url: str) -> dict:
    request = urllib.request.Request(
        url,
        headers={
            "Authorization": f"Bearer {os.environ['GH_TOKEN']}",
            "Accept": "application/vnd.github+json",
            "X-GitHub-Api-Version": "2022-11-28",
        },
    )
    with urllib.request.urlopen(request, timeout=20) as response:
        return json.loads(response.read())


def red_streak(runs: list[dict], this_run_id: int) -> tuple[list[dict], str | None]:
    """Runs newest first -> (red runs from this one back to the green one, oldest first; the green sha)."""
    ordered = sorted(runs, key=lambda r: int(r["run_number"]), reverse=True)
    ids = [r["id"] for r in ordered]
    if this_run_id not in ids:
        return [], None
    streak: list[dict] = []
    for run in ordered[ids.index(this_run_id):]:
        if run.get("conclusion") == "success":
            return list(reversed(streak)), str(run["head_sha"])
        if run.get("conclusion") == "failure" or run["id"] == this_run_id:
            streak.append(run)
        # cancelled and in-progress runs say nothing; their commits are suspects through the range
    return list(reversed(streak)), None


def session_of(refs: list[dict]) -> str:
    for ref in refs:
        parts = str(ref.get("ref", "")).split("/")  # refs/ship/<sha>/<session>/<pushed>/<deadline>
        if len(parts) >= 5 and parts[1] == "ship" and parts[3] != "none":
            return parts[3]
    return "unknown (not pushed with make ship, or no session id)"


def build(fetch: Fetch, api: str, repo: str, run_id: int) -> tuple[str, str | None]:
    this_run = fetch(f"{api}/repos/{repo}/actions/runs/{run_id}")
    listed = fetch(
        f"{api}/repos/{repo}/actions/workflows/{this_run['workflow_id']}/runs?branch=main&event=push&per_page=40"
    )
    streak, green = red_streak(listed.get("workflow_runs", []), run_id)
    first = streak[0] if streak else this_run
    first_sha = str(first["head_sha"])
    jobs = fetch(f"{api}/repos/{repo}/actions/runs/{run_id}/jobs?per_page=100").get("jobs", [])
    failed = [j["name"] for j in jobs if j.get("conclusion") == "failure"]
    lines = [
        "### Main CI is red",
        f"- First failing commit: `{first_sha}` ({first.get('html_url')})",
        f"- This run: `{this_run['head_sha']}` ({this_run.get('html_url')}); failed jobs: {', '.join(failed) or 'unknown'}",
        f"- Last green main commit: `{green}`" if green else "- No green main run in the last 40: suspects are unbounded",
    ]
    if green:
        commits = fetch(f"{api}/repos/{repo}/compare/{green}...{first_sha}").get("commits", [])
        lines.append(f"- Suspects ({len(commits)} commit(s), oldest first; the last one is the first failing commit):")
        for c in commits[-15:]:
            refs = fetch(f"{api}/repos/{repo}/git/matching-refs/ship/{c['sha']}")
            refs = refs if isinstance(refs, list) else []
            subject = str(c["commit"]["message"]).splitlines()[0][:100]
            lines.append(f"  - `{c['sha'][:12]}` {subject} (author {c['commit']['author']['name']}, session {session_of(refs)})")
    return "\n".join(lines) + "\n", first_sha


def main(fetch: Fetch = _get) -> int:
    api = os.environ.get("GITHUB_API_URL", "https://api.github.com")
    try:
        text, sha = build(fetch, api, os.environ["GITHUB_REPOSITORY"], int(os.environ["GITHUB_RUN_ID"]))
    except Exception as error:  # noqa: BLE001 - attribution is a courtesy, the run is already red
        print(f"attribution failed: {error}", file=sys.stderr)
        return 0
    print(text)
    if os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as out:
            out.write(text)
    if sha and os.environ.get("GITHUB_OUTPUT"):
        with open(os.environ["GITHUB_OUTPUT"], "a") as out:
            out.write(f"first_failing_sha={sha}\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
