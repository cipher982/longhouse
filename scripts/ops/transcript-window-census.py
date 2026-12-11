#!/usr/bin/env python3
"""Measure whether a served transcript row depends on the read that served it.

The transcript replica contract (control-plane/docs/specs/transcript-replica.md)
needs every served row to be a stored fact. This census measures, on a live
Runtime Host and read-only, how far today's reads are from that:

    window  For each session, compare the 200-row tail with a whole-session
            read (forward, 1000-row pages): rows whose fields differ, rows the
            whole read places inside the tail's span that the tail lacks, and
            synthesized rows (receipt:, fact:, run:, sleep:) placed before the
            tail's first real row.
    suffix  For each session, read forward from just before a few user rows
            (turn boundaries) and compare every row with the whole read. This
            is the materializer's premise: a suffix from a turn boundary
            reproduces the whole read.
    materialized
            For each session, read the stored rows (/transcript: the tail,
            then every older page back to the first row, and
            /transcript/changes?since=0) and compare them with a whole-session
            projection read (forward, 1000-row pages, branch_mode=all, which
            is what the materializer stores). Reports rows that differ
            (by field), rows the projection has and the stored rows lack
            (missing), stored rows the projection lacks (extra; hidden stored
            rows are counted apart), rows out of order, pages that disagree
            with each other or with /changes, and change reads that answered
            reset. The first read of a session not yet materialized
            materializes it; a 503 is retried after its Retry-After.

Session ids come on stdin, one per line. Auth is this machine's device token
against its enrolled Runtime Host, unless --url and LONGHOUSE_TOKEN say
otherwise.

    python3 scripts/ops/transcript-window-census.py window < ids.txt
    python3 scripts/ops/transcript-window-census.py suffix --boundaries 3 < ids.txt
    python3 scripts/ops/transcript-window-census.py materialized --page 200 < ids.txt
"""

from __future__ import annotations

import argparse
import base64
import collections
import itertools
import json
import os
import random
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from datetime import UTC
from datetime import datetime
from pathlib import Path

MACHINE_DIR = Path.home() / ".longhouse" / "machine"
SYNTHETIC_PREFIXES = ("receipt:", "fact:", "run:", "sleep:")
VOLATILE = ("cursor", "provisional_cursor")
ISO_INSTANT = re.compile(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:\d{2})")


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
        self.base = f"{url}/api/agents/sessions"
        self.token = token

    def get(self, path: str, **params: object) -> dict:
        query = urllib.parse.urlencode({k: v for k, v in params.items() if v is not None})
        request = urllib.request.Request(
            f"{self.base}/{path}?{query}",
            headers={"X-Agents-Token": self.token, "User-Agent": "longhouse-window-census/1"},
        )
        for attempt in range(12):
            try:
                with urllib.request.urlopen(request, timeout=180) as response:
                    return json.load(response)
            except urllib.error.HTTPError as exc:
                # 503 + Retry-After: the session is being materialized on this first read.
                if exc.code != 503 or attempt == 11 or not exc.headers.get("Retry-After"):
                    raise
                time.sleep(float(exc.headers["Retry-After"]))
        raise AssertionError("unreachable")

    def rows(self, session_id: str, **params: object) -> dict:
        page = self.get(f"{session_id}/projection", **params)
        page["rows"] = [item["event"] for item in page.get("items", []) if item.get("kind") == "event" and item.get("event")]
        return page

    def forward(self, session_id: str, cursor: str | None = None, branch_mode: str = "head") -> list[dict]:
        rows: list[dict] = []
        for _ in range(500):
            page = self.rows(session_id, limit=1000, anchor="start", cursor=cursor, branch_mode=branch_mode)
            rows += page["rows"]
            if not page.get("has_more") or not page.get("next_cursor"):
                break
            cursor = page["next_cursor"]
        return rows


def synthetic(row: dict) -> bool:
    return str(row.get("id", "")).startswith(SYNTHETIC_PREFIXES)


def stable(row: dict) -> str:
    return json.dumps({k: v for k, v in row.items() if k not in VOLATILE}, sort_keys=True)


def differing_fields(a: dict, b: dict) -> list[str]:
    return sorted(
        k for k in set(a) | set(b) if k not in VOLATILE and json.dumps(a.get(k), sort_keys=True) != json.dumps(b.get(k), sort_keys=True)
    )


