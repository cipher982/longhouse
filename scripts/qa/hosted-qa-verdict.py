#!/usr/bin/env python3
"""Decide a Hosted Live QA verdict: passed, superseded, or failed.

QA runs against a test tenant on the canary control plane's `canary` server, which a release has just moved to the
commit under test. A run takes 6 to 8 minutes and a deployment restarts the server under it, so a run that overlaps
one measured a moving target and says nothing about the commit (19 of 100 runs failed that way before releases were
serialized). The control plane's record of the server's deployments tells the two apart, not timing luck.

    passed      every QA step succeeded and the tenant still serves the verified commit, clean.
    superseded  the server was deployed to during the run. A re-run gets a decisive verdict.
    failed      a QA step failed, or the tenant is dirty or unreadable, and no deployment explains it. Missing
                evidence is never read as a supersession.

Exit 0 for passed and superseded, 1 for failed. Stdlib only.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import time
import urllib.request
from dataclasses import dataclass
from dataclasses import field
from datetime import datetime
from datetime import timezone
from typing import Any
from typing import Callable

SHA_RE = re.compile(r"^[0-9a-f]{40}$")
REQUIRED_STEP = "qa_live"
# Checks that never touch the canary: a failure is the commit's, whatever the canary was doing, so no supersession can
# excuse it.
CANARY_INDEPENDENT = ("cohort_contracts",)


@dataclass
class Verdict:
    verdict: str
    reason: str
    failed_steps: list[str] = field(default_factory=list)
    superseded_by: list[dict[str, Any]] = field(default_factory=list)

    @property
    def ok(self) -> bool:
        return self.verdict in {"passed", "superseded"}


def parse_ts(value: str) -> datetime:
    parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
    return parsed if parsed.tzinfo else parsed.replace(tzinfo=timezone.utc)


def failed_steps(outcomes: dict[str, str]) -> list[str]:
    failed = sorted(name for name, outcome in outcomes.items() if outcome in {"failure", "cancelled"})
    # qa_live gates every other step, so "skipped" or absent means QA never ran.
    if outcomes.get(REQUIRED_STEP) != "success" and REQUIRED_STEP not in failed:
        failed.append(f"{REQUIRED_STEP} (did not run)")
    return failed


def overlapping(deployments: list[dict[str, Any]], started_at: datetime) -> list[dict[str, Any]]:
    """The deployments that touched the server during the run: one that never started, or `failed` (the host refused
    it before changing anything), did not."""
    return [
        row
        for row in deployments
        if row["started_at"] and row["status"] != "failed"
        and (row["finished_at"] is None or parse_ts(row["finished_at"]) >= started_at)
    ]


def decide(
    *,
    expected_sha: str,
    started_at: datetime,
    step_outcomes: dict[str, str],
    health: dict[str, Any] | None,
    deployments: Callable[[], list[dict[str, Any]]],
) -> Verdict:
    failed = failed_steps(step_outcomes)
    build = (health or {}).get("build") or {}
    served = build.get("commit")

    own_failures = [name for name in CANARY_INDEPENDENT if step_outcomes.get(name) in {"failure", "cancelled"}]
    if own_failures:
        return Verdict("failed", f"a check that does not depend on the canary failed: {', '.join(own_failures)}", failed)

    if served == expected_sha:
        if build.get("dirty") is not False:
            return Verdict("failed", f"canary serves {served} but reports a dirty or unlabeled build", failed)
        if not failed:
            return Verdict("passed", f"every QA step succeeded and the canary still serves {expected_sha}")
    elif served:
        return Verdict("superseded", f"the canary now serves {served}, not the verified {expected_sha}", failed)

    # A QA step failed, or the canary cannot be read.
    try:
        replaced_by, evidence_error = overlapping(deployments(), started_at), ""
    except (OSError, ValueError, KeyError, TypeError) as exc:
        replaced_by, evidence_error = [], f" (the server's deployments could not be read: {type(exc).__name__}: {exc})"
    if replaced_by:
        names = ", ".join(f"{row['id']} ({(row['source_sha'] or '?')[:9]}, {row['status']})" for row in replaced_by)
        return Verdict("superseded", f"the canary server was deployed to during the run: {names}", failed, replaced_by)
    if failed:
        reason = f"QA step(s) failed with no deployment overlapping the run: {', '.join(failed)}"
    else:
        reason = "the canary health endpoint could not be read after QA and no deployment explains it"
    return Verdict("failed", reason + evidence_error, failed)


def http_json(url: str, *, headers: dict[str, str] | None = None, timeout: float = 15) -> Any:
    # Cloudflare answers the default Python-urllib agent with 403 (error 1010).
    request = urllib.request.Request(url, headers={"User-Agent": "longhouse-hosted-qa-verdict/1", **(headers or {})})
    with urllib.request.urlopen(request, timeout=timeout) as response:  # noqa: S310 - fixed https URLs
        return json.load(response)


def read_health(url: str, *, attempts: int = 3, delay: float = 5) -> dict[str, Any] | None:
    for attempt in range(attempts):
        try:
            payload = http_json(url)
            if isinstance(payload, dict):
                return payload
        except (OSError, ValueError):
            pass
        if attempt + 1 < attempts:
            time.sleep(delay)
    return None


def read_deployments(server: str) -> list[dict[str, Any]]:
    base = os.environ["CONTROL_PLANE_URL"].rstrip("/")
    return http_json(f"{base}/api/servers/{server}/deployments", headers={"X-Admin-Token": os.environ["CONTROL_PLANE_ADMIN_TOKEN"]})


def emit(result: Verdict) -> None:
    print(f"Hosted Live QA verdict: {result.verdict}: {result.reason}")
    if result.failed_steps and result.verdict == "superseded":
        print(f"QA steps that failed while the canary was moving, not a verdict on the commit: {', '.join(result.failed_steps)}")
    print(f"::{'notice' if result.ok else 'error'} title=Hosted Live QA {result.verdict}::{result.reason}")
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(summary, "a", encoding="utf-8") as handle:
            handle.write(f"\n### Verdict: {result.verdict}\n\n{result.reason}\n")
            if result.failed_steps:
                handle.write(f"\nFailed steps: {', '.join(result.failed_steps)}\n")
    if output := os.environ.get("GITHUB_OUTPUT"):
        with open(output, "a", encoding="utf-8") as handle:
            handle.write(f"verdict={result.verdict}\n")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--expected-sha", required=True, help="Commit the canary served when QA started (verified before QA).")
    parser.add_argument("--started-at", required=True, help="UTC time of that verification, ISO 8601.")
    parser.add_argument("--subdomain", required=True, help="The test tenant QA ran on.")
    parser.add_argument("--server", default="canary", help="The server that holds it.")
    parser.add_argument("--step", action="append", default=[], metavar="NAME=OUTCOME", help="QA step outcome (repeatable).")
    args = parser.parse_args(argv)
    if not SHA_RE.match(args.expected_sha):
        parser.error("--expected-sha must be a full 40-character commit SHA")
    result = decide(
        expected_sha=args.expected_sha,
        started_at=parse_ts(args.started_at),
        step_outcomes=dict(item.split("=", 1) for item in args.step),
        health=read_health(f"https://{args.subdomain}.longhouse.ai/api/health"),
        deployments=lambda: read_deployments(args.server),
    )
    emit(result)
    return 0 if result.ok else 1


if __name__ == "__main__":
    sys.exit(main())
