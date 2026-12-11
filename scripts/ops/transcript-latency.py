#!/usr/bin/env python3
"""Print a live transcript row's latency per hop, from the provider's write to browser paint.

Reads ``transcript_path`` from a Runtime Host's ``GET /api/speed`` (per-minute
histograms in its speed.db, so the current minute is not in it yet) and prints
p50, p95 and p99 per hop for the window. How each hop is measured and which
clock it uses: ``server/zerg/speed/transcript_latency.py``.

Machine and server hops come from every live envelope; frame and browser hops
and the two totals only from rows a browser painted while the page was open.

Auth: this machine's device token (``~/.longhouse/machine/device-token``),
which a Runtime Host accepts as a bearer, against the runtime URL the machine
is enrolled with, unless ``--url`` and ``LONGHOUSE_TOKEN`` say otherwise.

    python3 scripts/ops/transcript-latency.py                 # last hour
    python3 scripts/ops/transcript-latency.py --window 24h --json
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import urllib.error
import urllib.request
from pathlib import Path

MACHINE_DIR = Path.home() / ".longhouse" / "machine"


def runtime_url() -> str | None:
    try:
        state = json.loads((MACHINE_DIR / "state.json").read_text())
    except (OSError, json.JSONDecodeError):
        return None
    value = state.get("runtime_url") if isinstance(state, dict) else None
    return str(value).rstrip("/") if value else None


def device_token() -> str | None:
    token = os.environ.get("LONGHOUSE_TOKEN", "").strip()
    if token:
        return token
    try:
        return (MACHINE_DIR / "device-token").read_text().strip() or None
    except OSError:
        return None


def fetch_speed(url: str, token: str, window: str) -> dict:
    request = urllib.request.Request(
        f"{url}/api/speed?window={window}",
        headers={"Authorization": f"Bearer {token}", "User-Agent": "longhouse-transcript-latency/1"},
    )
    with urllib.request.urlopen(request, timeout=60) as response:
        return json.load(response)


def fmt(value: float | None) -> str:
    if value is None:
        return "-"
    return f"{value:.0f}" if value >= 10 else f"{value:.1f}"


def render(report: dict) -> str:
    hops = report.get("transcript_path") or []
    lines = [
        f"Transcript row latency, window {report.get('window')} "
        f"({(report.get('ledger') or {}).get('window_minutes', 0)} measured minutes; ms)",
        "",
        f"{'hop':<24} {'n':>7} {'p50':>7} {'p95':>7} {'p99':>7}  what",
    ]
    for hop in hops:
        mark = " (est)" if hop.get("diagnostic") else ""
        lines.append(
            f"{hop['hop']:<24} {hop.get('n') or 0:>7} {fmt(hop.get('p50_ms')):>7} {fmt(hop.get('p95_ms')):>7} "
            f"{fmt(hop.get('p99_ms')):>7}  {hop.get('note') or ''}{mark}"
        )
    lines += [
        "",
        "p50 needs 2 samples, p95 20, p99 100; '-' means fewer. Percentiles come from log buckets (within about 14 %).",
        "Hop percentiles do not add up; the two totals are per-row sums of the hops on one row.",
        "(est) is half of a measured round trip, the method's one cross-clock estimate.",
    ]
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--url", default=os.environ.get("LONGHOUSE_URL") or runtime_url(), help="Runtime Host base URL")
    parser.add_argument("--window", choices=("1h", "24h", "7d"), default="1h")
    parser.add_argument("--json", action="store_true", help="print the transcript_path hops as JSON")
    args = parser.parse_args(argv)
    token = device_token()
    if not args.url or not token:
        print("No runtime URL or token: enroll this machine, or set LONGHOUSE_URL and LONGHOUSE_TOKEN.", file=sys.stderr)
        return 2
    try:
        report = fetch_speed(args.url.rstrip("/"), token, args.window)
    except urllib.error.HTTPError as exc:
        print(f"GET /api/speed failed: HTTP {exc.code}", file=sys.stderr)
        return 1
    except (urllib.error.URLError, TimeoutError) as exc:
        print(f"GET /api/speed failed: {exc}", file=sys.stderr)
        return 1
    if "transcript_path" not in report:
        print("This Runtime Host predates the transcript latency trace (no transcript_path in /api/speed).", file=sys.stderr)
        return 1
    if args.json:
        print(json.dumps({"window": report.get("window"), "transcript_path": report["transcript_path"]}, indent=2))
    else:
        print(render(report))
    return 0


if __name__ == "__main__":
    sys.exit(main())
