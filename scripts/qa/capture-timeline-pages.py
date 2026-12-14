#!/usr/bin/env python3
"""Capture a hosted session's timeline pages, read-only, for local replay.

    python3 scripts/qa/capture-timeline-pages.py <session-id> [...] [--out DIR] [--rows N]

Reads the workspace and older projection pages the way the web app does, with
this machine's device token against the host it ships to (both from
~/.longhouse/machine; LONGHOUSE_URL overrides the host), and writes
<DIR>/<session-id>.json. scripts/qa/web-history-scroll.ts --real=DIR replays
them. The files hold real transcript text: keep them out of the repo (the
default DIR is /tmp/agents/timeline-capture) and delete them after use.
"""

import argparse
import json
import os
import pathlib
import urllib.parse
import urllib.request


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("sessions", nargs="+")
    parser.add_argument("--out", default="/tmp/agents/timeline-capture")
    parser.add_argument("--rows", type=int, default=2000)
    args = parser.parse_args()
    machine = pathlib.Path.home() / ".longhouse/machine"
    host = os.environ.get("LONGHOUSE_URL") or json.loads((machine / "state.json").read_text())["runtime_url"]
    base = host.rstrip("/") + "/api/timeline/sessions"
    token = (machine / "device-token").read_text().strip()
    out = pathlib.Path(args.out)
    out.mkdir(parents=True, exist_ok=True)

    def get(path: str) -> dict:
        req = urllib.request.Request(f"{base}/{path}", headers={"Authorization": f"Bearer {token}", "User-Agent": "longhouse-qa-capture"})
        with urllib.request.urlopen(req, timeout=60) as resp:
            return json.load(resp)

    for sid in args.sessions:
        workspace = get(f"{sid}/workspace")
        items = list(workspace["projection"]["items"])
        cursor = workspace["projection"].get("next_cursor") if workspace["projection"].get("has_more") else None
        while cursor and len(items) < args.rows:
            page = get(f"{sid}/projection?" + urllib.parse.urlencode({"anchor": "tail", "cursor": cursor, "limit": 300}))
            items = list(page["items"]) + items
            cursor = page.get("next_cursor") if page.get("has_more") else None
        workspace["projection"]["items"] = []
        (out / f"{sid}.json").write_text(json.dumps({"workspace": workspace, "items": items, "complete": cursor is None}))
        print(f"{sid}: {len(items)} rows{'' if cursor is None else ' (newest only)'} -> {out / (sid + '.json')}")


if __name__ == "__main__":
    main()
