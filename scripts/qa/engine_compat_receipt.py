#!/usr/bin/env python3
"""Write the per-commit receipt of the previous-release engine smoke.

`make engine-compat` runs the newest released `longhouse` and `longhouse-engine`
against the candidate server built from this commit (release-rings.md): a
transcript shipped for every launch-tier provider, then Helm launch, send and
interrupt for each provider and a Console turn through the Runtime Host, all
against scripted provider binaries. The Release workflow records this receipt in
the CI receipt store as `engine-compat/<sha>`, and the Promote User Tenants
workflow refuses a commit that has no receipt saying `passed`
(scripts/ops/promote_user_tenants.py): the server keeps working for the engines
users already run before their tenants move.

The result is derived from the reports, never from an exit code alone. A run
whose tests were all skipped exits 0 and proves nothing, so `passed` needs the
shipping report to show an executed, unskipped test for each launch-tier provider,
and the lifecycle log to show each required scenario's own line. A commit with no
previous release for this platform is recorded as `skipped`, which no promotion
accepts.

Exit 0 when a receipt was written with result passed or skipped, 1 otherwise.
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import xml.etree.ElementTree as ET
from datetime import datetime
from datetime import timezone
from pathlib import Path
from typing import Any

SCHEMA = "longhouse.engine-compat.v2"
# The candidate engine against the oldest server still serving users (promote-machine-release.yml).
REVERSE_DIRECTION = "new-engine-old-server"
# What the smoke runs; recorded so a reader knows what "passed" covers.
TEST = "server/tests/integration/test_shipper_e2e.py (shipping) + scripts/ci/managed-launch-lifecycle-smoke.sh (control)"
# A shipping test for each launch-tier provider (schemas/managed_providers.yml support_tier: launch) must have run and
# passed. A provider is covered by a test whose id contains the marker; the server tests assert every launch-tier
# provider has one (test_every_launch_tier_provider_has_a_shipping_fixture).
SHIPPING_COVERAGE = {
    "claude": "TestClaudeShipping",
    "codex": "TestCodexShipping",
    "opencode": "TestOpenCodeSQLiteShipping",
    "antigravity": "TestGeminiShipping",
    "cursor": "test_golden_transcript_ships_and_is_served[cursor]",
    "pi": "test_golden_transcript_ships_and_is_served[pi]",
    "omp": "test_golden_transcript_ships_and_is_served[omp]",
}
# The lifecycle smoke prints one `ok:` line per scenario it proved; each must appear in the log.
LIFECYCLE_SCENARIOS = {
    "codex send and interrupt": "ok: Codex send, interrupt, and canonical owned run reached terminal",
    "opencode send and interrupt": "ok: OpenCode send, interrupt, terminate, and canonical owned run reached terminal",
    "claude send and interrupt": "ok: Claude send, interrupt, and canonical owned run reached terminal",
    "cursor send and interrupt": "ok: Cursor send, interrupt, terminate, and canonical owned run reached terminal",
    "claude console turn": "ok: claude Console turn started through the Runtime Host and completed",
    "codex console turn": "ok: codex Console turn started through the Runtime Host and completed",
}
LIFECYCLE_DONE = "managed launch lifecycle smoke passed (engine-compat"


class NotPassed(Exception):
    pass


def junit_counts(path: Path) -> dict[str, int]:
    root = ET.parse(path).getroot()
    suites = [root] if root.tag == "testsuite" else list(root.iter("testsuite"))
    return {
        key: sum(int(suite.get(key, 0)) for suite in suites)
        for key in ("tests", "failures", "errors", "skipped")
    }


def passed_test_ids(path: Path) -> list[str]:
    """`classname::name` of every testcase in the report that ran and neither failed, errored nor skipped."""
    root = ET.parse(path).getroot()
    ids = []
    for case in root.iter("testcase"):
        if any(case.find(tag) is not None for tag in ("failure", "error", "skipped")):
            continue
        ids.append(f"{case.get('classname', '')}::{case.get('name', '')}")
    return ids


def build_receipt(
    *,
    metadata: dict[str, Any],
    junit: Path | None,
    lifecycle_log: Path | None,
    source_sha: str,
    now: datetime,
    environ: dict[str, str],
    server_sha: str | None = None,
) -> dict[str, Any]:
    """`server_sha` set means the other direction: the released engine in the metadata (a candidate still soaking)
    against the oldest server still serving users, built from that commit. `source_sha` is then the release's commit."""
    receipt: dict[str, Any] = {
        "schema": SCHEMA,
        "source_sha": source_sha,
        "recorded_at": now.strftime("%Y-%m-%dT%H:%M:%SZ"),
        "subject": "server built from source_sha (not the runtime image; the image is bound to it by its source label)",
        "test": TEST,
        "run": {
            "repository": environ.get("GITHUB_REPOSITORY"),
            "workflow": environ.get("GITHUB_WORKFLOW"),
            "id": environ.get("GITHUB_RUN_ID"),
            "attempt": environ.get("GITHUB_RUN_ATTEMPT"),
        },
    }
    if server_sha:
        receipt["direction"] = REVERSE_DIRECTION
        receipt["server_sha"] = server_sha
    if "skipped" in metadata:
        return {**receipt, "result": "skipped", "reason": metadata["skipped"]}
    for key in ("previous_release_tag", "asset", "platform", "engine_sha256"):
        if not metadata.get(key):
            raise NotPassed(f"the downloaded engine's metadata has no {key}")
    if junit is None or not junit.exists():
        raise NotPassed("no shipping report: the shipping smoke did not run")
    counts = junit_counts(junit)
    if counts["tests"] < 1 or counts["failures"] or counts["errors"] or counts["skipped"]:
        raise NotPassed(f"the shipping smoke did not pass cleanly: {counts}")
    passed = passed_test_ids(junit)
    uncovered = [provider for provider, marker in SHIPPING_COVERAGE.items() if not any(marker in test for test in passed)]
    if uncovered:
        raise NotPassed(f"no passing shipping test for launch-tier provider(s): {', '.join(uncovered)}")
    if lifecycle_log is None or not lifecycle_log.exists():
        raise NotPassed("no lifecycle log: the steer, send and Console turn smoke did not run")
    log = lifecycle_log.read_text(encoding="utf-8", errors="replace")
    missing = [name for name, line in LIFECYCLE_SCENARIOS.items() if line not in log]
    if missing or LIFECYCLE_DONE not in log:
        raise NotPassed(f"the lifecycle smoke did not prove: {', '.join(missing) or 'its final line'}")
    if server_sha:
        return {
            **receipt,
            "result": "passed",
            "direction": REVERSE_DIRECTION,
            "engine_release_tag": metadata["previous_release_tag"],
            "server_sha": server_sha,
            "engine": {key: metadata[key] for key in ("asset", "platform", "engine_sha256")},
            "facade_sha256": metadata.get("facade_sha256"),
            "counts": counts,
            "shipping_providers": sorted(SHIPPING_COVERAGE),
            "lifecycle_scenarios": sorted(LIFECYCLE_SCENARIOS),
        }
    return {
        **receipt,
        "result": "passed",
        "previous_release_tag": metadata["previous_release_tag"],
        "previous_engine": {key: metadata[key] for key in ("asset", "platform", "engine_sha256")},
        "previous_facade_sha256": metadata.get("facade_sha256"),
        "counts": counts,
        "shipping_providers": sorted(SHIPPING_COVERAGE),
        "lifecycle_scenarios": sorted(LIFECYCLE_SCENARIOS),
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--metadata", type=Path, required=True, help="Written by download_previous_engine.py --metadata.")
    parser.add_argument("--junit", type=Path, help="pytest --junitxml report of the shipping smoke (not needed when it was skipped).")
    parser.add_argument("--lifecycle-log", type=Path, help="Output of the lifecycle smoke (not needed when it was skipped).")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--source-sha", help="Defaults to the checkout's HEAD.")
    parser.add_argument("--server-sha", help="The other direction: the server the metadata's engine ran against (engine_compat.py --engine-tag).")
    args = parser.parse_args(argv)
    source_sha = args.source_sha or subprocess.run(
        ["git", "rev-parse", "HEAD"], capture_output=True, text=True, check=True
    ).stdout.strip()
    try:
        receipt = build_receipt(
            metadata=json.loads(args.metadata.read_text(encoding="utf-8")),
            junit=args.junit,
            lifecycle_log=args.lifecycle_log,
            source_sha=source_sha,
            now=datetime.now(timezone.utc),
            environ=dict(os.environ),
            server_sha=args.server_sha,
        )
    except NotPassed as exc:
        print(f"engine-compat: {exc}", file=sys.stderr)
        if args.server_sha:
            # The other direction records its failure too, so the hourly promotion run can tell "failed a while ago"
            # from "never ran" (promote_machine_release.py compat_is_current) instead of rerunning it every hour.
            failed = {"schema": SCHEMA, "source_sha": source_sha, "direction": REVERSE_DIRECTION, "server_sha": args.server_sha,
                      "recorded_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"), "result": "failed", "reason": str(exc)}
            args.output.write_text(json.dumps(failed, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        return 1
    args.output.write_text(json.dumps(receipt, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(f"engine-compat: {receipt['result']} for {source_sha[:9]} -> {args.output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
