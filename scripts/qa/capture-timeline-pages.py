#!/usr/bin/env python3
"""Capture a hosted session's timeline pages, read-only, for local replay.

    python3 scripts/qa/capture-timeline-pages.py <session-id> [...] [--out DIR] [--rows N]

Reads the workspace and the transcript the way the web app does, with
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

    def read(path: str, ask: dict | None = None) -> dict:
        headers = {"Authorization": f"Bearer {token}", "Content-Type": "application/json", "User-Agent": "longhouse-qa-capture"}
        body = None if ask is None else json.dumps(ask).encode()
        with urllib.request.urlopen(urllib.request.Request(f"{base}/{path}", data=body, headers=headers), timeout=60) as resp:
            return json.load(resp)

    for sid in args.sessions:
        workspace = read(f"{sid}/workspace")
        answer = read(f"{sid}/transcript", {"limit": args.rows})
        items = [row["item"] for row in answer["rows"]]
        workspace["projection"]["items"] = []
        (out / f"{sid}.json").write_text(json.dumps({"workspace": workspace, "items": items, "complete": not answer["has_older"]}))
        print(f"{sid}: {len(items)} rows{' (newest only)' if answer['has_older'] else ''} -> {out / (sid + '.json')}")


if __name__ == "__main__":
    main()
