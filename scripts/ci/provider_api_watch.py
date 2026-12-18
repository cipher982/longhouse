#!/usr/bin/env python3
"""Record the upstream API a Longhouse feature is waiting on, and say when a provider release changes it.

    provider_api_watch.py --report FILE [--providers omp]

A feature whose disposition is `upstream_absent` names an `upstream_watch` in schemas/managed_providers.yml: the
provider API surface it is waiting on, as Longhouse last reviewed it. This loads a probe extension into the provider
CLI on PATH (an interactive session in a pseudo-terminal, scratch HOME, no model call), records that surface, and
compares it. A changed surface means the provider may now offer what the feature needs: someone builds the feature or
records the new surface as reviewed. Either way nobody forgets the feature.

The watch compares an API surface, not a behavior: Longhouse cannot call an API that does not exist yet, so a new name is
the earliest signal. Turning the feature on is a code change, proven by the existing slash-command cells. OMP slash
commands for 19.1 were deleted rather than kept behind a version probe, because self-updating installs only run the
newest release.

REPORT is JSON {watch_id: {"provider", "feature", "state": "unchanged" | "changed" | "unobserved", "recorded",
"observed", "detail"}}. Every entry that is not "unchanged" also prints a `::error title=Provider watch: ...`
workflow annotation (Sauron's longhouse-provider-drift job emails it) and makes the exit status 1, so the nightly stays
red until the feature is built or the new surface is recorded as reviewed. Standard library only; Linux and macOS.
"""

from __future__ import annotations

import argparse
import json
import os
import pty
import select
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CONTRACTS = ROOT / "server" / "zerg" / "config" / "managed_provider_contracts.json"
PROBES = {"omp": Path(__file__).with_name("omp_api_probe.ts")}
TIMEOUT_S = 60.0


def watches(provider: str) -> dict[str, dict]:
    for item in json.loads(CONTRACTS.read_text())["providers"]:
        if item["provider"] == provider:
            return dict(item.get("upstream_watches") or {})
    return {}


def observe(provider: str) -> tuple[dict | None, str]:
    """The probe's surface, or None and why it could not be read."""

    with tempfile.TemporaryDirectory(prefix=f"api-watch-{provider}-") as tmp:
        root = Path(tmp)
        (root / "home").mkdir()
        (root / "work").mkdir()
        out = root / "surface.json"
        env = {
            "PATH": os.environ.get("PATH", ""),
            "HOME": str(root / "home"),
            "TERM": "xterm-256color",
            "LANG": "C.UTF-8",
            "OMP_SKIP_SETUP": "1",
            "LONGHOUSE_API_WATCH_OUT": str(out),
        }
        argv = [provider, "--session-dir", str(root / "sessions"), "-e", str(PROBES[provider])]
        leader, follower = pty.openpty()
        try:
            process = subprocess.Popen(
                argv, cwd=root / "work", env=env, stdin=follower, stdout=follower, stderr=follower, start_new_session=True
            )
        except OSError as exc:
            os.close(leader)
            os.close(follower)
            return None, f"could not start {provider}: {exc}"
        os.close(follower)
        transcript = b""
        deadline = time.monotonic() + TIMEOUT_S
        try:
            while time.monotonic() < deadline and not out.exists() and process.poll() is None:
                ready, _, _ = select.select([leader], [], [], 0.2)
                if ready:
                    try:
                        transcript += os.read(leader, 65536)
                    except OSError:
                        break
            if out.exists():
                time.sleep(0.2)  # the probe writes the file in one call; let it finish
                return json.loads(out.read_text()), ""
            tail = transcript.decode(errors="replace")[-400:]
            return None, f"{provider} never ran the probe (exit {process.poll()}): {tail!r}"
        finally:
            with_group = process.poll() is None
            if with_group:
                os.killpg(process.pid, signal.SIGTERM)
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    os.killpg(process.pid, signal.SIGKILL)
                    process.wait()
            os.close(leader)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--report", type=Path, required=True)
    parser.add_argument("--providers", default=",".join(PROBES))
    args = parser.parse_args(argv)
    report: dict[str, dict] = {}
    for provider in args.providers.split(","):
        declared = watches(provider)
        if not declared:
            continue
        surface, why = observe(provider)
        for watch_id, watch in declared.items():
            entry = {"provider": provider, "feature": watch["feature"], "recorded": watch["surface"]}
            if surface is None:
                entry.update(state="unobserved", observed=None, detail=why)
            else:
                observed = {key: surface.get(key, []) for key in watch["surface"]}
                changed = {
                    key: {"added": sorted(set(observed[key]) - set(names)), "removed": sorted(set(names) - set(observed[key]))}
                    for key, names in watch["surface"].items()
                    if set(observed[key]) != set(names)
                }
                entry.update(
                    state="changed" if changed else "unchanged",
                    observed=observed,
                    detail="; ".join(
                        f"{key}: +{','.join(diff['added']) or '-'} -{','.join(diff['removed']) or '-'}" for key, diff in changed.items()
                    ),
                )
            report[watch_id] = entry
            print(f"{watch_id} ({provider}, {watch['feature']}): {entry['state']} {entry['detail']}".rstrip(), flush=True)
            if entry["state"] != "unchanged":
                print(annotation(watch_id, entry, watch), flush=True)
    args.report.write_text(json.dumps(report, indent=2) + "\n")
    return 0 if all(entry["state"] == "unchanged" for entry in report.values()) else 1


def annotation(watch_id: str, entry: dict, watch: dict) -> str:
    if entry["state"] == "changed":
        lines = [
            f"{entry['provider']} changed the API {entry['feature']} waits on: {entry['detail']}.",
            f"Longhouse needs {watch['needs']}.",
            f"Build the feature if it is there now; otherwise record the new surface in upstream_watches.{watch_id}"
            " (schemas/managed_providers.yml) as reviewed.",
        ]
    else:
        lines = [f"The {watch_id} probe could not read {entry['provider']}: {entry['detail']}"]
    body = "\n".join(lines).replace("%", "%25").replace("\r", "").replace("\n", "%0A")
    return f"::error title=Provider watch: {entry['provider']} {watch_id} {entry['state']}::{body}"


if __name__ == "__main__":
    sys.exit(main())
