#!/usr/bin/env python3
"""Post-cutover checks the Release workflow runs after dogfood reopens.

  release_health.py served --url https://david010.longhouse.ai [--budget 300] [--interval 5]
  release_health.py alert --subdomain david010 --check release_health --title T --body B [--status critical]

`served` polls GET /api/health/served (the reads a timeline page and a session page run, as the owner: verdict and
duration only) until it passes, and reports the seconds from the first poll to the first pass. /api/health answers
healthy during the window after a cutover when catalogd is still repairing and every session list answers 503, so
the plain health check never saw it. Exit 0 healthy (or the build predates the route: reported, not failed), 1 when
it was not healthy within the budget. It never rolls anything back.

`alert` raises an ops alert row on the control plane (POST /api/instances/ops-alerts, CONTROL_PLANE_URL and
CONTROL_PLANE_ADMIN_TOKEN from the environment). Best effort: a control plane without the route, or an unreachable
one, is reported and exits 0, so a missing alert never hides the failure that raised it.

Both append a short report to $GITHUB_STEP_SUMMARY when it is set.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import time
import urllib.error
import urllib.request


def summary(text: str) -> None:
    print(text, flush=True)
    target = os.environ.get("GITHUB_STEP_SUMMARY")
    if target:
        with open(target, "a", encoding="utf-8") as handle:
            handle.write(text + "\n")


def fetch(url: str, timeout: float = 20.0, request: urllib.request.Request | None = None) -> tuple[int, dict]:
    req = request or urllib.request.Request(url, headers={"User-Agent": "longhouse-release/1"})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:  # noqa: S310 - fixed https tenant URL
            return resp.status, json.load(resp)
    except urllib.error.HTTPError as exc:
        try:
            return exc.code, json.load(exc)
        except ValueError:
            return exc.code, {}
    except (OSError, ValueError) as exc:
        return 0, {"error": type(exc).__name__}


def served(url: str, budget: float, interval: float) -> int:
    started = time.monotonic()
    last: tuple[int, dict] = (0, {})
    polls = 0
    while True:
        polls += 1
        last = fetch(url.rstrip("/") + "/api/health/served")
        waited = time.monotonic() - started
        if last[0] == 200 and last[1].get("status") == "pass":
            summary(f"- session list healthy {waited:.0f}s after the deploy returned ({polls} polls, read took "
                    f"{last[1].get('elapsed_ms', '?')} ms)")
            return 0
        if last[0] == 404:
            summary("- session list health: not checked, this build has no /api/health/served (a rollback to an older commit)")
            return 0
        if waited + interval > budget:
            summary(f"- session list NOT healthy within {budget:.0f}s of the deploy returning: last answer "
                    f"HTTP {last[0]} {json.dumps(last[1], sort_keys=True)} ({polls} polls)")
            return 1
        time.sleep(interval)


def alert(args: argparse.Namespace) -> int:
    base = os.environ.get("CONTROL_PLANE_URL", "").rstrip("/")
    token = os.environ.get("CONTROL_PLANE_ADMIN_TOKEN", "")
    if not base or not token:
        summary("- ops alert not raised: CONTROL_PLANE_URL or CONTROL_PLANE_ADMIN_TOKEN is not set")
        return 0
    body = json.dumps({"subdomain": args.subdomain, "check": args.check, "status": args.status,
                       "title": args.title[:300], "body": args.body[:4000]}).encode()
    req = urllib.request.Request(base + "/api/instances/ops-alerts", data=body, method="POST", headers={
        "Content-Type": "application/json", "X-Admin-Token": token, "User-Agent": "longhouse-release/1"})
    code, _ = fetch("", request=req)
    summary(f"- ops alert raised on the control plane ({args.check}, {args.status})" if code == 200
            else f"- ops alert NOT raised: control plane answered HTTP {code}")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = parser.add_subparsers(dest="command", required=True)
    s = sub.add_parser("served")
    s.add_argument("--url", required=True)
    s.add_argument("--budget", type=float, default=300)
    s.add_argument("--interval", type=float, default=5)
    a = sub.add_parser("alert")
    a.add_argument("--subdomain", required=True)
    a.add_argument("--check", required=True)
    a.add_argument("--status", default="critical", choices=["warning", "critical", "ok"])
    a.add_argument("--title", required=True)
    a.add_argument("--body", default="")
    args = parser.parse_args(argv)
    return served(args.url, args.budget, args.interval) if args.command == "served" else alert(args)


if __name__ == "__main__":
    sys.exit(main())