def window_census(host: Host, ids: list[str], examples: list) -> collections.Counter:
    totals: collections.Counter = collections.Counter()
    for session_id in ids:
        try:
            tail = host.rows(session_id, limit=200, anchor="tail", branch_mode="head")["rows"]
            whole = {row["id"]: row for row in host.forward(session_id)}
        except Exception as exc:  # noqa: BLE001 - a census skips what it cannot read
            print(f"skip {session_id}: {exc}", file=sys.stderr)
            totals["skipped"] += 1
            continue
        totals["sessions"] += 1
        dependent = False
        real = [row for row in tail if not synthetic(row)]
        tail_ids = {row["id"] for row in tail}
        for row in tail:
            totals["tail_rows"] += 1
            if synthetic(row) and real and row.get("timestamp", "") < real[0].get("timestamp", ""):
                totals["synthetic_row_outside_window"] += 1
                dependent = True
            reference = whole.get(row["id"])
            if reference is None:
                totals["in_tail_not_whole"] += 1
                dependent = True
                continue
            for field in differing_fields(row, reference):
                totals[f"field:{field}"] += 1
                dependent = True
                if len(examples) < 20:
                    examples.append(("field", session_id[:8], row["id"][:48], field))
        if real:
            start = real[0].get("timestamp", "")
            for row in whole.values():
                if not synthetic(row) and row.get("timestamp", "") > start and row["id"] not in tail_ids:
                    totals["in_span_not_tail"] += 1
                    dependent = True
                    if len(examples) < 20:
                        examples.append(("missing", session_id[:8], row["id"][:48], row.get("role"), row.get("timestamp")))
        totals["sessions_window_dependent"] += dependent
    return totals


def suffix_census(host: Host, ids: list[str], boundaries: int, examples: list) -> collections.Counter:
    totals: collections.Counter = collections.Counter()
    chooser = random.Random(7)
    for session_id in ids:
        try:
            whole = host.forward(session_id, branch_mode="all")
        except Exception as exc:  # noqa: BLE001 - a census skips what it cannot read
            print(f"skip {session_id}: {exc}", file=sys.stderr)
            totals["skipped"] += 1
            continue
        totals["sessions"] += 1
        by_id = {row["id"]: row for row in whole}
        users = [i for i, row in enumerate(whole) if row.get("role") == "user" and i > 0 and whole[i - 1].get("cursor")]
        for index in chooser.sample(users, min(boundaries, len(users))):
            try:
                suffix = host.forward(session_id, whole[index - 1]["cursor"], branch_mode="all")
            except Exception:  # noqa: BLE001
                totals["read_errors"] += 1
                continue
            totals["boundaries"] += 1
            suffix_ids = {row["id"] for row in suffix}
            totals["missing_in_suffix"] += sum(1 for row in whole[index:] if row["id"] not in suffix_ids)
            for row in suffix:
                totals["rows"] += 1
                reference = by_id.get(row["id"])
                if reference is None:
                    totals["extra_in_suffix"] += 1
                elif stable(reference) != stable(row):
                    totals["diff_rows"] += 1
                    for field in differing_fields(reference, row):
                        totals[f"field:{field}"] += 1
                    if len(examples) < 20:
                        examples.append(("diff", session_id[:8], row["id"][:48], differing_fields(reference, row)[:4]))
    return totals


def place(row: dict) -> str:
    """The wire form of a row's place (zerg.services.transcript_reads.encode_place)."""
    encoded = base64.urlsafe_b64encode(str(row["id"]).encode("utf-8")).decode("ascii").rstrip("=")
    return f"{row['order']}~{encoded}"


def _normal(value: object) -> object:
    if isinstance(value, dict):
        # Absent and a model default (null, false, empty) are one value; 0 is not false here.
        return {k: _normal(v) for k, v in value.items() if not (v is None or v is False or v == [] or v == {})}
    if isinstance(value, list):
        return [_normal(v) for v in value]
    if isinstance(value, str):
        value = re.sub(r"\?mt=[^&#\s]*$", "", value)
        if ISO_INSTANT.fullmatch(value):
            return datetime.fromisoformat(value.replace("Z", "+00:00")).astimezone(UTC).isoformat()
    return value


def comparable(event: dict) -> dict:
    """An event as two serializations of one row compare equal.

    The agents projection goes through a response model (every optional
    field present as null or false, timestamps re-serialized); a stored row
    is the projection item as built. Signed URLs carry a per-read credential.
    None of that is a difference in the row.
    """
    return _normal(event)  # type: ignore[return-value]


