#!/usr/bin/env python3
"""Decide, provider by provider, which new releases the nightly may pin, and report the ones it may not.

    provider_bump.py CURRENT CANDIDATE --gate GATE --census CENSUS --live LIVE --out-pins OUT --report REPORT
                     [--summary FILE] [--run-url URL]

CURRENT is scripts/ci/terminal-truth-providers.toml, CANDIDATE the same file with every provider at its latest release
(scripts/ci/provider_latest.py). A provider whose release changed moves to it in OUT only when all of its own checks
passed on the candidate pins: its Terminal Truth cells (GATE, the candidate run's gate.json), its transcript census
(CENSUS) and its real-model turn (LIVE). A provider that failed stays at its pin in OUT, so one broken release never
holds back another provider, and the nightly tests the newest release again every night until it passes.

A run-level problem in GATE (the run did not finish, a pass file is missing) names no provider, so it fails every
changed provider. A missing CENSUS or LIVE file fails every changed provider the same way: an unrecorded check never
passes.

REPORT is JSON, one entry per provider that stayed behind: its pin, the release, and why. The script also prints one
`::error title=Provider drift: NAME PIN -> RELEASE::...` workflow annotation per entry (what Sauron's
longhouse-provider-drift job reads) and a Markdown table for the job summary, and exits 0 either way: the caller
decides what a drift means. Standard library only.

Why it is built this way. A held pin was never tested again: on 2026-11-30 CI had gone blind to OMP (an agent held the
pin at 19.1.0 after the nightly failed on 19.2.1) while every self-updating install moved on to 19.4.0, whose removed
editor API made the Longhouse extension refuse to load. So there are no holds and no per-version capability matrix
(session capabilities plus a reason cover partial loss, and Shadow is what remains when control is gone). The alert is
an email, not a public GitHub issue (making things public is the owner's call), and it wakes no agent: alert-woken
Sauron turns were switched off on 2026-10-07 after they removed a container and pushed unmeasured changes. Local
health does not compare installed CLI versions with these pins.
"""

from __future__ import annotations

import argparse
import json
import sys
import tomllib
from pathlib import Path
from typing import Any

# Where a reviewer reads what a release changed.
CHANGELOG = {
    "npm": "https://www.npmjs.com/package/{package}?activeTab=versions",
    "omp": "https://github.com/can1357/oh-my-pi/releases/tag/v{version}",
}


def read_json(path: Path | None) -> Any:
    try:
        return json.loads(path.read_text()) if path else None
    except (OSError, ValueError):
        return None


def sections(text: str) -> dict[str, str]:
    """Each `[name]` table of a pins file, as its own text, header included."""

    out: dict[str, str] = {}
    name = None
    for line in text.splitlines(keepends=True):
        stripped = line.strip()
        if stripped.startswith("[") and stripped.endswith("]"):
            name = stripped[1:-1]
            out[name] = line
        elif name is not None:
            out[name] += line
    return out


def failures(provider: str, providers: set[str], gate: Any, census: Any, live: Any) -> list[str]:
    """Why `provider` may not move to its release; empty when every check passed.

    A gate problem starts with the cell it is about (`omp/helm [slash_command]: ...`); one that names no provider's
    cell is about the run, and fails every provider.
    """

    reasons: list[str] = []
    if not isinstance(gate, dict):
        reasons.append("Terminal Truth: no readable gate.json (the candidate run did not finish)")
    else:
        for problem in gate.get("problems") or []:
            head = str(problem).split(" ", 1)[0]
            owner = head.split("/", 1)[0] if "/" in head else None
            if owner == provider:
                reasons.append(f"Terminal Truth {problem}")
            elif owner not in providers:
                reasons.append(f"Terminal Truth run: {problem}")
    for label, results in (("transcript census", census), ("real-model turn", live)):
        if not isinstance(results, dict):
            reasons.append(f"{label}: no result recorded")
        elif provider not in results:
            reasons.append(f"{label}: {provider} was not run")
        elif results[provider] != "ok":
            reasons.append(f"{label}: {results[provider]}")
    return reasons


def changelog(pin: dict[str, str]) -> str | None:
    template = CHANGELOG.get(pin.get("kind", ""))
    return template.format(**pin) if template else None


def decide(current_text: str, candidate_text: str, gate: Any, census: Any, live: Any) -> tuple[str, list[dict[str, Any]]]:
    current, candidate = tomllib.loads(current_text), tomllib.loads(candidate_text)
    current_sections, candidate_sections = sections(current_text), sections(candidate_text)
    out, drift = current_text, []
    for name, pin in current.items():
        new = candidate.get(name)
        if not new or new.get("version") == pin.get("version"):
            continue
        reasons = failures(name, set(current), gate, census, live)
        if reasons:
            drift.append({
                "provider": name,
                "pinned": pin["version"],
                "release": new["version"],
                "reasons": reasons,
                "changelog": changelog(new),
            })
        else:
            out = out.replace(current_sections[name], candidate_sections[name])
    return out, drift


def annotation(entry: dict[str, Any], run_url: str | None) -> str:
    # One workflow command per line: GitHub decodes %0A back into newlines.
    lines = [*entry["reasons"]]
    if entry.get("changelog"):
        lines.append(f"Release: {entry['changelog']}")
    if run_url:
        lines.append(f"Run: {run_url}")
    body = "\n".join(lines).replace("%", "%25").replace("\r", "").replace("\n", "%0A")
    title = f"Provider drift: {entry['provider']} {entry['pinned']} -> {entry['release']}"
    return f"::error title={title}::{body}"


def markdown(drift: list[dict[str, Any]], moved: list[str]) -> str:
    lines = ["## Provider releases", ""]
    lines += [f"- {name}: pinned to its new release" for name in moved] or ["- no provider moved"]
    if drift:
        lines += ["", "| Provider | Pinned | Release | Why it stays |", "|---|---|---|---|"]
        for entry in drift:
            why = "<br>".join(reason.replace("|", "\\|") for reason in entry["reasons"])
            lines.append(f"| {entry['provider']} | {entry['pinned']} | {entry['release']} | {why} |")
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("current", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("--gate", type=Path)
    parser.add_argument("--census", type=Path)
    parser.add_argument("--live", type=Path)
    parser.add_argument("--out-pins", type=Path, required=True)
    parser.add_argument("--report", type=Path, required=True)
    parser.add_argument("--summary", type=Path, help="append the Markdown table here (the job summary)")
    parser.add_argument("--run-url")
    args = parser.parse_args(argv)
    current_text = args.current.read_text()
    out, drift = decide(
        current_text, args.candidate.read_text(), read_json(args.gate), read_json(args.census), read_json(args.live)
    )
    args.out_pins.write_text(out)
    args.report.write_text(json.dumps(drift, indent=2) + "\n")
    before, after = tomllib.loads(current_text), tomllib.loads(out)
    moved = [name for name in after if after[name]["version"] != before[name]["version"]]
    table = markdown(drift, moved)
    print(table)
    if args.summary:
        with args.summary.open("a") as summary:
            summary.write(table)
    for entry in drift:
        print(annotation(entry, args.run_url))
    return 0


if __name__ == "__main__":
    sys.exit(main())
