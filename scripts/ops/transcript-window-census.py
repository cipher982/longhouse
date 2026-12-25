#!/usr/bin/env python3
"""Check on a live Runtime Host that a chat reads the same however it is asked for.

For each session it opens the transcript four ways through
`POST /api/agents/sessions/{id}/transcript` and compares every row by hash,
which covers everything a client draws:

    paged    a 50-row window opened farther back, 50 rows at a time
    reached  a window opened back to one row in the middle
    held     the whole window asked for again naming every row: nothing is sent
    stale    the same with a third of the hashes wrong: only those are sent

Read-only. Auth is this machine's device token against its enrolled Runtime
Host, unless --url and LONGHOUSE_TOKEN say otherwise. Session ids come on
stdin, one per line, or --recent N takes the newest ones.

    python3 scripts/ops/transcript-window-census.py --recent 40
"""

from __future__ import annotations

import argparse
import json
import os
import statistics
import sys
import time
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

MACHINE_DIR = Path.home() / ".longhouse" / "machine"
HASH = 8
UNKNOWN = "-" * HASH
BUSY = "busy"
# Rows the server makes up from facts; no link points at one.
SYNTHETIC = ("receipt:", "fact:", "run:", "sleep:")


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


class Host:
    def __init__(self, url: str, token: str) -> None:
        self.url = url
        self.token = token
        self.ms: dict[str, list[float]] = {}

    def call(self, path: str, ask: dict | None = None, label: str = "") -> dict:
        request = urllib.request.Request(
            f"{self.url}/api/agents/sessions{path}",
            data=None if ask is None else json.dumps(ask).encode(),
            headers={
                "X-Agents-Token": self.token,
                "Content-Type": "application/json",
                "User-Agent": "longhouse-transcript-census/1",
            },
        )
        while True:
            started = time.monotonic()
            try:
                with urllib.request.urlopen(request, timeout=60) as response:
                    body = json.load(response)
                break
            except urllib.error.HTTPError as error:
                # The Machine API limits one token's calls; wait as it says.
                if error.code != 429:
                    raise
                time.sleep(float(error.headers.get("Retry-After") or 5))
        if label:
            self.ms.setdefault(label, []).append((time.monotonic() - started) * 1000)
        return body

    def ask(self, session: str, held: list[str], label: str, **ask) -> tuple[dict, list[str], int]:
        """The answer, the window's hashes after it, and how many rows were sent."""
        answer = self.call(f"/{session}/transcript", {**ask, "have": "".join(held)}, label)
        window: list[str] = []
        sent = 0
        for row in answer["rows"]:
            if "keep" in row:
                at, count = row["keep"]
                window += held[at : at + count]
            else:
                window.append(row["hash"])
                sent += 1
        return answer, window, sent


def read_all_ways(host: Host, session: str, most: int) -> tuple[list[str], list[str], list[str]]:
    """The rows before, the rows after, and the ways that read them differently."""
    whole, truth, _ = host.ask(session, [], "open whole", limit=most)
    wrong: list[str] = []

    answer, window, _ = host.ask(session, [], "open 50", limit=50)
    while answer["has_older"] and len(window) < len(truth):
        held = len(window)
        answer, window, _ = host.ask(session, window, "50 more", start=answer["start"], extend=50)
        if len(window) <= held:
            break
    if window[-len(truth) :] != truth:
        wrong.append("paged")

    # Older than the 50 newest, so a window that ignored `reach` lacks it.
    rows = [(at, (row["item"].get("event") or {}).get("id")) for at, row in enumerate(whole["rows"][:-50])]
    saved = [(at, event) for at, event in rows if event and not event.startswith(SYNTHETIC)]
    if saved:
        at, event = saved[len(saved) // 2]
        _, window, _ = host.ask(session, [], "reach a row", limit=50, reach=event)
        # Reaching a row near the top opens a little past the rows compared here.
        both = min(len(window), len(truth))
        if truth[at] not in window or window[-both:] != truth[-both:]:
            wrong.append("reached")

    if whole["start"]:
        _, window, sent = host.ask(session, truth, "nothing new", start=whole["start"])
        if window != truth or sent:
            wrong.append("held")
        stale = [UNKNOWN if at % 3 == 0 else name for at, name in enumerate(truth)]
        _, window, sent = host.ask(session, stale, "a third new", start=whole["start"])
        if window != truth or sent != stale.count(UNKNOWN):
            wrong.append("stale")

    after = host.ask(session, [], "open whole", limit=most)[1] if wrong else truth
    return truth, after, wrong


def check(host: Host, session: str, most: int) -> tuple[str, int, str]:
    for _ in range(4):
        before, after, wrong = read_all_ways(host, session, most)
        if not wrong:
            return session, len(before), "same"
        # A chat written to meanwhile did change, so it proves nothing.
        if before == after:
            return session, len(before), ", ".join(wrong)
    return session, len(before), BUSY


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--url", default=runtime_url())
    parser.add_argument("--recent", type=int, default=0, help="check the newest N sessions instead of stdin")
    parser.add_argument("--rows", type=int, default=600, help="most rows read per session")
    parser.add_argument("--workers", type=int, default=4)
    args = parser.parse_args()
    token = device_token()
    if not args.url or not token:
        parser.error("no Runtime Host or token; pass --url and set LONGHOUSE_TOKEN")
    host = Host(args.url.rstrip("/"), token)
    if args.recent:
        sessions = [row["id"] for row in host.call(f"?limit={args.recent}")["sessions"]]
    else:
        sessions = [line.strip() for line in sys.stdin if line.strip()]
    with ThreadPoolExecutor(args.workers) as pool:
        results = list(pool.map(lambda session: check(host, session, args.rows), sessions))
    bad = [result for result in results if result[2] not in ("same", BUSY)]
    for session, rows, wrong in bad:
        print(f"{session}  {rows} rows  {wrong}")
    busy = sum(result[2] == BUSY for result in results)
    print(f"{len(results)} sessions, {sum(rows for _, rows, _ in results)} rows: {len(bad)} read differently, {busy} too busy to tell")
    for label, ms in host.ms.items():
        ms.sort()
        print(f"  {label:12} p50 {statistics.median(ms):6.0f} ms  p95 {ms[int(len(ms) * 0.95) - 1]:6.0f} ms  n {len(ms)}")
    return 1 if bad else 0


if __name__ == "__main__":
    raise SystemExit(main())