def materialized_census(host: Host, ids: list[str], page: int, examples: list) -> collections.Counter:
    totals: collections.Counter = collections.Counter()
    for session_id in ids:
        try:
            whole = host.forward(session_id, branch_mode="all")
            read = host.get(f"{session_id}/transcript", limit=page)
            stored = list(read["rows"])
            pages = 1
            while read.get("has_older") and stored:
                read = host.get(f"{session_id}/transcript", limit=page, before=place(stored[0]))
                if not read["rows"]:
                    totals["empty_older_page_with_has_older"] += 1
                    break
                stored[:0] = read["rows"]
                pages += 1
            changes = host.get(f"{session_id}/transcript/changes", since=0)
        except Exception as exc:  # noqa: BLE001 - a census skips what it cannot read
            print(f"skip {session_id}: {exc}", file=sys.stderr)
            totals["skipped"] += 1
            continue
        totals["sessions"] += 1
        totals["pages"] += pages
        if whole and not stored:
            totals["sessions_served_empty"] += 1
        places = [(row["order"], row["id"]) for row in stored]
        totals["out_of_order"] += sum(1 for a, b in itertools.pairwise(places) if a >= b)
        totals["duplicate_ids"] += len(places) - len({row["id"] for row in stored})
        if changes.get("reset"):
            totals["changes_reset"] += 1
        else:
            by_id = {row["id"]: row for row in stored}
            for row in changes["rows"]:
                held = by_id.get(row["id"])
                if (
                    held is None
                    or held["version"] != row["version"]
                    or comparable(held["body"].get("event") or {}) != comparable(row["body"].get("event") or {})
                ):
                    totals["changes_disagree_with_pages"] += 1
            totals["changes_missing_rows"] += len(set(by_id) - {row["id"] for row in changes["rows"]})
        visible = {row["id"]: row for row in stored if not row.get("hidden")}
        hidden = {row["id"] for row in stored if row.get("hidden")}
        reference = {row["id"]: row for row in whole}
        diverged = False
        for row_id, row in reference.items():
            if row_id not in visible:
                totals["missing_hidden" if row_id in hidden else "missing"] += 1
                diverged = True
                if len(examples) < 20:
                    examples.append(("missing", session_id[:8], row_id[:48], row.get("role"), row.get("timestamp")))
                continue
            totals["rows"] += 1
            served = comparable(visible[row_id]["body"].get("event") or {})
            fields = differing_fields(comparable(row), served)
            if fields:
                totals["diff_rows"] += 1
                diverged = True
                for field in fields:
                    totals[f"field:{field}"] += 1
                if len(examples) < 20:
                    examples.append(("diff", session_id[:8], row_id[:48], fields[:4]))
        for row_id in visible:
            if row_id not in reference:
                totals["extra"] += 1
                diverged = True
                if len(examples) < 20:
                    examples.append(("extra", session_id[:8], row_id[:48], visible[row_id]["body"].get("event", {}).get("role")))
        totals["hidden_rows"] += len(hidden)
        totals["sessions_diverged"] += diverged
    return totals


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("mode", choices=("window", "suffix", "materialized"))
    parser.add_argument("--url", default=None, help="Runtime Host URL (default: this machine's enrolled host)")
    parser.add_argument("--boundaries", type=int, default=3, help="turn boundaries per session (suffix mode)")
    parser.add_argument("--page", type=int, default=200, help="rows per /transcript read (materialized mode)")
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args()
    url = args.url or runtime_url()
    token = device_token()
    if not url or not token:
        print("No Runtime Host URL or device token; pass --url and set LONGHOUSE_TOKEN.", file=sys.stderr)
        return 2
    ids = [line.strip() for line in sys.stdin if line.strip()]
    host = Host(url.rstrip("/"), token)
    examples: list = []
    if args.mode == "window":
        totals = window_census(host, ids, examples)
    elif args.mode == "suffix":
        totals = suffix_census(host, ids, args.boundaries, examples)
    else:
        totals = materialized_census(host, ids, args.page, examples)
    if args.json:
        print(json.dumps({"mode": args.mode, "totals": totals, "examples": examples}, indent=1))
    else:
        for key, value in sorted(totals.items()):
            print(f"{key:40} {value}")
        for example in examples:
            print(*example)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
